//! Read model for the Boxes page: the viewer's own Boxes and unseen Box tokens.

use sqlx::Row;

use super::{Store, StoreError};

const LIST_BOXES_PAGE: &str = "\
SELECT t.box_name AS name, \
    COALESCE(b.fleetd_version, '') AS fleetd_version, \
    CASE WHEN b.last_heartbeat_at IS NULL THEN NULL \
        ELSE GREATEST(EXTRACT(EPOCH FROM (now() - b.last_heartbeat_at)), 0)::bigint END \
        AS heartbeat_age_s, \
    CASE WHEN b.last_heartbeat_at IS NULL THEN 'never' \
        WHEN now() - b.last_heartbeat_at < interval '90 seconds' THEN 'live' \
        WHEN now() - b.last_heartbeat_at < interval '10 minutes' THEN 'stale' \
        ELSE 'lost' END AS state, \
    EXISTS (SELECT 1 FROM jobs j WHERE j.box = t.box_name AND j.state = 'RUNNING') AS busy, \
    (SELECT j.job_id FROM jobs j \
        WHERE j.box = t.box_name AND j.state = 'RUNNING' AND j.user_id = $1 \
        ORDER BY j.claimed_at DESC NULLS LAST, j.job_id DESC LIMIT 1) AS running_job_id \
FROM box_tokens t LEFT JOIN boxes b ON b.box = t.box_name \
WHERE t.user_id = $1 AND t.revoked_at IS NULL AND t.expires_at > now() \
ORDER BY t.box_name";

const PAGE_NOW_MS: &str = "SELECT (EXTRACT(EPOCH FROM now()) * 1000)::bigint";

/// Liveness of a Box on the Boxes page, from the database clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxPageState {
    /// Heartbeat under 90 seconds old.
    Live,
    /// Heartbeat under 10 minutes old.
    Stale,
    /// Heartbeat 10 minutes old or older.
    Lost,
    /// The viewer holds an active token for the name and no heartbeat exists.
    Never,
}

impl BoxPageState {
    fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "live" => Ok(Self::Live),
            "stale" => Ok(Self::Stale),
            "lost" => Ok(Self::Lost),
            "never" => Ok(Self::Never),
            _ => Err(StoreError::OutOfRange("box page state")),
        }
    }
}

/// One Box the viewer owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxPageRow {
    /// Box name.
    pub name: String,
    /// Liveness.
    pub state: BoxPageState,
    /// Version fleetd reported, empty when the Box never reported.
    pub fleetd_version: String,
    /// Seconds since the last heartbeat, `None` for [`BoxPageState::Never`].
    pub heartbeat_age_s: Option<u64>,
    /// A job of any owner runs on the Box.
    pub busy: bool,
    /// The running job on the Box, only when the viewer owns it.
    pub running_job_id: Option<String>,
}

/// The Boxes page snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxesPage {
    /// Database time of the snapshot in milliseconds since the epoch.
    pub as_of_ms: u64,
    /// Boxes ordered by name.
    pub rows: Vec<BoxPageRow>,
}

impl Store {
    /// Lists the Boxes `viewer_user_id` owns, in one `REPEATABLE READ` snapshot.
    ///
    /// A Box is owned when an active (unrevoked, unexpired) Box token issued by the viewer
    /// names it. A name with no `boxes` row or no heartbeat is [`BoxPageState::Never`].
    /// Another user's tokens, labels, job ids and session text never reach the result.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when a query fails.
    pub async fn list_boxes_page(&self, viewer_user_id: i64) -> Result<BoxesPage, StoreError> {
        let mut tx = self.begin_read().await?;
        let as_of: i64 = sqlx::query_scalar(PAGE_NOW_MS).fetch_one(&mut *tx).await?;
        let rows = sqlx::query(LIST_BOXES_PAGE)
            .bind(viewer_user_id)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let age: Option<i64> = row.try_get("heartbeat_age_s")?;
            let state: String = row.try_get("state")?;
            out.push(BoxPageRow {
                name: row.try_get("name")?,
                state: BoxPageState::parse(&state)?,
                fleetd_version: row.try_get("fleetd_version")?,
                heartbeat_age_s: age.map(i64::unsigned_abs),
                busy: row.try_get("busy")?,
                running_job_id: row.try_get("running_job_id")?,
            });
        }
        Ok(BoxesPage {
            as_of_ms: as_of.unsigned_abs(),
            rows: out,
        })
    }
}
