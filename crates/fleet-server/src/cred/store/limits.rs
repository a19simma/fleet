//! Credential limit state writes (ADR-0086).
//!
//! Every write takes the `credential_pools` row `FOR UPDATE` first, then the Credential row,
//! in the order stated on `lock_pool`, then touches `credential_limits` and appends to the
//! insert-only `credential_limit_events`.
//!
//! The consecutive cooldown hit count is not a column. It is derived from
//! `credential_limit_events`: the number of events for the Credential and window, observed
//! before the new one, that are `exhausted` with no `reset_at`, counted back to the latest
//! earlier event that is anything else. Any other observation, a manual clear included, ends
//! the streak. The count reads back at most [`STREAK_SCAN_CAP`] events in `observed_at`
//! order through `credential_limit_events_window_idx`.

use std::time::Duration;

use fleet_core::credential::CredentialKind;
use fleet_core::pool::{COOLDOWN_BASE, COOLDOWN_CAP, LimitReason, LimitStatus};

use super::{CredentialStore, StoreError, kind_of, lock_pool};
use crate::cred::limit::LimitObservation;

const OWNED_KIND: &str = "SELECT kind FROM credentials WHERE id = $1 AND user_id = $2 \
AND tombstoned_at IS NULL FOR SHARE";

pub(super) const PICKED: &str = "SELECT credential_id FROM job_credential_pick \
WHERE job_id = $1 AND attempt = $2 AND kind = $3";

const JOB_USER: &str = "SELECT user_id FROM jobs WHERE job_id = $1";

const LIVE_KIND: &str =
    "SELECT kind FROM credentials WHERE id = $1 AND user_id = $2 AND tombstoned_at IS NULL";

/// Reads the cooldown streak of one Credential and window.
///
/// Binds `$1` credential id, `$2` window, `$3` the new observation's `observed_at` in ms and
/// `$4` the row cap. Returns one flag per earlier event, newest first: `true` for `exhausted`
/// with no `reset_at`. The leading run of `true` is the streak.
pub const PRIOR_HITS: &str = "\
SELECT e.status = 'exhausted' AND e.reset_at IS NULL FROM credential_limit_events e \
WHERE e.credential_id = $1 AND e.\"window\" = $2 AND e.observed_at < to_timestamp($3::bigint / 1000.0) \
ORDER BY e.observed_at DESC LIMIT $4";

const UPSERT_LIMIT: &str = "\
INSERT INTO credential_limits (credential_id, \"window\", status, remaining, \"limit\", utilization, \
reset_at, observed_at, source, reason) \
VALUES ($1, $2, $3, $4, $5, $6, to_timestamp($7::bigint / 1000.0), to_timestamp($8::bigint / 1000.0), $9, $10) \
ON CONFLICT (credential_id, \"window\") DO UPDATE SET status = EXCLUDED.status, \
remaining = EXCLUDED.remaining, \"limit\" = EXCLUDED.\"limit\", utilization = EXCLUDED.utilization, \
reset_at = EXCLUDED.reset_at, observed_at = EXCLUDED.observed_at, source = EXCLUDED.source, \
reason = EXCLUDED.reason \
WHERE credential_limits.observed_at < EXCLUDED.observed_at AND credential_limits.status <> 'disabled'";

const INSERT_EVENT: &str = "\
INSERT INTO credential_limit_events (credential_id, job_id, \"window\", status, remaining, \"limit\", \
utilization, reset_at, observed_at, source, reason) \
VALUES ($1, $2, $3, $4, $5, $6, $7, to_timestamp($8::bigint / 1000.0), to_timestamp($9::bigint / 1000.0), $10, $11)";

const CLEAR_DISABLED: &str = "\
UPDATE credential_limits SET status = 'ok', remaining = NULL, \"limit\" = NULL, utilization = NULL, \
reset_at = NULL, observed_at = to_timestamp($2::bigint / 1000.0), source = 'manual', reason = 'none' \
WHERE credential_id = $1 AND status = 'disabled' RETURNING \"window\"";

const INSERT_MANUAL_EVENT: &str = "\
INSERT INTO credential_limit_events (credential_id, \"window\", status, observed_at, source, reason) \
VALUES ($1, $2, 'ok', to_timestamp($3::bigint / 1000.0), 'manual', 'none')";

/// The cooldown for the `hits`-th consecutive `exhausted` observation with no reset.
///
/// [`COOLDOWN_BASE`] doubles per hit after the first and stops at [`COOLDOWN_CAP`]. Zero hits
/// count as one.
pub fn cooldown_for(hits: u32) -> Duration {
    let factor = 1_u32
        .checked_shl(hits.saturating_sub(1))
        .unwrap_or(u32::MAX);
    COOLDOWN_BASE
        .checked_mul(factor)
        .map_or(COOLDOWN_CAP, |d| d.min(COOLDOWN_CAP))
}

/// Most earlier events read back to count a cooldown streak.
///
/// One more than the smallest hit count at which [`cooldown_for`] reaches [`COOLDOWN_CAP`], so
/// a longer streak still yields the cap.
pub const STREAK_SCAN_CAP: u32 = streak_scan_cap();

const fn streak_scan_cap() -> u32 {
    let cap = COOLDOWN_CAP.as_nanos();
    let mut step = COOLDOWN_BASE.as_nanos();
    let mut hits = 1_u32;
    while step < cap && hits < u32::BITS {
        step = step.saturating_mul(2);
        hits = hits.saturating_add(1);
    }
    hits.saturating_add(1)
}

fn duration_ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

pub(super) async fn clear_disabled(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    credential_id: i64,
    now_ms: i64,
) -> Result<(), StoreError> {
    let windows: Vec<String> = sqlx::query_scalar(CLEAR_DISABLED)
        .bind(credential_id)
        .bind(now_ms)
        .fetch_all(&mut **tx)
        .await?;
    for window in &windows {
        sqlx::query(INSERT_MANUAL_EVENT)
            .bind(credential_id)
            .bind(window)
            .bind(now_ms)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Writes `observations` of one Credential inside `tx`, under the pool row lock the caller
/// holds. See [`CredentialStore::record_limits`] for the rules.
pub(super) async fn write_limits(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    credential_id: i64,
    job_id: Option<&str>,
    observations: &[LimitObservation],
    streak_cap: u32,
    now_ms: i64,
) -> Result<(), StoreError> {
    for obs in observations {
        let (reset_at_ms, reason) = match (obs.status(), obs.reset_at_ms()) {
            (LimitStatus::Exhausted, None) => {
                let earlier: Vec<bool> = sqlx::query_scalar(PRIOR_HITS)
                    .bind(credential_id)
                    .bind(obs.window().wire_name())
                    .bind(obs.observed_at_ms())
                    .bind(i64::from(streak_cap))
                    .fetch_all(&mut **tx)
                    .await?;
                let prior = earlier.iter().take_while(|hit| **hit).count();
                let hits = u32::try_from(prior).unwrap_or(u32::MAX).saturating_add(1);
                let reset = now_ms.saturating_add(duration_ms(cooldown_for(hits)));
                (Some(reset), LimitReason::Cooldown)
            }
            (_, reset) => (reset, obs.reason()),
        };
        sqlx::query(UPSERT_LIMIT)
            .bind(credential_id)
            .bind(obs.window().wire_name())
            .bind(obs.status().wire_name())
            .bind(obs.remaining())
            .bind(obs.limit())
            .bind(obs.utilization_bp().map(i32::from))
            .bind(reset_at_ms)
            .bind(obs.observed_at_ms())
            .bind(obs.source().wire_name())
            .bind(reason.wire_name())
            .execute(&mut **tx)
            .await?;
        sqlx::query(INSERT_EVENT)
            .bind(credential_id)
            .bind(job_id)
            .bind(obs.window().wire_name())
            .bind(obs.status().wire_name())
            .bind(obs.remaining())
            .bind(obs.limit())
            .bind(obs.utilization_bp().map(i32::from))
            .bind(obs.reset_at_ms())
            .bind(obs.observed_at_ms())
            .bind(obs.source().wire_name())
            .bind(obs.reason().wire_name())
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

impl CredentialStore {
    /// The Credential picked for `attempt` of `job_id` with exactly `kind`, read from
    /// `job_credential_pick`, or `None` when that attempt holds no pick of that kind.
    ///
    /// Never falls back to a pick of another kind in the same group.
    ///
    /// # Errors
    ///
    /// [`StoreError::Db`] when the query fails.
    pub async fn picked_credential(
        &self,
        job_id: &str,
        attempt: i32,
        kind: CredentialKind,
    ) -> Result<Option<i64>, StoreError> {
        Ok(sqlx::query_scalar(PICKED)
            .bind(job_id)
            .bind(attempt)
            .bind(kind.wire_name())
            .fetch_optional(&self.pool)
            .await?)
    }

    /// The owning User of `job_id`, or `None` for an unknown Job.
    ///
    /// # Errors
    ///
    /// [`StoreError::Db`] when the query fails.
    pub async fn job_owner(&self, job_id: &str) -> Result<Option<i64>, StoreError> {
        Ok(sqlx::query_scalar(JOB_USER)
            .bind(job_id)
            .fetch_optional(&self.pool)
            .await?)
    }

    /// Records limit observations for one Credential of `user_id` (ADR-0086).
    ///
    /// Locks the pool row of the observations' kind, then for each observation upserts the
    /// window row only when its `observed_at` is later and the stored row is not `disabled`,
    /// and appends the observation as received to `credential_limit_events`. An `exhausted`
    /// observation with no reset is stored with `reset_at` set to the store [`Clock`] now plus
    /// [`cooldown_for`] and `reason = cooldown`, so a lagging Box clock cannot store a past reset. No observation, `source = manual` included, clears
    /// `disabled`: only [`CredentialStore::enable`] and a replace through
    /// [`CredentialStore::put_labelled`] do.
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] when the Credential is unknown, tombstoned, another user's,
    /// or of a kind other than every observation's. A refusal writes nothing.
    pub async fn record_limits(
        &self,
        user_id: i64,
        credential_id: i64,
        job_id: Option<&str>,
        observations: &[LimitObservation],
    ) -> Result<(), StoreError> {
        let Some(first) = observations.first() else {
            return Ok(());
        };
        let kind = first.kind();
        if observations.iter().any(|o| o.kind() != kind) {
            return Err(StoreError::NotFound);
        }
        let mut tx = self.pool.begin().await?;
        lock_pool(&mut tx, user_id, kind).await?;
        let stored: Option<String> = sqlx::query_scalar(OWNED_KIND)
            .bind(credential_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
        match stored {
            Some(name) if kind_of(&name)? == kind => {}
            _ => return Err(StoreError::NotFound),
        }
        write_limits(
            &mut tx,
            credential_id,
            job_id,
            observations,
            self.streak_cap,
            self.clock.now_ms(),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Clears every `disabled` window of a Credential of `user_id` (`fleet credential enable`).
    ///
    /// Locks the pool row first, then sets each `disabled` window to `ok` with
    /// `source = manual`, `reason = none` and `observed_at` from the store [`Clock`], and
    /// appends one manual event per cleared window.
    ///
    /// [`Clock`]: crate::cred::clock::Clock
    ///
    /// # Errors
    ///
    /// [`StoreError::NotFound`] when the Credential is unknown, tombstoned, another user's or
    /// not an agent kind.
    pub async fn enable(&self, user_id: i64, credential_id: i64) -> Result<(), StoreError> {
        let name: Option<String> = sqlx::query_scalar(LIVE_KIND)
            .bind(credential_id)
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?;
        let kind: CredentialKind = match name {
            Some(n) => kind_of(&n)?,
            None => return Err(StoreError::NotFound),
        };
        if !kind.is_agent() {
            return Err(StoreError::NotFound);
        }
        let mut tx = self.pool.begin().await?;
        lock_pool(&mut tx, user_id, kind).await?;
        let still: Option<String> = sqlx::query_scalar(OWNED_KIND)
            .bind(credential_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
        if still.is_none() {
            return Err(StoreError::NotFound);
        }
        clear_disabled(&mut tx, credential_id, self.clock.now_ms()).await?;
        tx.commit().await?;
        Ok(())
    }
}
