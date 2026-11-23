//! Limit backoff of a Login Job inside the `ReportJob` transaction (ADR-0116, ADR-0118).
//!
//! [`LimitReport`] runs as the [`ReportHook`] of [`Store::report_job_with`], so the login limit
//! write and the requeue commit or roll back with the report itself. The report has already
//! updated the `jobs` row, which holds it `FOR UPDATE`; the hook locks the job row again and
//! writes `limited_until` on the login's credential row.
//!
//! [`Store::report_job_with`]: crate::store::Store::report_job_with

use std::time::Duration;

use fleet_core::limit::LimitStatus;
use fleet_proto::limit::ErrorClass;
use sqlx::{Postgres, Row, Transaction};

use super::{CredentialStore, StoreError};
use crate::cred::limit::LimitObservation;
use crate::store::{self, ReportHook, ReportHookFuture, ReportedJob};

/// Most credential limit requeues one Job gets.
pub const MAX_CREDENTIAL_REQUEUES: i16 = 3;

/// Longest wait for a login limit to lift that still requeues a Job.
pub const MAX_EXHAUSTED_WAIT: Duration = Duration::from_hours(24);

/// The fixed `error` of a Job that hit a Credential limit after its last allowed requeue.
pub const ERR_LIMITS_EXHAUSTED: &str = "credential limits exhausted";

/// First wait of a login backoff with no reset time. It doubles per requeue of the Job.
pub const LOGIN_BACKOFF_BASE: Duration = Duration::from_mins(5);

const LOCK_JOB: &str = "SELECT user_id, credential_requeues, cancel_requested, claude_login FROM jobs WHERE job_id = $1 FOR UPDATE";

const LIMIT_LOGIN: &str = "UPDATE credentials SET \
limited_until = GREATEST(COALESCE(limited_until, to_timestamp(0)), to_timestamp($3::bigint / 1000.0)) \
WHERE user_id = $1 AND kind = 'claude_login' AND host = 'claude' AND label = $2 \
AND tombstoned_at IS NULL";

const REQUEUE: &str = "UPDATE jobs SET state = 'QUEUED', \
not_before = to_timestamp($2::bigint / 1000.0), credential_requeues = credential_requeues + 1, \
finished_at = NULL, error = NULL, exit_code = NULL, lease_expires_at = NULL, \
transcript_bytes = 0, pr_url = NULL, ci_state = NULL, ci_checked_at = NULL, ci_url = NULL \
WHERE job_id = $1 AND state = 'FAILED'";

/// Rows the failed attempt wrote that a fresh attempt must not inherit (the requeued attempt
/// starts from a fresh workspace). Transcript and telemetry key on `job_id` and the
/// attempt's own `seq`, so a kept row would shadow the new attempt's first chunks and events.
const CLEAR_ATTEMPT: [&str; 8] = [
    "DELETE FROM job_transcript WHERE job_id = $1",
    "DELETE FROM job_ci_log WHERE job_id = $1",
    "DELETE FROM job_event WHERE job_id = $1",
    "DELETE FROM job_summary WHERE job_id = $1",
    "DELETE FROM job_timing WHERE job_id = $1",
    "DELETE FROM job_timing_spans WHERE job_id = $1",
    "DELETE FROM job_shell_commands WHERE job_id = $1",
    "DELETE FROM job_shell_log_chunks WHERE job_id = $1",
];

const SET_ERROR: &str = "UPDATE jobs SET error = $2 WHERE job_id = $1 AND state = 'FAILED'";

/// The limit observations and error class of one `ReportJob`, run as its [`ReportHook`].
pub struct LimitReport<'s> {
    store: &'s CredentialStore,
    observations: Vec<LimitObservation>,
    class: Option<ErrorClass>,
}

impl std::fmt::Debug for LimitReport<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LimitReport(..)")
    }
}

impl CredentialStore {
    /// Builds the [`ReportHook`] that acts on `observations` and `class` for one report.
    ///
    /// A Login Job (ADR-0116) that reports `FAILED` with class [`ErrorClass::CredentialLimit`],
    /// an `exhausted` observation and no cancel gets its login limited: the hook sets
    /// `limited_until` to the latest future reset time, else to [`LOGIN_BACKOFF_BASE`] doubled
    /// per requeue of the Job, never more than [`MAX_EXHAUSTED_WAIT`] after now, and never earlier
    /// than a limit already stored. It then requeues the Job with `not_before` at that time, or
    /// leaves it `FAILED` with [`ERR_LIMITS_EXHAUSTED`] past [`MAX_CREDENTIAL_REQUEUES`]
    /// requeues. The requeue clears what the failed attempt wrote: its `job_transcript` rows,
    /// `transcript_bytes`, `pr_url`, the CI state and log, telemetry events and summary, timing
    /// and shell logs. A report of any other Job, or of another class, changes nothing here.
    ///
    /// Now is the store [`Clock`](crate::cred::clock::Clock).
    #[must_use]
    pub fn report_hook(
        &self,
        observations: Vec<LimitObservation>,
        class: Option<ErrorClass>,
    ) -> LimitReport<'_> {
        LimitReport {
            store: self,
            observations,
            class,
        }
    }

    async fn report_in(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        job: ReportedJob<'_>,
        observations: &[LimitObservation],
        class: Option<ErrorClass>,
    ) -> Result<(), StoreError> {
        let Some(row) = sqlx::query(LOCK_JOB)
            .bind(job.job_id)
            .fetch_optional(&mut **tx)
            .await?
        else {
            return Ok(());
        };
        let user_id: i64 = row.try_get("user_id")?;
        let requeues: i16 = row.try_get("credential_requeues")?;
        let cancel_requested: bool = row.try_get("cancel_requested")?;
        let Some(login) = row.try_get::<Option<String>, _>("claude_login")? else {
            return Ok(());
        };
        let exhausted: Vec<&LimitObservation> = observations
            .iter()
            .filter(|o| o.status() == LimitStatus::Exhausted)
            .collect();
        if job.failed
            && !cancel_requested
            && class == Some(ErrorClass::CredentialLimit)
            && !exhausted.is_empty()
        {
            return self
                .limit_login(tx, user_id, &login, job, &exhausted, requeues)
                .await;
        }
        Ok(())
    }

    async fn limit_login(
        &self,
        tx: &mut Transaction<'static, Postgres>,
        user_id: i64,
        login: &str,
        job: ReportedJob<'_>,
        exhausted: &[&LimitObservation],
        requeues: i16,
    ) -> Result<(), StoreError> {
        let now_ms = self.clock.now_ms();
        let max_wait_ms = i64::try_from(self.max_wait.as_millis()).unwrap_or(i64::MAX);
        let backoff_ms = i64::try_from(LOGIN_BACKOFF_BASE.as_millis()).unwrap_or(i64::MAX);
        let reset = exhausted
            .iter()
            .filter_map(|o| o.reset_at_ms())
            .filter(|at| *at > now_ms)
            .max();
        let wait_ms = reset.map_or_else(
            || backoff_ms.saturating_mul(1_i64 << requeues.clamp(0, 20)),
            |at| at.saturating_sub(now_ms),
        );
        let at = now_ms.saturating_add(wait_ms.min(max_wait_ms));
        sqlx::query(LIMIT_LOGIN)
            .bind(user_id)
            .bind(login)
            .bind(at)
            .execute(&mut **tx)
            .await?;
        if requeues >= self.max_requeues {
            return set_error(tx, job.job_id, ERR_LIMITS_EXHAUSTED).await;
        }
        sqlx::query(REQUEUE)
            .bind(job.job_id)
            .bind(at)
            .execute(&mut **tx)
            .await?;
        for clear in CLEAR_ATTEMPT {
            sqlx::query(clear)
                .bind(job.job_id)
                .execute(&mut **tx)
                .await?;
        }
        Ok(())
    }
}

async fn set_error(
    tx: &mut Transaction<'static, Postgres>,
    job_id: &str,
    error: &str,
) -> Result<(), StoreError> {
    sqlx::query(SET_ERROR)
        .bind(job_id)
        .bind(error)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn store_error(err: StoreError) -> store::StoreError {
    match err {
        StoreError::Db(err) => store::StoreError::Database(err),
        _ => store::StoreError::OutOfRange("credential limit"),
    }
}

impl ReportHook for LimitReport<'_> {
    fn run<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        job: ReportedJob<'a>,
    ) -> ReportHookFuture<'a> {
        Box::pin(async move {
            self.store
                .report_in(tx, job, &self.observations, self.class)
                .await
                .map_err(store_error)
        })
    }
}
