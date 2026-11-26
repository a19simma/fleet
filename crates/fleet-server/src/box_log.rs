//! The box guest log store (ADR-0128): redacted journal lines per box in `box_log`. Lines of a
//! box are pruned by age and by size. A tail attached to a job is kept with the job row.

use fleet_core::box_log::{
    BOX_LOG_MAX_AGE_SECS, BOX_LOG_MAX_BYTES_PER_BOX, BOX_LOG_MAX_ROWS_PER_BOX,
    BOX_LOG_MAX_TAIL_BYTES_PER_USER, BOX_LOG_MAX_TAIL_ROWS_PER_USER,
};
use sqlx::PgPool;

const LIVE_MANAGED: &str = "\
SELECT 1 FROM managed_box WHERE name = $2 AND owner_user_id = $1 \
AND state NOT IN ('gone', 'failed_start', 'lost') FOR SHARE";

const LIVE_OWN: &str = "\
SELECT 1 FROM own_box WHERE name = $2 AND owner_user_id = $1 AND state = 'enrolled' FOR SHARE";

const INSERT_LINES: &str = "\
INSERT INTO box_log (owner_user_id, box_name, job_id, unit, level, line, bytes) \
SELECT $1, $2, $3, $4, l.level, l.line, greatest(octet_length(l.line), 64) \
FROM unnest($5::smallint[], $6::text[]) WITH ORDINALITY AS l(level, line, n) ORDER BY l.n";

const TRIM_BOX: &str = "\
DELETE FROM box_log WHERE id IN (SELECT id FROM (SELECT id, \
sum(bytes) OVER (ORDER BY id DESC) AS newer, row_number() OVER (ORDER BY id DESC) AS rank \
FROM box_log WHERE owner_user_id = $1 AND box_name = $2 AND job_id IS NULL) t \
WHERE t.newer > $3 OR t.rank > $4)";

const TRIM_USER_TAILS: &str = "\
DELETE FROM box_log WHERE id IN (SELECT id FROM (SELECT id, \
sum(bytes) OVER (ORDER BY id DESC) AS newer, row_number() OVER (ORDER BY id DESC) AS rank \
FROM box_log WHERE owner_user_id = $1 AND job_id IS NOT NULL) t \
WHERE t.newer > $2 OR t.rank > $3)";

const DELETE_JOB_TAIL: &str = "DELETE FROM box_log WHERE job_id = $1";

const PRUNE_AGE: &str = "\
DELETE FROM box_log WHERE job_id IS NULL AND logged_at < now() - make_interval(secs => $1)";

const PRUNE_SIZE: &str = "\
DELETE FROM box_log WHERE id IN (SELECT id FROM (SELECT id, \
sum(bytes) OVER (PARTITION BY owner_user_id, box_name ORDER BY id DESC) AS newer, \
row_number() OVER (PARTITION BY owner_user_id, box_name ORDER BY id DESC) AS rank \
FROM box_log WHERE job_id IS NULL) t WHERE t.newer > $1 OR t.rank > $2)";

const RESOLVE: &str = "\
SELECT DISTINCT owner_user_id, box_name FROM box_log \
WHERE ($1 OR owner_user_id = $2) AND ($3 = '' OR box_name = $3) \
AND (($4 = '' AND job_id IS NULL) OR job_id = $4) LIMIT 2";

const READ: &str = "\
SELECT (EXTRACT(EPOCH FROM logged_at) * 1000)::bigint, unit, level, line, COALESCE(job_id, '') \
FROM (SELECT * FROM box_log WHERE owner_user_id = $1 AND box_name = $2 \
AND (($3 = '' AND job_id IS NULL) OR job_id = $3) AND ($4 = 0 OR unit = $4) \
AND ($5 = 0 OR logged_at >= now() - make_interval(secs => $5)) \
ORDER BY id DESC LIMIT $6) t ORDER BY id";

/// Why a store call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LogError {
    /// The reporting user does not own a live box of this name.
    NotOwner,
    /// No lines match.
    NotFound,
    /// The request matched more than one box.
    Ambiguous,
    /// The store failed.
    Storage,
}

/// How long lines live and how many bytes a box keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogPolicy {
    /// Seconds a line is kept.
    pub max_age_secs: u64,
    /// Bytes kept per box, each line charged at least [`BOX_LOG_ROW_FLOOR_BYTES`].
    pub max_bytes: u64,
    /// Rows kept per box.
    pub max_rows: u64,
    /// Bytes of failure tail kept per user, charged like `max_bytes`.
    pub max_tail_bytes: u64,
    /// Rows of failure tail kept per user.
    pub max_tail_rows: u64,
}

impl Default for LogPolicy {
    fn default() -> Self {
        Self {
            max_age_secs: BOX_LOG_MAX_AGE_SECS,
            max_bytes: BOX_LOG_MAX_BYTES_PER_BOX,
            max_rows: BOX_LOG_MAX_ROWS_PER_BOX,
            max_tail_bytes: BOX_LOG_MAX_TAIL_BYTES_PER_USER,
            max_tail_rows: BOX_LOG_MAX_TAIL_ROWS_PER_USER,
        }
    }
}

/// One line to store: level and cleaned, redacted text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLine {
    /// Wire value of the level.
    pub level: i32,
    /// The text.
    pub text: String,
}

/// One line read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    /// Server time the line arrived, milliseconds since the epoch.
    pub at_ms: u64,
    /// Wire value of the unit.
    pub unit: i32,
    /// Wire value of the level.
    pub level: i32,
    /// The text.
    pub text: String,
    /// The job the line is attached to, empty for none.
    pub job_id: String,
}

/// Which lines a read selects.
#[derive(Debug, Clone, Copy)]
pub struct Selector<'a> {
    /// Whether an admin named the box, so any owner matches.
    pub any_owner: bool,
    /// The reading user.
    pub user_id: i64,
    /// Box name, empty for the only box of the user.
    pub box_name: &'a str,
    /// Job id, empty for lines attached to no job.
    pub job_id: &'a str,
    /// Wire value of the unit, 0 for every unit.
    pub unit: i32,
    /// Only lines at most this many seconds old, 0 for no filter.
    pub since_seconds: u32,
    /// Most lines to return.
    pub limit: u32,
}

fn storage(_: sqlx::Error) -> LogError {
    LogError::Storage
}

fn small(value: i32) -> Result<i16, LogError> {
    i16::try_from(value).map_err(|_| LogError::Storage)
}

/// The box log store over the server's pool.
#[derive(Debug, Clone)]
pub struct BoxLogStore {
    pool: PgPool,
    policy: LogPolicy,
}

impl BoxLogStore {
    /// Wraps `pool` with the default [`LogPolicy`].
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            policy: LogPolicy::default(),
        }
    }

    /// The same store with another policy.
    #[must_use]
    pub const fn with_policy(mut self, policy: LogPolicy) -> Self {
        self.policy = policy;
        self
    }

    async fn insert(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        owner: (i64, &str),
        job_id: Option<&str>,
        unit: i32,
        lines: &[StoredLine],
    ) -> Result<(), LogError> {
        let levels = lines
            .iter()
            .map(|line| small(line.level))
            .collect::<Result<Vec<_>, _>>()?;
        let texts: Vec<&str> = lines.iter().map(|line| line.text.as_str()).collect();
        sqlx::query(INSERT_LINES)
            .bind(owner.0)
            .bind(owner.1)
            .bind(job_id)
            .bind(small(unit)?)
            .bind(levels)
            .bind(texts)
            .execute(&mut **tx)
            .await
            .map_err(storage)?;
        Ok(())
    }

    /// Stores `lines` of `unit` under the box `box_name` of `user_id`, then trims the box to its
    /// byte and row budget. The caller cleaned and redacted `lines`.
    ///
    /// # Errors
    ///
    /// [`LogError::NotOwner`] when `user_id` owns no live box of this name, and
    /// [`LogError::Storage`].
    pub async fn append(
        &self,
        user_id: i64,
        box_name: &str,
        unit: i32,
        lines: &[StoredLine],
    ) -> Result<(), LogError> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let managed = sqlx::query(LIVE_MANAGED)
            .bind(user_id)
            .bind(box_name)
            .fetch_optional(&mut *tx)
            .await
            .map_err(storage)?;
        if managed.is_none() {
            let own = sqlx::query(LIVE_OWN)
                .bind(user_id)
                .bind(box_name)
                .fetch_optional(&mut *tx)
                .await
                .map_err(storage)?;
            if own.is_none() {
                return Err(LogError::NotOwner);
            }
        }
        Self::insert(&mut tx, (user_id, box_name), None, unit, lines).await?;
        sqlx::query(TRIM_BOX)
            .bind(user_id)
            .bind(box_name)
            .bind(i64::try_from(self.policy.max_bytes).unwrap_or(i64::MAX))
            .bind(i64::try_from(self.policy.max_rows).unwrap_or(i64::MAX))
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        tx.commit().await.map_err(storage)
    }

    /// Replaces the tail attached to `job_id` with `lines`, then trims the oldest tail rows of
    /// `user_id` past the per-user budget.
    ///
    /// # Errors
    ///
    /// [`LogError::Storage`], which includes a job id the `jobs` table does not hold.
    pub async fn attach_tail(
        &self,
        user_id: i64,
        box_name: &str,
        job_id: &str,
        unit: i32,
        lines: &[StoredLine],
    ) -> Result<(), LogError> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        sqlx::query(DELETE_JOB_TAIL)
            .bind(job_id)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        Self::insert(&mut tx, (user_id, box_name), Some(job_id), unit, lines).await?;
        sqlx::query(TRIM_USER_TAILS)
            .bind(user_id)
            .bind(i64::try_from(self.policy.max_tail_bytes).unwrap_or(i64::MAX))
            .bind(i64::try_from(self.policy.max_tail_rows).unwrap_or(i64::MAX))
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        tx.commit().await.map_err(storage)
    }

    /// Reads the lines `selector` picks, oldest first.
    ///
    /// # Errors
    ///
    /// [`LogError::NotFound`], [`LogError::Ambiguous`] and [`LogError::Storage`].
    pub async fn read(&self, selector: &Selector<'_>) -> Result<(String, Vec<LogEntry>), LogError> {
        let mut boxes: Vec<(i64, String)> = sqlx::query_as(RESOLVE)
            .bind(selector.any_owner)
            .bind(selector.user_id)
            .bind(selector.box_name)
            .bind(selector.job_id)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
        if boxes.len() > 1 {
            return Err(LogError::Ambiguous);
        }
        let (owner, name) = boxes.pop().ok_or(LogError::NotFound)?;
        let rows: Vec<(i64, i16, i16, String, String)> = sqlx::query_as(READ)
            .bind(owner)
            .bind(&name)
            .bind(selector.job_id)
            .bind(i16::try_from(selector.unit).map_err(|_| LogError::Storage)?)
            .bind(f64::from(selector.since_seconds))
            .bind(i64::from(selector.limit))
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
        let entries = rows
            .into_iter()
            .map(|(at, unit, level, text, job_id)| LogEntry {
                at_ms: u64::try_from(at).unwrap_or_default(),
                unit: i32::from(unit),
                level: i32::from(level),
                text,
                job_id,
            })
            .collect();
        Ok((name, entries))
    }

    /// Deletes unattached lines older than the policy age, then lines past each box's byte
    /// budget. Returns the number of rows deleted.
    ///
    /// # Errors
    ///
    /// [`LogError::Storage`].
    pub async fn prune(&self) -> Result<u64, LogError> {
        let aged = sqlx::query(PRUNE_AGE)
            .bind(std::time::Duration::from_secs(self.policy.max_age_secs).as_secs_f64())
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        let sized = sqlx::query(PRUNE_SIZE)
            .bind(i64::try_from(self.policy.max_bytes).unwrap_or(i64::MAX))
            .bind(i64::try_from(self.policy.max_rows).unwrap_or(i64::MAX))
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        Ok(aged.rows_affected() + sized.rows_affected())
    }
}
