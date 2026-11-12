//! Read model for the jobs list: an owner's jobs split into a live view and an archive.

use sqlx::Row;

use super::{Store, StoreError};

/// Most rows [`Store::list_jobs_page`] returns.
pub const LIST_LIMIT: i64 = 100;

const LIST_JOBS_PAGE: &str = "\
SELECT job_id, state, box, repo, \
    (EXTRACT(EPOCH FROM created_at) * 1000)::bigint AS created_ms, \
    (EXTRACT(EPOCH FROM finished_at) * 1000)::bigint AS finished_ms, \
    GREATEST(EXTRACT(EPOCH FROM (finished_at - COALESCE(claimed_at, created_at))), 0)::bigint \
        AS duration_s \
FROM jobs \
WHERE user_id = $1 \
  AND ($2::text IS NULL OR state = $2) \
  AND ($3::text IS NULL OR box = $3) \
  AND ($4::text IS NULL OR repo = $4) \
  AND ($5::bigint IS NULL OR created_at >= to_timestamp($5::double precision / 1000.0)) \
  AND COALESCE(state IN ('SUCCEEDED', 'FAILED', 'CANCELLED', 'LOST') \
        AND finished_at < now() - interval '7 days', false) = $6 \
ORDER BY created_at DESC, job_id DESC \
LIMIT $7";

/// Filters for [`Store::list_jobs_page`]. Every value is a bound parameter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobsPageFilters {
    /// Exact job state text such as `RUNNING`.
    pub status: Option<String>,
    /// Exact Box name the job ran on.
    pub r#box: Option<String>,
    /// Exact repository.
    pub repo: Option<String>,
    /// Earliest creation time in milliseconds since the epoch.
    pub since_ms: Option<i64>,
    /// `true` lists terminal jobs finished over 7 days ago by the database clock; `false`
    /// lists everything else.
    pub archived: bool,
}

/// One row of the jobs list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobPageRow {
    /// Job id.
    pub job_id: String,
    /// Job state text.
    pub state: String,
    /// Box name label, empty before a claim.
    pub r#box: String,
    /// Repository.
    pub repo: String,
    /// Creation time in milliseconds since the epoch.
    pub created_ms: u64,
    /// Finish time in milliseconds since the epoch.
    pub finished_ms: Option<u64>,
    /// Seconds from claim (or creation when never claimed) to finish.
    pub duration_s: Option<u64>,
}

impl Store {
    /// Lists up to [`LIST_LIMIT`] jobs of `owner`, newest first, narrowed by `filters`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when the query fails.
    pub async fn list_jobs_page(
        &self,
        owner: i64,
        filters: &JobsPageFilters,
    ) -> Result<Vec<JobPageRow>, StoreError> {
        let rows = sqlx::query(LIST_JOBS_PAGE)
            .bind(owner)
            .bind(filters.status.as_deref())
            .bind(filters.r#box.as_deref())
            .bind(filters.repo.as_deref())
            .bind(filters.since_ms)
            .bind(filters.archived)
            .bind(LIST_LIMIT)
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| {
                let created: i64 = row.try_get("created_ms")?;
                let finished: Option<i64> = row.try_get("finished_ms")?;
                let duration: Option<i64> = row.try_get("duration_s")?;
                Ok(JobPageRow {
                    job_id: row.try_get("job_id")?,
                    state: row.try_get("state")?,
                    r#box: row.try_get("box")?,
                    repo: row.try_get("repo")?,
                    created_ms: created.unsigned_abs(),
                    finished_ms: finished.map(i64::unsigned_abs),
                    duration_s: duration.map(i64::unsigned_abs),
                })
            })
            .collect()
    }
}
