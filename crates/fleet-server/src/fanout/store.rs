//! The `login_fanout` and `login_fanout_target` tables. They hold modes, expiries and failure
//! counts, never a credential.

use fleet_core::LoginName;
use sqlx::PgPool;

const UPSERT: &str = "\
INSERT INTO login_fanout (owner_id, login_name, login_box_id, mode) \
SELECT $1, $2, id, 'interactive_fanout' FROM managed_box WHERE name = $3 AND owner_user_id = $1 \
AND state NOT IN ('gone', 'failed_start', 'lost') AND NOT EXISTS (SELECT 1 FROM credentials rc WHERE rc.user_id = $1 AND rc.kind = 'claude_login' \
AND rc.host = 'claude' AND rc.label = $2 AND rc.login_removing_at IS NOT NULL) \
ON CONFLICT (owner_id, login_name) DO UPDATE SET login_box_id = EXCLUDED.login_box_id, \
mode = 'interactive_fanout', derive_failures = 0, updated_at = now()";

const SET_SETUP_TOKEN: &str = "\
DELETE FROM login_fanout WHERE owner_id = $1 AND login_name = $2";

const DUE: &str = "\
SELECT f.owner_id, f.login_name, f.login_box_id FROM login_fanout f \
JOIN credentials c ON c.user_id = f.owner_id AND c.kind = 'claude_login' AND c.host = 'claude' \
AND c.label = f.login_name AND c.tombstoned_at IS NULL \
WHERE f.mode = 'interactive_fanout' AND c.login_state = 'ready' AND c.login_removing_at IS NULL \
ORDER BY f.owner_id, f.login_name";

const ORPHANS: &str = "\
DELETE FROM login_fanout f WHERE NOT EXISTS (SELECT 1 FROM credentials c \
WHERE c.user_id = f.owner_id AND c.kind = 'claude_login' AND c.host = 'claude' \
AND c.label = f.login_name AND c.tombstoned_at IS NULL)";

const LOGIN_BOX_READY: &str = "\
SELECT id FROM managed_box WHERE id = $1 AND owner_user_id = $2 AND state = 'ready'";

const NEEDY_TARGETS: &str = "\
SELECT b.id FROM managed_box b \
LEFT JOIN login_fanout_target t ON t.owner_id = $1 AND t.login_name = $2 AND t.box_id = b.id \
WHERE b.owner_user_id = $1 AND b.state = 'ready' AND b.id <> $3 \
AND (t.expires_at IS NULL OR t.expires_at < now() + make_interval(secs => $4)) ORDER BY b.id";

const AUTHORISE: &str = "\
SELECT f.login_box_id, lb.owner_user_id, lb.state, tb.owner_user_id, tb.state \
FROM login_fanout f JOIN managed_box lb ON lb.id = f.login_box_id \
JOIN managed_box tb ON tb.id = $3 \
WHERE f.owner_id = $1 AND f.login_name = $2 AND f.mode = 'interactive_fanout' \
AND NOT EXISTS (SELECT 1 FROM credentials rc WHERE rc.user_id = f.owner_id AND rc.kind = 'claude_login' \
AND rc.host = 'claude' AND rc.label = f.login_name AND rc.login_removing_at IS NOT NULL)";

const RECORD_DERIVED: &str = "\
UPDATE login_fanout SET expires_at = to_timestamp($3::bigint / 1000.0), derive_failures = 0, \
updated_at = now() WHERE owner_id = $1 AND login_name = $2";

const RECORD_TARGET: &str = "\
INSERT INTO login_fanout_target (owner_id, login_name, box_id, expires_at) \
VALUES ($1, $2, $3, to_timestamp($4::bigint / 1000.0)) \
ON CONFLICT (owner_id, login_name, box_id) DO UPDATE SET expires_at = EXCLUDED.expires_at, \
pushed_at = now()";

const COUNT_FAILURE: &str = "\
UPDATE login_fanout SET derive_failures = derive_failures + 1, updated_at = now() \
WHERE owner_id = $1 AND login_name = $2 RETURNING derive_failures";

const MARK_AUTH_FAILED: &str = "\
UPDATE credentials SET login_state = 'auth_failed', login_checked_at = now() \
WHERE user_id = $1 AND kind = 'claude_login' AND host = 'claude' AND label = $2 \
AND tombstoned_at IS NULL AND login_state IS DISTINCT FROM 'auth_failed'";

const LOGIN_BOX_OF: &str = "\
SELECT login_box FROM credentials WHERE user_id = $1 AND kind = 'claude_login' \
AND host = 'claude' AND label = $2 AND tombstoned_at IS NULL";

const STATUS_LOGINS: &str = "\
SELECT c.label, f.mode, mb.name, (EXTRACT(EPOCH FROM f.expires_at) * 1000)::bigint, \
f.derive_failures FROM credentials c \
LEFT JOIN login_fanout f ON f.owner_id = c.user_id AND f.login_name = c.label \
LEFT JOIN managed_box mb ON mb.id = f.login_box_id \
WHERE c.user_id = $1 AND c.kind = 'claude_login' AND c.host = 'claude' \
AND c.tombstoned_at IS NULL ORDER BY c.label";

const STATUS_TARGETS: &str = "\
SELECT t.login_name, b.name, (EXTRACT(EPOCH FROM t.expires_at) * 1000)::bigint, \
(EXTRACT(EPOCH FROM t.pushed_at) * 1000)::bigint FROM login_fanout_target t \
JOIN managed_box b ON b.id = t.box_id WHERE t.owner_id = $1 ORDER BY t.login_name, b.name";

const GATED: &str = concat!(
    "SELECT jobs.job_id, jobs.claude_login, f.login_box_id, lb.state, tb.id \
FROM jobs JOIN login_fanout f ON f.owner_id = jobs.user_id AND f.login_name = jobs.claude_login \
AND f.mode = 'interactive_fanout' JOIN managed_box lb ON lb.id = f.login_box_id \
JOIN managed_box tb ON tb.name = $1 AND tb.owner_user_id = jobs.user_id \
WHERE jobs.state = 'QUEUED' AND jobs.user_id = $2 AND NOT EXISTS (SELECT 1 FROM credentials rc \
WHERE rc.user_id = jobs.user_id AND rc.kind = 'claude_login' AND rc.host = 'claude' \
AND rc.label = jobs.claude_login AND rc.login_removing_at IS NOT NULL) AND NOT ",
    super::fanout_margin_sql!("$1", "$3"),
    " ORDER BY jobs.created_at, jobs.job_id"
);

const SET_QUEUE_REASON: &str = "\
UPDATE jobs SET queue_reason = $2 WHERE job_id = ANY($1) AND state = 'QUEUED'";

/// A queued Job the claim gate held back for one box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GatedJob {
    pub(super) job_id: String,
    pub(super) row: FanoutRow,
    pub(super) login_box_state: String,
    pub(super) target_box_id: i64,
}

/// One box a login's credential reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanoutTargetStatus {
    /// The box name.
    pub box_name: String,
    /// Expiry of the installed credential, in milliseconds.
    pub expires_at_ms: i64,
    /// When the credential was last installed, in milliseconds.
    pub pushed_at_ms: i64,
}

/// The fan-out state of one login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginFanoutStatus {
    /// The login name.
    pub name: String,
    /// Whether the login is in `interactive_fanout` mode.
    pub interactive: bool,
    /// The managed box the login signs in on, in fan-out mode.
    pub login_box: Option<String>,
    /// Expiry of the last derived credential, in milliseconds.
    pub expires_at_ms: Option<i64>,
    /// Derives that failed in a row.
    pub derive_failures: i16,
    /// The boxes the credential reached.
    pub targets: Vec<FanoutTargetStatus>,
}

/// One login in fan-out mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanoutRow {
    /// The owner of the login and of every box it reaches.
    pub owner_id: i64,
    /// The login name.
    pub login_name: LoginName,
    /// The managed box id the login signs in on.
    pub login_box_id: i64,
}

/// What [`FanoutStore::boxes_of`] found for a push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PushBoxes {
    pub(super) login_box_id: i64,
    pub(super) login_box_owner: i64,
    pub(super) login_box_state: String,
    pub(super) target_owner: i64,
    pub(super) target_state: String,
}

/// Reads and writes the fan-out tables.
#[derive(Debug, Clone)]
pub struct FanoutStore {
    pool: PgPool,
}

impl FanoutStore {
    /// Builds the store over `pool`.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Puts the login in `interactive_fanout` mode on the owner's managed box `box_name` and
    /// resets its failure count. A box that is not the owner's live managed box writes nothing
    /// and returns `false`.
    ///
    /// # Errors
    ///
    /// Returns the database error.
    pub async fn enable(
        &self,
        owner_id: i64,
        login: &LoginName,
        box_name: &str,
    ) -> Result<bool, sqlx::Error> {
        let done = sqlx::query(UPSERT)
            .bind(owner_id)
            .bind(login.as_str())
            .bind(box_name)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Takes the login out of fan-out mode, which drops its row and its target rows.
    ///
    /// # Errors
    ///
    /// Returns the database error.
    pub async fn disable(&self, owner_id: i64, login: &LoginName) -> Result<(), sqlx::Error> {
        sqlx::query(SET_SETUP_TOKEN)
            .bind(owner_id)
            .bind(login.as_str())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The box a login of `owner_id` signs in on: `None` when the owner has no such login, and
    /// `Some(None)` when the login has no box.
    ///
    /// # Errors
    ///
    /// Returns the database error.
    pub async fn login_box_of(
        &self,
        owner_id: i64,
        login: &LoginName,
    ) -> Result<Option<Option<String>>, sqlx::Error> {
        sqlx::query_scalar(LOGIN_BOX_OF)
            .bind(owner_id)
            .bind(login.as_str())
            .fetch_optional(&self.pool)
            .await
    }

    /// The fan-out state of every login of `owner_id`, with its targets.
    ///
    /// # Errors
    ///
    /// Returns the database error.
    pub async fn status(&self, owner_id: i64) -> Result<Vec<LoginFanoutStatus>, sqlx::Error> {
        type LoginRow = (
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<i16>,
        );
        let logins: Vec<LoginRow> = sqlx::query_as(STATUS_LOGINS)
            .bind(owner_id)
            .fetch_all(&self.pool)
            .await?;
        let targets: Vec<(String, String, i64, i64)> = sqlx::query_as(STATUS_TARGETS)
            .bind(owner_id)
            .fetch_all(&self.pool)
            .await?;
        Ok(logins
            .into_iter()
            .map(|(name, mode, login_box, expires_at_ms, failures)| {
                let interactive = mode.as_deref() == Some("interactive_fanout");
                LoginFanoutStatus {
                    targets: targets
                        .iter()
                        .filter(|(login, ..)| *login == name)
                        .map(
                            |(_, box_name, expires_at_ms, pushed_at_ms)| FanoutTargetStatus {
                                box_name: box_name.clone(),
                                expires_at_ms: *expires_at_ms,
                                pushed_at_ms: *pushed_at_ms,
                            },
                        )
                        .collect(),
                    name,
                    interactive,
                    login_box: login_box.filter(|_| interactive),
                    expires_at_ms: expires_at_ms.filter(|_| interactive),
                    derive_failures: failures.unwrap_or(0),
                }
            })
            .collect())
    }

    pub(super) async fn gated(
        &self,
        box_name: &str,
        owner_id: i64,
        margin: std::time::Duration,
    ) -> Result<Vec<GatedJob>, sqlx::Error> {
        let rows: Vec<(String, String, i64, String, i64)> = sqlx::query_as(GATED)
            .bind(box_name)
            .bind(owner_id)
            .bind(margin.as_secs_f64())
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(
                |(job_id, login, login_box_id, login_box_state, target_box_id)| {
                    Some(GatedJob {
                        job_id,
                        row: FanoutRow {
                            owner_id,
                            login_name: LoginName::new(&login).ok()?,
                            login_box_id,
                        },
                        login_box_state,
                        target_box_id,
                    })
                },
            )
            .collect())
    }

    pub(super) async fn set_queue_reason(
        &self,
        job_ids: &[String],
        reason: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(SET_QUEUE_REASON)
            .bind(job_ids)
            .bind(reason)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(super) async fn due(&self) -> Result<Vec<FanoutRow>, sqlx::Error> {
        sqlx::query(ORPHANS).execute(&self.pool).await?;
        let rows: Vec<(i64, String, i64)> = sqlx::query_as(DUE).fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .filter_map(|(owner_id, name, login_box_id)| {
                Some(FanoutRow {
                    owner_id,
                    login_name: LoginName::new(&name).ok()?,
                    login_box_id,
                })
            })
            .collect())
    }

    pub(super) async fn login_box_ready(&self, row: &FanoutRow) -> Result<bool, sqlx::Error> {
        let found: Option<i64> = sqlx::query_scalar(LOGIN_BOX_READY)
            .bind(row.login_box_id)
            .bind(row.owner_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(found.is_some())
    }

    pub(super) async fn needy_targets(
        &self,
        row: &FanoutRow,
        push_before: std::time::Duration,
    ) -> Result<Vec<i64>, sqlx::Error> {
        sqlx::query_scalar(NEEDY_TARGETS)
            .bind(row.owner_id)
            .bind(row.login_name.as_str())
            .bind(row.login_box_id)
            .bind(push_before.as_secs_f64())
            .fetch_all(&self.pool)
            .await
    }

    pub(super) async fn boxes_of(
        &self,
        owner_id: i64,
        login: &LoginName,
        target_box_id: i64,
    ) -> Result<Option<PushBoxes>, sqlx::Error> {
        let row: Option<(i64, i64, String, i64, String)> = sqlx::query_as(AUTHORISE)
            .bind(owner_id)
            .bind(login.as_str())
            .bind(target_box_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(
            |(login_box_id, login_box_owner, login_box_state, target_owner, target_state)| {
                PushBoxes {
                    login_box_id,
                    login_box_owner,
                    login_box_state,
                    target_owner,
                    target_state,
                }
            },
        ))
    }

    pub(super) async fn record_derived(
        &self,
        row: &FanoutRow,
        expires_at_ms: i64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(RECORD_DERIVED)
            .bind(row.owner_id)
            .bind(row.login_name.as_str())
            .bind(expires_at_ms)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(super) async fn record_target(
        &self,
        row: &FanoutRow,
        box_id: i64,
        expires_at_ms: i64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(RECORD_TARGET)
            .bind(row.owner_id)
            .bind(row.login_name.as_str())
            .bind(box_id)
            .bind(expires_at_ms)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(super) async fn count_failure(&self, row: &FanoutRow) -> Result<i16, sqlx::Error> {
        let count: Option<i16> = sqlx::query_scalar(COUNT_FAILURE)
            .bind(row.owner_id)
            .bind(row.login_name.as_str())
            .fetch_optional(&self.pool)
            .await?;
        Ok(count.unwrap_or(0))
    }

    pub(super) async fn mark_auth_failed(&self, row: &FanoutRow) -> Result<(), sqlx::Error> {
        sqlx::query(MARK_AUTH_FAILED)
            .bind(row.owner_id)
            .bind(row.login_name.as_str())
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
