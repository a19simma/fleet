//! The box facts store (ADR-0110): the latest snapshot of each box, one `box_facts` row per owner
//! and box name, replaced on every report. There is no history.

use fleet_proto::v1::{BoxFacts, ToolFact, ToolState};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

const UPSERT: &str = "\
INSERT INTO box_facts (owner_user_id, box_name, facts, taken_at) \
SELECT $1, $2, $3, now() WHERE \
EXISTS (SELECT 1 FROM managed_box WHERE name = $2 AND owner_user_id = $1 \
AND state NOT IN ('gone', 'failed_start', 'lost')) \
OR EXISTS (SELECT 1 FROM own_box WHERE name = $2 AND owner_user_id = $1 AND state = 'enrolled') \
ON CONFLICT (owner_user_id, box_name) DO UPDATE SET facts = EXCLUDED.facts, taken_at = now()";

const OF_OWNER: &str = "\
SELECT f.box_name, f.facts, (EXTRACT(EPOCH FROM f.taken_at) * 1000)::bigint FROM box_facts f \
WHERE f.owner_user_id = $1 AND ($2 = '' OR f.box_name = $2) AND (\
EXISTS (SELECT 1 FROM managed_box m WHERE m.name = f.box_name AND m.owner_user_id = f.owner_user_id \
AND m.state NOT IN ('gone', 'failed_start', 'lost')) \
OR EXISTS (SELECT 1 FROM own_box o WHERE o.name = f.box_name AND o.owner_user_id = f.owner_user_id \
AND o.state = 'enrolled')) ORDER BY f.taken_at DESC LIMIT 2";

const OF_ANY: &str = "\
SELECT f.box_name, f.facts, (EXTRACT(EPOCH FROM f.taken_at) * 1000)::bigint FROM box_facts f \
WHERE f.box_name = $1 AND (\
EXISTS (SELECT 1 FROM managed_box m WHERE m.name = f.box_name AND m.owner_user_id = f.owner_user_id \
AND m.state NOT IN ('gone', 'failed_start', 'lost')) \
OR EXISTS (SELECT 1 FROM own_box o WHERE o.name = f.box_name AND o.owner_user_id = f.owner_user_id \
AND o.state = 'enrolled')) ORDER BY f.taken_at DESC LIMIT 2";

/// Why a store call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FactsError {
    /// The reporting user does not own a live box of this name.
    NotOwner,
    /// No snapshot matches.
    NotFound,
    /// An empty name matched more than one box.
    Ambiguous,
    /// The store failed or a stored row did not parse.
    Storage,
}

/// A stored snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredFacts {
    /// The box the snapshot describes.
    pub box_name: String,
    /// The snapshot.
    pub facts: BoxFacts,
    /// Server time of the report, milliseconds since the epoch.
    pub taken_at_ms: u64,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct ToolJson {
    name: String,
    state: i32,
    path: String,
    version: String,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct FactsJson {
    fleetd_version: String,
    fleetd_build: String,
    image_digest: String,
    os: String,
    kernel: String,
    cpu_count: u32,
    memory_total_bytes: u64,
    jobs_disk_free_bytes: Option<u64>,
    home_disk_free_bytes: Option<u64>,
    job_slots: u32,
    login_names: Vec<String>,
    tools: Vec<ToolJson>,
}

impl From<&BoxFacts> for FactsJson {
    fn from(facts: &BoxFacts) -> Self {
        Self {
            fleetd_version: facts.fleetd_version.clone(),
            fleetd_build: facts.fleetd_build.clone(),
            image_digest: facts.image_digest.clone(),
            os: facts.os.clone(),
            kernel: facts.kernel.clone(),
            cpu_count: facts.cpu_count,
            memory_total_bytes: facts.memory_total_bytes,
            jobs_disk_free_bytes: facts.jobs_disk_free_bytes,
            home_disk_free_bytes: facts.home_disk_free_bytes,
            job_slots: facts.job_slots,
            login_names: facts.login_names.clone(),
            tools: facts
                .tools
                .iter()
                .map(|tool| ToolJson {
                    name: tool.name.clone(),
                    state: tool.state,
                    path: tool.path.clone(),
                    version: tool.version.clone(),
                })
                .collect(),
        }
    }
}

impl From<FactsJson> for BoxFacts {
    fn from(json: FactsJson) -> Self {
        Self {
            fleetd_version: json.fleetd_version,
            fleetd_build: json.fleetd_build,
            image_digest: json.image_digest,
            os: json.os,
            kernel: json.kernel,
            cpu_count: json.cpu_count,
            memory_total_bytes: json.memory_total_bytes,
            jobs_disk_free_bytes: json.jobs_disk_free_bytes,
            home_disk_free_bytes: json.home_disk_free_bytes,
            job_slots: json.job_slots,
            login_names: json.login_names,
            tools: json
                .tools
                .into_iter()
                .map(|tool| ToolFact {
                    name: tool.name,
                    state: ToolState::try_from(tool.state)
                        .unwrap_or(ToolState::Unspecified)
                        .into(),
                    path: tool.path,
                    version: tool.version,
                })
                .collect(),
        }
    }
}

type Row = (String, serde_json::Value, i64);

fn stored(row: Row) -> Result<StoredFacts, FactsError> {
    let (box_name, json, taken) = row;
    let facts: FactsJson = serde_json::from_value(json).map_err(|_| FactsError::Storage)?;
    Ok(StoredFacts {
        box_name,
        facts: facts.into(),
        taken_at_ms: u64::try_from(taken).map_err(|_| FactsError::Storage)?,
    })
}

fn storage(_: sqlx::Error) -> FactsError {
    FactsError::Storage
}

/// The box facts store over the server's pool.
#[derive(Debug, Clone)]
pub struct BoxFactsStore {
    pool: PgPool,
}

impl BoxFactsStore {
    /// Wraps `pool`.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Replaces the snapshot of `box_name`. The caller validated `facts`.
    ///
    /// # Errors
    ///
    /// [`FactsError::NotOwner`] when `user_id` owns no live box of this name, and
    /// [`FactsError::Storage`].
    pub async fn put(
        &self,
        user_id: i64,
        box_name: &str,
        facts: &BoxFacts,
    ) -> Result<(), FactsError> {
        let json = serde_json::to_value(FactsJson::from(facts)).map_err(|_| FactsError::Storage)?;
        let done = sqlx::query(UPSERT)
            .bind(user_id)
            .bind(box_name)
            .bind(json)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        if done.rows_affected() == 0 {
            return Err(FactsError::NotOwner);
        }
        Ok(())
    }

    /// Reads the snapshot of a box `user_id` owns. An empty `box_name` picks the caller's only
    /// box with facts.
    ///
    /// # Errors
    ///
    /// [`FactsError::NotFound`], [`FactsError::Ambiguous`] and [`FactsError::Storage`].
    pub async fn of_owner(&self, user_id: i64, box_name: &str) -> Result<StoredFacts, FactsError> {
        let mut rows: Vec<Row> = sqlx::query_as(OF_OWNER)
            .bind(user_id)
            .bind(box_name)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
        if rows.len() > 1 {
            return Err(FactsError::Ambiguous);
        }
        rows.pop().map_or(Err(FactsError::NotFound), stored)
    }

    /// Reads the snapshot of the box `box_name`, whoever owns it.
    ///
    /// # Errors
    ///
    /// [`FactsError::NotFound`], [`FactsError::Ambiguous`] when two owners hold a live box of
    /// this name, and [`FactsError::Storage`].
    pub async fn of_any(&self, box_name: &str) -> Result<StoredFacts, FactsError> {
        let mut rows: Vec<Row> = sqlx::query_as(OF_ANY)
            .bind(box_name)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
        if rows.len() > 1 {
            return Err(FactsError::Ambiguous);
        }
        rows.pop().map_or(Err(FactsError::NotFound), stored)
    }
}
