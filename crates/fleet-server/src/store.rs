//! Postgres storage: ingest transaction, heartbeat upsert, fleet read model and jobs.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use fleet_core::model_allowlist::{ModelAllowlist, ModelDenied};
use fleet_core::{BoxName, Envelope, EventId, LoginName, SCHEMA_VERSION};
use fleet_proto::v1::{
    BoxStatus, BoxView, CiRetry, CiState, GetJobTranscriptReply, GetProfileBlobReply,
    GetStatsReply, GetStatsRequest, HeartbeatRequest, Job, JobCi, JobKind, JobState, JobVerdict,
    ProfileRef, ReadJobEventsReply, ReadTranscriptReply, ReportJobReply, ReportJobRequest,
    SessionState, SessionView, SubmitBatchReply, SubmitBatchRequest, SubmitJobRequest,
    SubmitJudgeRequest, TranscriptChunk,
};
use fleet_proto::{DEFAULT_CI_RETRIES, MAX_CI_RETRIES};
use fleet_proto::{layer_pins_from_wire, layer_pins_to_wire};
use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, Row, Transaction};

use crate::batches::{self, BatchInvalid};
use crate::cred::clock::{Clock, SystemClock};
use crate::environments::{self, EnvPin, EnvRequest, PinRefusal};
use crate::jobs::{
    JobInvalid, MAX_CHUNKS_PER_REPORT, MAX_PHASE_CHARS, MAX_PROGRESS_CHARS, MAX_TRANSCRIPT_BYTES,
    MAX_TRANSCRIPT_ROWS, MIN_CHUNK_COST_BYTES, NewJob, validate_ci, validate_job_id,
    validate_judge, validate_submit, validate_terminal, validate_verdict,
};
use crate::layers;
use crate::profiles::{self, ProfileContent, ProfileFault, Viewer};
use crate::projection::{Projection, State, project};
use crate::stats;
use crate::telemetry;

pub mod boxes_page;

/// The Platform pin columns of a Job insert, in the order [`platform_pin!`] fills them.
macro_rules! platform_pin_columns {
    () => {
        "platform_off, platform_layer_version, platform_layer_hash"
    };
}

/// The values for [`platform_pin_columns!`]: the shared Platform pin rule of every Job insert.
///
/// `off` is a SQL boolean that records `platform_off`; when it holds nothing is pinned.
/// Otherwise the newest Platform layer version at or below the SQL integer `upto` is pinned,
/// and with none stored the pin stays unset (ADR-0080). A new Job passes the largest `integer` and
/// a CI fix Job passes its parent's pinned version, so it copies the parent's pin. A judge Job
/// passes `true` for `off` and pins nothing.
macro_rules! platform_pin {
    ($off:literal, $upto:literal) => {
        concat!(
            "(",
            $off,
            "), ",
            "(SELECT v.version FROM platform_layer_versions v WHERE NOT (",
            $off,
            ") \
AND v.version <= (",
            $upto,
            ") ORDER BY v.version DESC LIMIT 1), ",
            "(SELECT v.hash FROM platform_layer_versions v WHERE NOT (",
            $off,
            ") \
AND v.version <= (",
            $upto,
            ") ORDER BY v.version DESC LIMIT 1)"
        )
    };
}

pub(crate) use {platform_pin, platform_pin_columns};

mod ci_retry;
pub mod jobs_page;
mod work;

pub use work::{BRIEF_TOKEN_BUDGET, BYTES_PER_TOKEN, MAX_BRIEF_CANDIDATES, MAX_OCCURRENCES};
pub use work::{
    DEFAULT_LEASE_TTL_SECS, MAX_EVIDENCE_BYTES, MAX_EVIDENCE_INPUT_BYTES, MAX_LEASE_TTL_SECS,
    MAX_REAP_BATCH, MIN_LEASE_TTL_SECS, REASON_DECIDED, REASON_DOES_NOT_APPLY, REASON_STALE,
    REASON_TOO_MANY_PENDING, WorkFault,
};

use ci_retry::{ROOT_ID, decide_ci_retry};

/// The column list of a `jobs` row as one string literal, for `concat!` in each statement.
///
/// A macro because `concat!` cannot take a `const`. It holds the timestamps as epoch
/// milliseconds and the profile hash as hex.
macro_rules! job_columns {
    () => {
        "job_id, idempotency_key, prompt, repo, base_ref, open_pr, state, box, attempt, \
progress, phase, branch, pr_url, error, exit_code, cancel_requested, batch_id, \
kind, user_id, agent, profile_tools_granted, (environment_id IS NOT NULL) AS has_environment, target_job_id, parent_job_id, ci_retry_attempt, ci_retry, ci_state, ci_url, profile_name, profile_version, encode(profile_hash, 'hex') AS profile_hash, \
platform_layer_version, platform_layer_hash, platform_off, box_layer_version, box_layer_hash, \
claude_login, queue_reason, \
(EXTRACT(EPOCH FROM lease_expires_at) * 1000)::bigint AS lease_ms, \
(EXTRACT(EPOCH FROM created_at) * 1000)::bigint AS created_ms, \
(EXTRACT(EPOCH FROM claimed_at) * 1000)::bigint AS claimed_ms, \
(EXTRACT(EPOCH FROM finished_at) * 1000)::bigint AS finished_ms, \
(EXTRACT(EPOCH FROM ci_checked_at) * 1000)::bigint AS ci_checked_ms"
    };
}

const INSERT_EVENTS: &str = "\
INSERT INTO events (box, id, boot_id, seq, schema_version, source, kind, captured_at_ms, \
    occurred_at_ms, session_id, prompt_id, workdir, payload) \
SELECT t.box, t.id, t.boot_id, t.seq, t.schema_version, t.source, t.kind, t.captured_at_ms, \
    t.occurred_at_ms, t.session_id, t.prompt_id, t.workdir, t.payload::jsonb \
FROM UNNEST($1::text[], $2::text[], $3::text[], $4::bigint[], $5::integer[], $6::text[], \
    $7::text[], $8::bigint[], $9::bigint[], $10::text[], $11::text[], $12::text[], $13::text[]) \
    AS t(box, id, boot_id, seq, schema_version, source, kind, captured_at_ms, occurred_at_ms, \
    session_id, prompt_id, workdir, payload) \
ON CONFLICT (box, id) DO NOTHING \
RETURNING box, id";

const UPSERT_SESSION: &str = "\
INSERT INTO sessions AS s (box, session_id, kind, state, state_at, workdir, last_prompt, \
    last_message, last_notification, last_event_at, last_event_kind, state_event_at) \
SELECT $1::text, $2::text, $3::text, $4::text, \
    LEAST(to_timestamp($5::bigint::double precision / 1000.0), now()), \
    $6::text, $7::text, $8::text, $9::text, \
    LEAST(to_timestamp($5::bigint::double precision / 1000.0), now()), $10::text, \
    LEAST(to_timestamp($5::bigint::double precision / 1000.0), now()) \
WHERE $13::boolean OR EXISTS (SELECT 1 FROM sessions e WHERE e.box = $1 AND e.session_id = $2) \
ON CONFLICT (box, session_id) DO UPDATE SET \
    state = CASE WHEN $11::boolean AND EXCLUDED.state_event_at >= s.state_event_at \
        AND (s.state <> 'ended' OR $12::boolean) \
        THEN EXCLUDED.state ELSE s.state END, \
    state_at = CASE WHEN $11::boolean AND EXCLUDED.state_event_at >= s.state_event_at \
        AND (s.state <> 'ended' OR $12::boolean) \
        AND s.state <> EXCLUDED.state THEN EXCLUDED.state_at ELSE s.state_at END, \
    state_event_at = CASE WHEN $11::boolean \
        THEN GREATEST(s.state_event_at, EXCLUDED.state_event_at) ELSE s.state_event_at END, \
    workdir = COALESCE(EXCLUDED.workdir, s.workdir), \
    last_prompt = COALESCE(EXCLUDED.last_prompt, s.last_prompt), \
    last_message = COALESCE(EXCLUDED.last_message, s.last_message), \
    last_notification = COALESCE(EXCLUDED.last_notification, s.last_notification), \
    last_event_at = GREATEST(s.last_event_at, EXCLUDED.last_event_at), \
    last_event_kind = CASE WHEN EXCLUDED.last_event_at >= s.last_event_at \
        THEN EXCLUDED.last_event_kind ELSE s.last_event_kind END";

const TOUCH_BOX: &str = "\
INSERT INTO boxes AS b (box, hostname, machine_id, boot_id, last_event_at, identity_at_ms) \
VALUES ($1, $2, $3, $4, now(), \
    LEAST($5::bigint, (extract(epoch FROM clock_timestamp()) * 1000)::bigint)) \
ON CONFLICT (box) DO UPDATE SET \
    hostname = CASE WHEN EXCLUDED.identity_at_ms >= b.identity_at_ms \
        THEN EXCLUDED.hostname ELSE b.hostname END, \
    machine_id = CASE WHEN EXCLUDED.identity_at_ms >= b.identity_at_ms \
        THEN EXCLUDED.machine_id ELSE b.machine_id END, \
    boot_id = CASE WHEN EXCLUDED.identity_at_ms >= b.identity_at_ms \
        THEN EXCLUDED.boot_id ELSE b.boot_id END, \
    identity_at_ms = GREATEST(b.identity_at_ms, EXCLUDED.identity_at_ms), \
    last_event_at = now()";

const UPSERT_HEARTBEAT: &str = "\
INSERT INTO boxes AS b (box, hostname, machine_id, boot_id, fleetd_version, \
    last_heartbeat_at, state, identity_at_ms) \
VALUES ($1, $2, $3, $4, $5, now(), $6::text::jsonb, \
    (extract(epoch FROM clock_timestamp()) * 1000)::bigint) \
ON CONFLICT (box) DO UPDATE SET \
    hostname = CASE WHEN EXCLUDED.identity_at_ms >= b.identity_at_ms \
        THEN EXCLUDED.hostname ELSE b.hostname END, \
    machine_id = CASE WHEN EXCLUDED.identity_at_ms >= b.identity_at_ms \
        THEN EXCLUDED.machine_id ELSE b.machine_id END, \
    boot_id = CASE WHEN EXCLUDED.identity_at_ms >= b.identity_at_ms \
        THEN EXCLUDED.boot_id ELSE b.boot_id END, \
    identity_at_ms = GREATEST(b.identity_at_ms, EXCLUDED.identity_at_ms), \
    fleetd_version = COALESCE(NULLIF(EXCLUDED.fleetd_version, ''), b.fleetd_version), \
    last_heartbeat_at = now(), \
    state = EXCLUDED.state";

const LIST_BOXES: &str = "\
SELECT box, hostname, boot_id, fleetd_version, \
    state->>'queue_pending' AS queue_pending, \
    state->>'queue_oldest_age_s' AS queue_oldest_age_s, \
    CASE WHEN last_heartbeat_at IS NULL THEN NULL \
        ELSE GREATEST(EXTRACT(EPOCH FROM (now() - last_heartbeat_at)), 0)::bigint END \
        AS heartbeat_age_s, \
    CASE WHEN last_heartbeat_at IS NULL THEN 'unknown' \
        WHEN now() - last_heartbeat_at < interval '90 seconds' THEN 'live' \
        WHEN now() - last_heartbeat_at < interval '10 minutes' THEN 'stale' \
        ELSE 'lost' END AS status \
FROM boxes \
WHERE $1::text IS NULL OR box = $1 \
ORDER BY box";

const LIST_SESSIONS: &str = "\
SELECT box, session_id, kind, state, workdir, last_prompt, last_message, \
    GREATEST(EXTRACT(EPOCH FROM (now() - state_at)), 0)::bigint AS state_age_s, \
    GREATEST(EXTRACT(EPOCH FROM (now() - last_event_at)), 0)::bigint AS last_event_age_s \
FROM sessions \
WHERE $1::text IS NULL OR box = $1 \
ORDER BY box, last_event_at DESC, session_id";

const SELECT_JOB_BY_KEY: &str = concat!(
    "SELECT ",
    job_columns!(),
    " FROM jobs WHERE idempotency_key = $1"
);

const INSERT_JOB: &str = concat!(
    "INSERT INTO jobs (job_id, idempotency_key, prompt, repo, base_ref, branch, open_pr, user_id, \
agent, environment_id, environment_version, claude_login, ",
    platform_pin_columns!(),
    ") VALUES ($1, $2, $3, $4, $5, 'swarm/' || $1, $6, $7, $8, $9, $10, $12, ",
    platform_pin!("$11::boolean", "2147483647"),
    ") ON CONFLICT (idempotency_key) DO NOTHING RETURNING job_id"
);

const LOGIN_STATE: &str = "SELECT CASE WHEN login_removing_at IS NOT NULL THEN 'removing' \
ELSE login_state END FROM credentials \
WHERE user_id = $1 AND kind = 'claude_login' AND host = 'claude' AND label = $2 \
AND tombstoned_at IS NULL FOR SHARE";

const STORED_PIN: &str = "SELECT environment_id, environment_version, profile_id, profile_hash, \
platform_off FROM jobs WHERE idempotency_key = $1";

type StoredPin = (Option<i64>, Option<i32>, Option<i64>, Option<Vec<u8>>, bool);

const KEY_EXISTS: &str = "SELECT EXISTS (SELECT 1 FROM jobs WHERE idempotency_key = $1)";

const INSERT_JOB_WITH_PROFILE: &str = concat!(
    "INSERT INTO jobs (job_id, idempotency_key, prompt, repo, base_ref, branch, open_pr, user_id, \
agent, profile_name, profile_id, profile_version, profile_hash, profile_tools_granted, \
environment_id, environment_version, claude_login, ",
    platform_pin_columns!(),
    ") VALUES ($1, $2, $3, $4, $5, 'swarm/' || $1, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $17, ",
    platform_pin!("$16::boolean", "2147483647"),
    ") ON CONFLICT (idempotency_key) DO NOTHING RETURNING job_id"
);

const INSERT_JUDGE: &str = concat!(
    "INSERT INTO jobs (job_id, idempotency_key, prompt, repo, base_ref, branch, open_pr, kind, \
target_job_id, user_id, agent, ",
    platform_pin_columns!(),
    ") SELECT $1, $2, $3, '', '', '', false, 'judge', t.job_id, COALESCE(t.user_id, $5), $6, ",
    platform_pin!("true", "2147483647"),
    " FROM jobs t \
WHERE t.job_id = $4 AND t.kind = 'agent' \
AND t.state IN ('SUCCEEDED', 'FAILED', 'CANCELLED', 'LOST') \
AND NOT EXISTS (\
SELECT 1 FROM jobs d WHERE d.target_job_id = t.job_id AND d.kind = 'judge' \
AND (d.state IN ('QUEUED', 'RUNNING') \
OR EXISTS (SELECT 1 FROM job_verdict v WHERE v.job_id = d.job_id))) \
ON CONFLICT (idempotency_key) DO NOTHING \
RETURNING job_id"
);

const SELECT_BOOTSTRAP_USER: &str = "SELECT bootstrap_user_id()";

const LOCK_JUDGE_TARGET: &str = "SELECT 1 FROM jobs WHERE job_id = $1 FOR NO KEY UPDATE";

const SELECT_KIND: &str = "SELECT kind FROM jobs WHERE job_id = $1";

const INSERT_VERDICT: &str = "\
INSERT INTO job_verdict (job_id, target_job_id, score, reason, judge_model) \
SELECT job_id, target_job_id, $2, $3, $4 FROM jobs WHERE job_id = $1 \
ON CONFLICT DO NOTHING";

const SELECT_JUDGE_TARGET: &str = "\
SELECT j.target_job_id FROM jobs j \
WHERE j.job_id = $1 AND j.attempt = $2 AND j.box = $3 AND j.kind = 'judge' \
AND j.state = 'RUNNING' AND j.lease_expires_at > now()";

const READ_ALL_TRANSCRIPT: &str = "\
SELECT seq, ts_ms, chunk, truncated FROM job_transcript \
WHERE job_id = $1 ORDER BY seq LIMIT $2";

const SELECT_JOB_BY_ID: &str = concat!(
    "SELECT ",
    job_columns!(),
    " FROM jobs WHERE job_id = $1 AND ($2::bigint IS NULL OR user_id = $2)"
);

const SELECT_OWNED_JOB: &str = "SELECT 1 FROM jobs WHERE job_id = $1 AND user_id = $2";

const SELECT_JOB_PINS: &str = "\
SELECT profile_name, profile_version, encode(profile_hash, 'hex') AS profile_hash, \
platform_layer_version, platform_layer_hash, platform_off, \
box_layer_version, box_layer_hash, box_layer_mismatch \
FROM jobs WHERE job_id = $1 AND user_id = $2";

const LIST_JOBS: &str = concat!(
    "SELECT ",
    job_columns!(),
    " FROM jobs WHERE ($1::text IS NULL OR state = $1) AND ($3::bigint IS NULL OR user_id = $3) \
ORDER BY created_at DESC, job_id DESC LIMIT $2"
);

const READ_TRANSCRIPT: &str = "\
SELECT seq, ts_ms, chunk, truncated FROM job_transcript \
WHERE job_id = $1 AND seq > $2 ORDER BY seq LIMIT $3";

const CLAIM_JOB: &str = concat!(
    "UPDATE jobs SET state = 'RUNNING', box = $1, attempt = attempt + 1, \
claimed_at = now(), lease_expires_at = now() + make_interval(secs => $2), \
box_layer_version = NULL, box_layer_hash = NULL, box_layer_mismatch = false, \
queue_reason = NULL \
WHERE job_id = ( \
SELECT job_id FROM jobs WHERE state = 'QUEUED' AND ($3::bigint IS NULL OR user_id = $3) \
AND (claude_login IS NULL OR ($3::bigint IS NOT NULL AND ((EXISTS ( \
SELECT 1 FROM managed_box mb WHERE mb.name = $1 AND mb.owner_user_id = $3) \
AND NOT EXISTS ( \
SELECT 1 FROM credentials p WHERE p.user_id = $3 AND p.kind = 'claude_login' \
AND p.host = 'claude' AND p.label = jobs.claude_login AND p.tombstoned_at IS NULL \
AND p.login_box LIKE 'own-%')) \
OR EXISTS ( \
SELECT 1 FROM own_box ob JOIN credentials c ON c.login_box = ob.name \
WHERE ob.name = $1 AND ob.owner_user_id = $3 AND ob.state = 'enrolled' \
AND c.user_id = $3 AND c.kind = 'claude_login' AND c.host = 'claude' \
AND c.label = jobs.claude_login AND c.tombstoned_at IS NULL)))) \
AND NOT EXISTS ( \
SELECT 1 FROM credentials l WHERE l.user_id = jobs.user_id AND l.kind = 'claude_login' \
AND l.host = 'claude' AND l.label = jobs.claude_login AND l.tombstoned_at IS NULL \
AND (l.login_removing_at IS NOT NULL OR l.limited_until > to_timestamp($4::bigint / 1000.0) OR ( \
SELECT count(*) FROM jobs r WHERE r.user_id = l.user_id AND r.claude_login = l.label \
AND r.state = 'RUNNING') >= login_cap(l.login_auth, l.max_jobs))) \
AND (not_before IS NULL OR not_before <= to_timestamp($4::bigint / 1000.0)) \
AND ",
    crate::fanout::fanout_margin_sql!("$1", "$5"),
    " ORDER BY created_at, job_id LIMIT 1 FOR UPDATE SKIP LOCKED) \
RETURNING ",
    job_columns!()
);

const LOCK_BOX_ROW: &str = "SELECT roll_started_at IS NOT NULL FROM managed_box \
WHERE name = $1 FOR SHARE";

const LOCK_OWNER_LOGINS: &str = "SELECT id FROM credentials WHERE user_id = $1 \
AND kind = 'claude_login' AND tombstoned_at IS NULL ORDER BY id FOR NO KEY UPDATE";

const SELECT_PROFILE_BLOB: &str = "SELECT content FROM profile_blob WHERE hash = $1";

const LOCK_LATEST_BOX_LAYER: &str = "SELECT version, hash FROM box_layer_versions \
WHERE user_id = $1 AND box_name = $2 ORDER BY version DESC LIMIT 1 FOR SHARE";

const PIN_BOX_LAYER: &str = "UPDATE jobs SET box_layer_version = $3, box_layer_hash = $4 \
WHERE job_id = $1 AND user_id = $2 AND (batch_id IS NULL OR EXISTS ( \
SELECT 1 FROM batch b WHERE b.batch_id = jobs.batch_id AND b.with_box_layer))";

const LOCK_CLAIM_BATCH: &str = "SELECT b.batch_id FROM batch b JOIN jobs j ON j.batch_id = b.batch_id \
WHERE j.job_id = $1 AND b.with_box_layer FOR UPDATE OF b";

const SET_BATCH_BOX_LAYER_REF: &str = "UPDATE batch b SET box_layer_ref_set = true, \
box_layer_ref_hash = j.box_layer_hash FROM jobs j \
WHERE b.batch_id = $1 AND j.job_id = $2 AND NOT b.box_layer_ref_set";

const MARK_BOX_LAYER_MISMATCH: &str = "UPDATE jobs j SET box_layer_mismatch = true FROM batch b \
WHERE j.job_id = $2 AND b.batch_id = $1 AND j.box_layer_hash IS NOT NULL \
AND b.box_layer_ref_hash IS DISTINCT FROM j.box_layer_hash";

/// Reads whether the stored Profile blob `hash` turns the Platform layer off, for a replayed
/// submit whose stored `platform_off` differs from the request.
async fn profile_platform_off(
    conn: &mut sqlx::PgConnection,
    hash: &[u8],
) -> Result<bool, StoreError> {
    let content: Vec<u8> = sqlx::query_scalar(SELECT_PROFILE_BLOB)
        .bind(hash)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(StoreError::UnknownProfile)?;
    let profile = fleet_core::Profile::from_stored_json(&content)
        .map_err(|_| profiles::blob_refusal(&content, "profile blob"))?;
    Ok(!profile.platform_layer.is_on())
}

async fn pin_box_layer(
    conn: &mut sqlx::PgConnection,
    job_id: &str,
    owner: i64,
    box_name: &BoxName,
) -> Result<(), StoreError> {
    let token: Option<i64> = sqlx::query_scalar(layers::LOCK_BOX_TOKEN)
        .bind(owner)
        .bind(box_name.as_str())
        .fetch_optional(&mut *conn)
        .await?;
    if token.is_none() {
        return Ok(());
    }
    let latest: Option<(i32, String)> = sqlx::query_as(LOCK_LATEST_BOX_LAYER)
        .bind(owner)
        .bind(box_name.as_str())
        .fetch_optional(&mut *conn)
        .await?;
    let Some((version, hash)) = latest else {
        return Ok(());
    };
    sqlx::query(PIN_BOX_LAYER)
        .bind(job_id)
        .bind(owner)
        .bind(version)
        .bind(hash)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn mark_batch_box_layer(
    conn: &mut sqlx::PgConnection,
    job_id: &str,
) -> Result<(), StoreError> {
    let batch_id: Option<String> = sqlx::query_scalar(LOCK_CLAIM_BATCH)
        .bind(job_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(batch_id) = batch_id else {
        return Ok(());
    };
    sqlx::query(SET_BATCH_BOX_LAYER_REF)
        .bind(&batch_id)
        .bind(job_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query(MARK_BOX_LAYER_MISMATCH)
        .bind(&batch_id)
        .bind(job_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

const CANCEL_JOB: &str = concat!(
    "UPDATE jobs SET \
state = CASE WHEN state = 'QUEUED' THEN 'CANCELLED' ELSE state END, \
finished_at = CASE WHEN state = 'QUEUED' THEN now() ELSE finished_at END, \
cancel_requested = cancel_requested OR state = 'RUNNING' \
WHERE job_id = $1 AND ($2::bigint IS NULL OR user_id = $2) \
RETURNING ",
    job_columns!()
);

const REPORT_JOB: &str = "\
UPDATE jobs SET phase = $4, progress = $5, \
lease_expires_at = now() + make_interval(secs => $6), \
state = COALESCE($7, state), \
finished_at = CASE WHEN $7::text IS NULL THEN finished_at ELSE now() END, \
pr_url = CASE WHEN $7::text IS NULL THEN pr_url ELSE $8 END, \
error = CASE WHEN $7::text IS NULL THEN error ELSE $9 END, \
exit_code = CASE WHEN $7::text IS NULL THEN exit_code ELSE $10 END, \
branch = COALESCE($11, branch) \
WHERE job_id = $1 AND attempt = $2 AND box = $3 AND state = 'RUNNING' \
AND ($7::text IS DISTINCT FROM 'CANCELLED' OR cancel_requested) \
RETURNING cancel_requested, transcript_bytes, \
(EXTRACT(EPOCH FROM lease_expires_at) * 1000)::bigint AS lease_ms";

const SELECT_CI: &str = "SELECT open_pr, kind, ci_state FROM jobs WHERE job_id = $1";

const SET_CI: &str = "\
UPDATE jobs SET ci_state = $2, ci_checked_at = now(), ci_url = $3 WHERE job_id = $1";

const INSERT_CI_LOG: &str = "\
INSERT INTO job_ci_log (job_id, log) VALUES ($1, $2) ON CONFLICT DO NOTHING";

const SELECT_CI_LOG: &str = "SELECT log FROM job_ci_log WHERE job_id = $1";

const END_CI: &str = "\
UPDATE jobs SET ci_state = 'timeout', ci_checked_at = now() \
WHERE job_id = $1 AND ci_state = 'pending'";

const REAP_EXPIRED: &str = "\
UPDATE jobs SET state = 'LOST', finished_at = now(), error = 'lease expired', \
ci_state = CASE WHEN ci_state = 'pending' THEN 'timeout' ELSE ci_state END, \
ci_checked_at = CASE WHEN ci_state = 'pending' THEN now() ELSE ci_checked_at END \
WHERE state = 'RUNNING' AND lease_expires_at < now()";

const PRUNE_EVENTS: &str = "\
WITH doomed AS (\
SELECT e.job_id, e.seq FROM job_event e JOIN jobs j ON j.job_id = e.job_id \
WHERE j.state IN ('SUCCEEDED', 'FAILED', 'CANCELLED', 'LOST') \
AND COALESCE(j.finished_at, j.created_at) < now() - make_interval(days => $1) \
LIMIT $2 FOR UPDATE OF e SKIP LOCKED) \
DELETE FROM job_event d USING doomed WHERE d.job_id = doomed.job_id AND d.seq = doomed.seq";

const PRUNE_SUMMARIES: &str = "\
WITH old_logs AS (\
SELECT l.job_id FROM job_ci_log l JOIN jobs j ON j.job_id = l.job_id \
WHERE j.state IN ('SUCCEEDED', 'FAILED', 'CANCELLED', 'LOST') \
AND COALESCE(j.finished_at, j.created_at) < now() - make_interval(days => $1) \
LIMIT $2 FOR UPDATE OF l SKIP LOCKED), \
cleared AS (DELETE FROM job_ci_log c USING old_logs WHERE c.job_id = old_logs.job_id), \
timing_old AS (\
SELECT t.job_id FROM job_timing t JOIN jobs j ON j.job_id = t.job_id \
WHERE j.state IN ('SUCCEEDED', 'FAILED', 'CANCELLED', 'LOST') \
AND COALESCE(j.finished_at, j.created_at) < now() - make_interval(days => $1) \
LIMIT $2 FOR UPDATE OF t SKIP LOCKED), \
timing_cleared AS (DELETE FROM job_timing x USING timing_old WHERE x.job_id = timing_old.job_id), \
spans_old AS (\
SELECT p.job_id, p.seq FROM job_timing_spans p JOIN jobs j ON j.job_id = p.job_id \
WHERE j.state IN ('SUCCEEDED', 'FAILED', 'CANCELLED', 'LOST') \
AND COALESCE(j.finished_at, j.created_at) < now() - make_interval(days => $1) \
LIMIT $2 FOR UPDATE OF p SKIP LOCKED), \
spans_cleared AS (DELETE FROM job_timing_spans x USING spans_old WHERE x.job_id = spans_old.job_id AND x.seq = spans_old.seq), \
shell_old AS (\
SELECT m.job_id, m.seq FROM job_shell_commands m JOIN jobs j ON j.job_id = m.job_id \
WHERE j.state IN ('SUCCEEDED', 'FAILED', 'CANCELLED', 'LOST') \
AND COALESCE(j.finished_at, j.created_at) < now() - make_interval(days => $1) \
LIMIT $2 FOR UPDATE OF m SKIP LOCKED), \
shell_cleared AS (DELETE FROM job_shell_commands x USING shell_old WHERE x.job_id = shell_old.job_id AND x.seq = shell_old.seq), \
log_old AS (\
SELECT g.job_id, g.command_id, g.seq FROM job_shell_log_chunks g JOIN jobs j ON j.job_id = g.job_id \
WHERE j.state IN ('SUCCEEDED', 'FAILED', 'CANCELLED', 'LOST') \
AND COALESCE(j.finished_at, j.created_at) < now() - make_interval(days => $1) \
LIMIT $2 FOR UPDATE OF g SKIP LOCKED), \
log_cleared AS (DELETE FROM job_shell_log_chunks x USING log_old WHERE x.job_id = log_old.job_id AND x.command_id = log_old.command_id AND x.seq = log_old.seq), \
doomed AS (\
SELECT s.job_id FROM job_summary s JOIN jobs j ON j.job_id = s.job_id \
WHERE j.state IN ('SUCCEEDED', 'FAILED', 'CANCELLED', 'LOST') \
AND COALESCE(j.finished_at, j.created_at) < now() - make_interval(days => $1) \
LIMIT $2 FOR UPDATE OF s SKIP LOCKED) \
DELETE FROM job_summary d USING doomed WHERE d.job_id = doomed.job_id";

const TRANSCRIPT_STATE: &str = "\
SELECT count(*), COALESCE(bool_or(truncated), false) FROM job_transcript WHERE job_id = $1";

const TRANSCRIPT_KNOWN_SEQS: &str = "\
SELECT seq FROM job_transcript WHERE job_id = $1 AND seq = ANY($2)";

const TRANSCRIPT_PREFIX: &str = "\
SELECT COALESCE(max(seq), 0) FROM ( \
SELECT seq, seq - row_number() OVER (ORDER BY seq) AS gap \
FROM job_transcript WHERE job_id = $1) s WHERE gap = 0";

const INSERT_CHUNKS: &str = "\
INSERT INTO job_transcript (job_id, seq, ts_ms, chunk, truncated) \
SELECT $1, t.seq, t.ts_ms, t.chunk, t.truncated \
FROM UNNEST($2::bigint[], $3::bigint[], $4::text[], $5::boolean[]) \
AS t(seq, ts_ms, chunk, truncated) \
ON CONFLICT DO NOTHING";

const SET_TRANSCRIPT_BYTES: &str = "UPDATE jobs SET transcript_bytes = $2 WHERE job_id = $1";

/// Lease granted to a claimed job when the store is not configured otherwise.
pub const DEFAULT_LEASE: Duration = Duration::from_secs(120);

const NOW_MS: &str = "SELECT (EXTRACT(EPOCH FROM now()) * 1000)::bigint";
pub(crate) const NOW_SECONDS: &str = "SELECT CEIL(EXTRACT(EPOCH FROM now()))::bigint";

/// Jobs `list_jobs` returns when the request sets no limit.
pub const DEFAULT_LIST_LIMIT: u32 = 50;
/// Most jobs `list_jobs` returns.
pub const MAX_LIST_LIMIT: u32 = 200;
/// Chunks `read_transcript` returns when the request sets no limit.
pub const DEFAULT_TRANSCRIPT_LIMIT: u32 = 100;
/// Most chunks `read_transcript` returns.
pub const MAX_TRANSCRIPT_LIMIT: u32 = 500;
/// Events `read_job_events` returns when the request sets no limit.
pub const DEFAULT_EVENTS_LIMIT: u32 = 200;
/// Most events `read_job_events` returns.
pub const MAX_EVENTS_LIMIT: u32 = 1000;

/// Last millisecond of the year 9999, the largest timestamp an event may carry.
pub const MAX_TS_MS: u64 = 253_402_300_799_999;

/// Why a store call failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum StoreError {
    /// Postgres or the connection pool failed.
    Database(sqlx::Error),
    /// Applying the embedded migrations failed.
    Migrate(sqlx::migrate::MigrateError),
    /// A stored value does not fit the type the read model needs.
    OutOfRange(&'static str),
    /// A job request failed validation.
    InvalidJob(JobInvalid),
    /// An idempotency key was reused with different submit parameters. The handler maps
    /// this to gRPC `ALREADY_EXISTS`.
    KeyConflict,
    /// A report named a job that is missing, not running, held by another box or at
    /// another attempt. The handler maps this to gRPC `FAILED_PRECONDITION`. No input is
    /// kept.
    StaleReport,
    /// A transcript chunk has a sequence number or text the store cannot keep. Nothing is
    /// stored.
    InvalidChunk,
    /// A telemetry event or summary has a value the store cannot keep. Nothing is stored.
    InvalidTelemetry,
    /// A report carries more telemetry events than [`fleet_proto::MAX_EVENTS_PER_REPORT`].
    TelemetryTooLarge,
    /// A get, cancel or transcript read named a job that does not exist. The handler maps
    /// this to gRPC `NOT_FOUND`.
    NotFound,
    /// A profile request failed validation. Nothing is stored.
    InvalidProfile(ProfileFault),
    /// A batch request failed validation. Nothing is stored.
    InvalidBatch(BatchInvalid),
    /// A batch named a profile that has no version. The handler maps this to gRPC
    /// `NOT_FOUND`. The error carries no data.
    UnknownProfile,
    /// A save, a submit or a blob serve involved a profile with `tools`, or a save named a `tool`
    /// catalog item, and the responsible user does not hold `profile:tools`. The handler maps
    /// this to gRPC `PERMISSION_DENIED`. The error carries no data.
    ToolsNotGranted,
    /// A profile save, a submit, a batch submit or a profile blob read named a model outside
    /// the allowlist. The blob read refuses a job queued before the list was set or narrowed. The
    /// handler maps this to gRPC `PERMISSION_DENIED`. The name is escaped and capped by
    /// [`ModelDenied`].
    ModelDenied(ModelDenied),
    /// The catalog snapshot stored on a leased job passes the item or byte cap of the wire
    /// contract. The handler maps this to gRPC `UNAVAILABLE` with a fixed message.
    CatalogTooLarge,
    /// A profile blob read did not match a live lease, or no such job exists. The handler
    /// maps this to gRPC `PERMISSION_DENIED`. The error carries no data.
    LeaseDenied,
    /// A work tracker call refused. See [`WorkFault`].
    Work(WorkFault),
    /// A submit named an Environment the submitter does not own or that does not exist, or
    /// came from the legacy path that has no user. One variant for both causes, so no
    /// caller can tell a foreign name from an unknown one. The handler maps this to gRPC
    /// `NOT_FOUND`.
    UnknownEnvironment,
    /// A submit named an Environment that has no version yet. The handler maps this to gRPC
    /// `NOT_FOUND`.
    EnvironmentWithoutVersion,
    /// A submit named an Environment whose latest version holds a script and the submitter no
    /// longer holds `env:scripts`. The handler maps this to gRPC `PERMISSION_DENIED`.
    EnvironmentScriptsNotGranted,
    /// A submit named a login the submitter does not hold, or came from the legacy path that has
    /// no user. The handler maps this to gRPC `NOT_FOUND`.
    UnknownLogin,
    /// A submit named a login whose state is not `ready`. The handler maps this to gRPC
    /// `FAILED_PRECONDITION`.
    LoginNotReady,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(err) => write!(f, "database error: {err}"),
            Self::Migrate(err) => write!(f, "migration error: {err}"),
            Self::OutOfRange(field) => write!(f, "stored {field} is out of range"),
            Self::InvalidJob(reason) => reason.fmt(f),
            Self::KeyConflict => f.write_str("idempotency key already used with other parameters"),
            Self::StaleReport => f.write_str("job is not running here at this attempt"),
            Self::InvalidChunk => f.write_str("invalid transcript chunk"),
            Self::InvalidTelemetry => f.write_str("invalid job telemetry"),
            Self::TelemetryTooLarge => f.write_str("too many telemetry events in one report"),
            Self::NotFound => f.write_str("job not found"),
            Self::InvalidProfile(reason) => reason.fmt(f),
            Self::InvalidBatch(reason) => reason.fmt(f),
            Self::UnknownProfile => f.write_str("profile not found"),
            Self::ToolsNotGranted => f.write_str(profiles::ERR_PROFILE_TOOLS_NOT_GRANTED),
            Self::ModelDenied(denied) => denied.fmt(f),
            Self::LeaseDenied => f.write_str(fleet_proto::ERR_LEASE_MISMATCH),
            Self::CatalogTooLarge => f.write_str(profiles::ERR_BLOB_CATALOG_TOO_LARGE),
            Self::Work(fault) => fault.fmt(f),
            Self::UnknownEnvironment => f.write_str(fleet_proto::ERR_ENV_NOT_FOUND),
            Self::EnvironmentWithoutVersion => f.write_str(fleet_proto::ERR_ENV_VERSION_NOT_FOUND),
            Self::EnvironmentScriptsNotGranted => {
                f.write_str(fleet_proto::ERR_ENV_SCRIPTS_NOT_GRANTED)
            }
            Self::UnknownLogin => f.write_str(fleet_proto::ERR_LOGIN_NOT_FOUND),
            Self::LoginNotReady => f.write_str(fleet_proto::ERR_LOGIN_NOT_READY),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(err) => Some(err),
            Self::Migrate(err) => Some(err),
            Self::InvalidJob(err) => Some(err),
            Self::InvalidProfile(err) => Some(err),
            Self::InvalidBatch(err) => Some(err),
            Self::ModelDenied(err) => Some(err),
            Self::Work(err) => Some(err),
            Self::OutOfRange(_)
            | Self::KeyConflict
            | Self::StaleReport
            | Self::InvalidChunk
            | Self::InvalidTelemetry
            | Self::TelemetryTooLarge
            | Self::NotFound
            | Self::UnknownProfile
            | Self::ToolsNotGranted
            | Self::LeaseDenied
            | Self::CatalogTooLarge
            | Self::UnknownEnvironment
            | Self::EnvironmentWithoutVersion
            | Self::EnvironmentScriptsNotGranted
            | Self::UnknownLogin
            | Self::LoginNotReady => None,
        }
    }
}

impl From<PinRefusal> for StoreError {
    fn from(refusal: PinRefusal) -> Self {
        match refusal {
            PinRefusal::UnknownName => Self::UnknownEnvironment,
            PinRefusal::NoVersion => Self::EnvironmentWithoutVersion,
            PinRefusal::ScriptsNotGranted => Self::EnvironmentScriptsNotGranted,
        }
    }
}

impl From<sqlx::Error> for StoreError {
    fn from(err: sqlx::Error) -> Self {
        Self::Database(err)
    }
}

impl From<ProfileFault> for StoreError {
    fn from(err: ProfileFault) -> Self {
        Self::InvalidProfile(err)
    }
}

impl From<JobInvalid> for StoreError {
    fn from(err: JobInvalid) -> Self {
        Self::InvalidJob(err)
    }
}

type ChunkRow<'a> = (i64, i64, &'a str);

#[derive(Default)]
struct ChunkPlan<'a> {
    seqs: Vec<i64>,
    ts_ms: Vec<i64>,
    text: Vec<&'a str>,
    marks: Vec<bool>,
    bytes: usize,
    row_count: i64,
    truncated: bool,
}

fn check_chunks(chunks: &[TranscriptChunk]) -> Result<Vec<ChunkRow<'_>>, StoreError> {
    if chunks.len() > MAX_CHUNKS_PER_REPORT {
        return Err(StoreError::InvalidChunk);
    }
    let mut rows = Vec::with_capacity(chunks.len());
    let mut previous = 0_i64;
    for chunk in chunks {
        let seq = i64::try_from(chunk.seq).map_err(|_| StoreError::InvalidChunk)?;
        if seq <= previous || chunk.text.contains('\0') {
            return Err(StoreError::InvalidChunk);
        }
        previous = seq;
        let ts_ms =
            i64::try_from(chunk.ts_ms.min(MAX_TS_MS)).map_err(|_| StoreError::InvalidChunk)?;
        rows.push((seq, ts_ms, chunk.text.as_str()));
    }
    Ok(rows)
}

fn plan_chunks<'a>(
    rows: &[ChunkRow<'a>],
    known: &HashSet<i64>,
    bytes: usize,
    row_count: i64,
    truncated: bool,
) -> ChunkPlan<'a> {
    let mut plan = ChunkPlan {
        bytes,
        row_count,
        truncated,
        ..ChunkPlan::default()
    };
    for &(seq, ts_ms, text) in rows {
        if known.contains(&seq) || plan.truncated {
            continue;
        }
        let cost = text.len().max(MIN_CHUNK_COST_BYTES);
        let over = plan.bytes.saturating_add(cost) > MAX_TRANSCRIPT_BYTES
            || plan.row_count >= MAX_TRANSCRIPT_ROWS;
        if !over {
            plan.bytes += cost;
        }
        plan.row_count += 1;
        plan.truncated = over;
        plan.seqs.push(seq);
        plan.ts_ms.push(ts_ms);
        plan.text.push(if over { "" } else { text });
        plan.marks.push(over);
    }
    plan
}

pub(crate) fn job_state(text: &str) -> Result<JobState, StoreError> {
    Ok(match text {
        "QUEUED" => JobState::Queued,
        "RUNNING" => JobState::Running,
        "SUCCEEDED" => JobState::Succeeded,
        "FAILED" => JobState::Failed,
        "CANCELLED" => JobState::Cancelled,
        "LOST" => JobState::Lost,
        _ => return Err(StoreError::OutOfRange("job state")),
    })
}

pub(crate) fn job_state_text(state: JobState) -> &'static str {
    match state {
        JobState::Unspecified => "",
        JobState::Queued => "QUEUED",
        JobState::Running => "RUNNING",
        JobState::Succeeded => "SUCCEEDED",
        JobState::Failed => "FAILED",
        JobState::Cancelled => "CANCELLED",
        JobState::Lost => "LOST",
    }
}

pub(crate) fn ms(value: Option<i64>, field: &'static str) -> Result<Option<u64>, StoreError> {
    value.map(|v| count(v, field)).transpose()
}

fn layer_pin(
    row: &PgRow,
    version: &'static str,
    hash: &'static str,
) -> Result<Option<fleet_proto::v1::LayerPin>, StoreError> {
    let version: Option<i32> = row.try_get(version)?;
    let hash: Option<String> = row.try_get(hash)?;
    match (version, hash) {
        (None, None) => Ok(None),
        (Some(version), Some(hash)) => Ok(Some(fleet_proto::v1::LayerPin {
            version: u32::try_from(version).map_err(|_| StoreError::OutOfRange("layer version"))?,
            hash,
        })),
        _ => Err(StoreError::OutOfRange("job layer pin")),
    }
}

fn job_layer_pins(row: &PgRow) -> Result<fleet_proto::v1::JobLayerPins, StoreError> {
    Ok(fleet_proto::v1::JobLayerPins {
        platform: layer_pin(row, "platform_layer_version", "platform_layer_hash")?,
        platform_off: row.try_get("platform_off")?,
        box_layer: layer_pin(row, "box_layer_version", "box_layer_hash")?,
    })
}

fn checked_layer_pins(job: &mut Job) -> Result<(), StoreError> {
    let wire = job.layer_pins.take().unwrap_or_default();
    let pins = layer_pins_from_wire(&wire).map_err(|_| StoreError::OutOfRange("job layer pin"))?;
    job.layer_pins = Some(layer_pins_to_wire(&pins));
    Ok(())
}

fn profile_ref(row: &PgRow) -> Result<Option<ProfileRef>, StoreError> {
    let Some(name) = row.try_get::<Option<String>, _>("profile_name")? else {
        return Ok(None);
    };
    let version: Option<i32> = row.try_get("profile_version")?;
    let hash: Option<String> = row.try_get("profile_hash")?;
    let (Some(version), Some(hash)) = (version, hash) else {
        return Err(StoreError::OutOfRange("job profile"));
    };
    Ok(Some(ProfileRef {
        name,
        version: u32::try_from(version).map_err(|_| StoreError::OutOfRange("profile version"))?,
        hash,
    }))
}

fn job_from_row(row: &PgRow) -> Result<Job, StoreError> {
    let state: String = row.try_get("state")?;
    let attempt: i32 = row.try_get("attempt")?;
    Ok(Job {
        job_id: row.try_get("job_id")?,
        idempotency_key: row
            .try_get::<Option<String>, _>("idempotency_key")?
            .unwrap_or_default(),
        prompt: row.try_get("prompt")?,
        repo: row.try_get("repo")?,
        base_ref: row.try_get("base_ref")?,
        open_pr: row.try_get("open_pr")?,
        state: job_state(&state)?.into(),
        r#box: row.try_get("box")?,
        attempt: u32::try_from(attempt).map_err(|_| StoreError::OutOfRange("attempt"))?,
        lease_expires_at_ms: ms(row.try_get("lease_ms")?, "lease_expires_at")?,
        progress: row.try_get("progress")?,
        exit_code: row.try_get("exit_code")?,
        branch: row.try_get("branch")?,
        pr_url: row.try_get("pr_url")?,
        error: row.try_get("error")?,
        cancel_requested: row.try_get("cancel_requested")?,
        created_at_ms: count(row.try_get("created_ms")?, "created_at")?,
        claimed_at_ms: ms(row.try_get("claimed_ms")?, "claimed_at")?,
        finished_at_ms: ms(row.try_get("finished_ms")?, "finished_at")?,
        phase: row.try_get("phase")?,
        summary: None,
        profile: profile_ref(row)?,
        layer_pins: Some(job_layer_pins(row)?),
        batch_id: row.try_get("batch_id")?,
        kind: job_kind(&row.try_get::<String, _>("kind")?)?.into(),
        target_job_id: row.try_get("target_job_id")?,
        ci_state: row
            .try_get::<Option<String>, _>("ci_state")?
            .as_deref()
            .map(ci_state)
            .transpose()?
            .map(Into::into),
        ci_checked_at_ms: ms(row.try_get("ci_checked_ms")?, "ci_checked_at")?,
        ci_url: row.try_get("ci_url")?,
        parent_job_id: row.try_get("parent_job_id")?,
        user_id: u64::try_from(row.try_get::<i64, _>("user_id")?)
            .map_err(|_| StoreError::OutOfRange("user id"))?,
        agent: row.try_get("agent")?,
        profile_tools_granted: row.try_get("profile_tools_granted")?,
        has_environment: row.try_get("has_environment")?,
        claude_login: row
            .try_get::<Option<String>, _>("claude_login")?
            .unwrap_or_default(),
        resume: None,
        queue_reason: row
            .try_get::<Option<String>, _>("queue_reason")?
            .unwrap_or_default(),
        ci_retry_attempt: u32::try_from(row.try_get::<i32, _>("ci_retry_attempt")?)
            .map_err(|_| StoreError::OutOfRange("ci retry attempt"))?,
        ci_retry: row
            .try_get::<Option<String>, _>("ci_retry")?
            .as_deref()
            .map(ci_retry_state)
            .transpose()?
            .map(Into::into),
    })
}

fn ci_retry_state(text: &str) -> Result<CiRetry, StoreError> {
    match text {
        "submitted" => Ok(CiRetry::Submitted),
        "exhausted" => Ok(CiRetry::Exhausted),
        "disabled" => Ok(CiRetry::Disabled),
        "no_log" => Ok(CiRetry::NoLog),
        "ineligible" => Ok(CiRetry::Ineligible),
        "env_unavailable" => Ok(CiRetry::EnvUnavailable),
        _ => Err(StoreError::OutOfRange("ci retry")),
    }
}

const fn ci_retry_name(outcome: CiRetry) -> &'static str {
    match outcome {
        CiRetry::Submitted => "submitted",
        CiRetry::Exhausted => "exhausted",
        CiRetry::Disabled => "disabled",
        CiRetry::NoLog => "no_log",
        CiRetry::EnvUnavailable => "env_unavailable",
        CiRetry::Ineligible | CiRetry::Unspecified => "ineligible",
    }
}

fn ci_state(text: &str) -> Result<CiState, StoreError> {
    match text {
        "pending" => Ok(CiState::Pending),
        "success" => Ok(CiState::Success),
        "failure" => Ok(CiState::Failure),
        "timeout" => Ok(CiState::Timeout),
        _ => Err(StoreError::OutOfRange("ci state")),
    }
}

const fn ci_name(state: CiState) -> &'static str {
    match state {
        CiState::Pending => "pending",
        CiState::Success => "success",
        CiState::Failure => "failure",
        CiState::Timeout | CiState::Unspecified => "timeout",
    }
}

fn job_kind(text: &str) -> Result<JobKind, StoreError> {
    match text {
        "agent" => Ok(JobKind::Agent),
        "judge" => Ok(JobKind::Judge),
        _ => Err(StoreError::OutOfRange("job kind")),
    }
}

impl From<sqlx::migrate::MigrateError> for StoreError {
    fn from(err: sqlx::migrate::MigrateError) -> Self {
        Self::Migrate(err)
    }
}

/// Result of one [`Store::ingest`] call.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IngestOutcome {
    /// Events inserted for the first time.
    pub stored: u32,
    /// Events whose `(box, id)` was already stored.
    pub duplicate: u32,
    /// Events the store refused, as `(seq, reason)`.
    pub rejected: Vec<(u64, String)>,
    /// Lowest `seq` rejected for an unsupported `schema_version`. The caller must not ack
    /// this `seq` or any later one, so the sender keeps and retries them.
    pub retry_from_seq: Option<u64>,
}

struct Prepared {
    seq: i64,
    captured_at_ms: i64,
    occurred_at_ms: Option<i64>,
    schema_version: i32,
    payload: String,
    envelope: Envelope,
}

fn value_has_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\0'),
        Value::Array(items) => items.iter().any(value_has_nul),
        Value::Object(map) => map
            .iter()
            .any(|(key, item)| key.contains('\0') || value_has_nul(item)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn has_nul(env: &Envelope) -> bool {
    let fields = [
        env.box_name.as_str(),
        env.hostname.as_str(),
        env.machine_id.as_str(),
        env.boot_id.as_str(),
        env.kind.as_str(),
    ];
    let optional = [&env.session_id, &env.prompt_id, &env.workdir];
    fields.iter().any(|f| f.contains('\0'))
        || optional
            .iter()
            .any(|f| f.as_deref().is_some_and(|v| v.contains('\0')))
        || value_has_nul(&env.payload)
}

fn prepare(seq: u64, env: &Envelope) -> Result<Prepared, String> {
    if env.schema_version != SCHEMA_VERSION {
        return Err(format!("unsupported schema_version {}", env.schema_version));
    }
    if has_nul(env) {
        return Err("event contains a NUL character".to_owned());
    }
    let out_of_range = |field: &str| format!("{field} out of range");
    let timestamp = |value: u64, field: &str| {
        if value > MAX_TS_MS {
            return Err(out_of_range(field));
        }
        i64::try_from(value).map_err(|_| out_of_range(field))
    };
    Ok(Prepared {
        seq: i64::try_from(seq).map_err(|_| out_of_range("seq"))?,
        captured_at_ms: timestamp(env.ts, "ts_ms")?,
        occurred_at_ms: env
            .occurred_at
            .map(|value| timestamp(value, "occurred_at_ms"))
            .transpose()?,
        schema_version: i32::try_from(env.schema_version)
            .map_err(|_| out_of_range("schema_version"))?,
        payload: env.payload.to_string(),
        envelope: env.clone(),
    })
}

pub(crate) fn count(value: i64, field: &'static str) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::OutOfRange(field))
}

fn parse_count(value: Option<String>, bad: &mut u32) -> u64 {
    let Some(text) = value else {
        return 0;
    };
    text.parse().unwrap_or_else(|_| {
        *bad = bad.saturating_add(1);
        0
    })
}

const REGISTERED_REPO: &str =
    "SELECT id FROM user_repos WHERE user_id = $1 AND host = $2 AND path = $3";

/// The id of the user's registered repository row for a job repository URL, or `None` when the
/// URL does not parse or the user registered no such repository.
pub(crate) async fn registered_repo(
    conn: &mut sqlx::PgConnection,
    user_id: i64,
    repo: &str,
) -> Result<Option<i64>, sqlx::Error> {
    let Ok((host, path)) = fleet_core::repo::RepoRef::locate(repo) else {
        return Ok(None);
    };
    sqlx::query_scalar(REGISTERED_REPO)
        .bind(user_id)
        .bind(host)
        .bind(path)
        .fetch_optional(conn)
        .await
}

/// Whether the pin a job holds equals what its default bindings resolve to now.
///
/// A refused resolution equals no pin, so a replay of a key whose binding now needs a revoked
/// capability is a conflict, like a named request.
pub(crate) async fn default_pin_matches(
    conn: &mut sqlx::PgConnection,
    user_id: i64,
    repo: &str,
    profile_id: Option<i64>,
    held: Option<EnvPin>,
) -> Result<bool, sqlx::Error> {
    let keys = environments::DefaultKeys {
        repo_id: registered_repo(conn, user_id, repo).await?,
        profile_id,
    };
    Ok(
        match environments::resolve_pin_with_defaults(conn, user_id, &EnvRequest::Default, keys)
            .await?
        {
            environments::PinResult::None => held.is_none(),
            environments::PinResult::Pinned(pin) => held == Some(pin),
            environments::PinResult::Refused(_) => false,
        },
    )
}

/// The end of a report that matched its running row, as a [`ReportHook`] sees it.
#[derive(Debug, Clone, Copy)]
pub struct ReportedJob<'a> {
    /// The reported Job.
    pub job_id: &'a str,
    /// The attempt the report matched.
    pub attempt: i32,
    /// Whether the report set the terminal state `FAILED`.
    pub failed: bool,
}

/// The future a [`ReportHook`] returns.
pub type ReportHookFuture<'a> = Pin<Box<dyn Future<Output = Result<(), StoreError>> + Send + 'a>>;

/// Work that runs inside the transaction of [`Store::report_job_with`].
///
/// The hook runs after the Job row and every other report write, and only when the report
/// matched its running row, so it never runs for a stale report. An error from the hook rolls
/// the whole report back.
pub trait ReportHook: Send + Sync {
    /// Runs the hook in `tx` for the matched report `job`.
    fn run<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        job: ReportedJob<'a>,
    ) -> ReportHookFuture<'a>;
}

async fn run_hook<H: ReportHook + ?Sized>(
    hook: &H,
    tx: &mut Transaction<'static, Postgres>,
    job_id: &str,
    attempt: i32,
    failed: bool,
) -> Result<(), StoreError> {
    let job = ReportedJob {
        job_id,
        attempt,
        failed,
    };
    hook.run(tx, job).await
}

#[derive(Clone)]
struct ClaimClock(Arc<dyn Clock>);

impl fmt::Debug for ClaimClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClaimClock(..)")
    }
}

/// Postgres-backed storage for events, box state and the session projection.
#[derive(Debug, Clone)]
pub struct Store {
    pool: PgPool,
    clock: ClaimClock,
    lease: Duration,
    max_ci_retries: u32,
    model_allowlist: Option<ModelAllowlist>,
    #[cfg(test)]
    snapshot_gate: Option<Arc<SnapshotGate>>,
}

#[cfg(test)]
#[derive(Debug, Default)]
struct SnapshotGate {
    reached: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

impl Store {
    /// Wraps a connection pool.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            clock: ClaimClock(Arc::new(SystemClock)),
            lease: DEFAULT_LEASE,
            max_ci_retries: DEFAULT_CI_RETRIES,
            model_allowlist: None,
            #[cfg(test)]
            snapshot_gate: None,
        }
    }

    /// Reads the claim's `now` for the `not_before` check from `clock` instead of
    /// [`SystemClock`].
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = ClaimClock(clock);
        self
    }

    /// The connection pool, for modules that own their own tables.
    pub(crate) fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The lease a claim grants and a report renews.
    pub fn lease(&self) -> Duration {
        self.lease
    }

    /// Sets the lease a claim grants, [`DEFAULT_LEASE`] otherwise.
    #[must_use]
    pub fn with_lease(mut self, lease: Duration) -> Self {
        self.lease = lease;
        self
    }

    /// Sets how many fix Jobs a failed pull request may start, [`DEFAULT_CI_RETRIES`]
    /// otherwise. A value above [`MAX_CI_RETRIES`] is lowered to it, so no caller can exceed
    /// the documented maximum. 0 turns the retry off.
    #[must_use]
    pub fn with_max_ci_retries(mut self, max: u32) -> Self {
        self.max_ci_retries = max.min(MAX_CI_RETRIES);
        self
    }

    /// Sets the model allowlist, none otherwise.
    ///
    /// With a list, a profile save, a job or batch submit and a profile blob read refuse a profile
    /// model outside it with [`StoreError::ModelDenied`]. With `None` the store applies no model
    /// restriction. The list is process configuration and never changes after this call.
    #[must_use]
    pub fn with_model_allowlist(mut self, allowlist: Option<ModelAllowlist>) -> Self {
        self.model_allowlist = allowlist;
        self
    }

    /// The model allowlist the store enforces, `None` when it applies no model restriction.
    pub fn model_allowlist(&self) -> Option<&ModelAllowlist> {
        self.model_allowlist.as_ref()
    }

    /// Applies the embedded migrations.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Migrate`] when a migration fails or the history diverges.
    pub async fn migrate(&self) -> Result<(), StoreError> {
        sqlx::migrate!().run(&self.pool).await?;
        Ok(())
    }

    /// Stores a batch in one transaction.
    ///
    /// Each `(seq, envelope)` inserts with `ON CONFLICT (box, id) DO NOTHING`. The session
    /// projection then runs over the rows that were new, in `seq` order, and the box row's
    /// `last_event_at` moves to now when at least one event was new. The box identity
    /// comes from the newest new event and an older one never replaces a newer one. A
    /// repeated event changes nothing. Events that cannot be stored (a NUL character, a
    /// timestamp beyond the year 9999, a number beyond the column range, a
    /// `schema_version` other than [`SCHEMA_VERSION`]) come back in
    /// [`IngestOutcome::rejected`]. The lowest `seq` rejected for its schema version is
    /// also reported in [`IngestOutcome::retry_from_seq`].
    ///
    /// Only the current schema version is accepted, since no earlier one has shipped.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when the transaction fails. Nothing is stored then.
    pub async fn ingest(&self, events: &[(u64, Envelope)]) -> Result<IngestOutcome, StoreError> {
        let mut outcome = IngestOutcome::default();
        let mut rows = Vec::with_capacity(events.len());
        for (seq, env) in events {
            match prepare(*seq, env) {
                Ok(row) => rows.push(row),
                Err(reason) => {
                    if env.schema_version != SCHEMA_VERSION {
                        outcome.retry_from_seq =
                            Some(outcome.retry_from_seq.map_or(*seq, |low| low.min(*seq)));
                    }
                    outcome.rejected.push((*seq, reason));
                }
            }
        }
        rows.sort_by_key(|row| row.seq);
        if rows.is_empty() {
            return Ok(outcome);
        }
        let batch_len = u32::try_from(rows.len()).map_err(|_| StoreError::OutOfRange("batch"))?;

        let mut tx = self.pool.begin().await?;
        let mut fresh = insert_events(&mut tx, &rows).await?;
        let mut newest: Option<&Prepared> = None;
        for row in &rows {
            let key = (row.envelope.box_name.clone(), row.envelope.id.to_string());
            if !fresh.remove(&key) {
                continue;
            }
            outcome.stored += 1;
            if newest.is_none_or(|n| (row.captured_at_ms, row.seq) >= (n.captured_at_ms, n.seq)) {
                newest = Some(row);
            }
            if let Some(projection) = project(&row.envelope) {
                apply_projection(&mut tx, &row.envelope, row.captured_at_ms, &projection).await?;
            }
        }
        if let Some(row) = newest {
            let identity = &row.envelope;
            sqlx::query(TOUCH_BOX)
                .bind(&identity.box_name)
                .bind(&identity.hostname)
                .bind(&identity.machine_id)
                .bind(&identity.boot_id)
                .bind(row.captured_at_ms)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        outcome.duplicate = batch_len.saturating_sub(outcome.stored);
        Ok(outcome)
    }

    /// Records a heartbeat: upserts the box row, stamps `last_heartbeat_at` with the
    /// server clock and stores the queue figures from the request in `state`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when the upsert fails.
    pub async fn heartbeat(
        &self,
        box_name: &BoxName,
        request: &HeartbeatRequest,
    ) -> Result<(), StoreError> {
        let state = json!({
            "uptime_s": request.uptime_s,
            "queue_pending": request.queue_pending,
            "queue_oldest_age_s": request.queue_oldest_age_s,
            "last_ack_age_s": request.last_ack_age_s,
        });
        sqlx::query(UPSERT_HEARTBEAT)
            .bind(box_name.as_str())
            .bind(&request.hostname)
            .bind(&request.machine_id)
            .bind(&request.boot_id)
            .bind(&request.fleetd_version)
            .bind(state.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Queues a job, or returns the one already stored under the same idempotency key.
    ///
    /// A request that names a profile needs a user: the profile is read as that user and its
    /// version is pinned on the job in the insert transaction under a `FOR SHARE` lock on the
    /// profile row. No catalog snapshot is stored. The same transaction re-reads the owner's
    /// `profile:tools` grant under `FOR SHARE` on the owner row and on the grant row when one
    /// exists, and stamps the result on the job. A repeat under the same key skips the pin and
    /// returns the stored job.
    ///
    /// The request is validated once, by [`validate_submit`]. The job id is a fresh
    /// ULID-shaped [`EventId`]. The insert uses `ON CONFLICT (idempotency_key) DO NOTHING`,
    /// so concurrent submits with one key create one row. The stored row is then compared
    /// with the request on prompt, repo, base ref and `open_pr`: identical parameters
    /// return the stored job unchanged, any difference is refused.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidJob`] when the request fails validation or its profile
    /// set cannot be frozen, [`ProfileFault::Unowned`] for a profile with no user,
    /// [`StoreError::UnknownProfile`] when the user cannot read the profile,
    /// [`StoreError::ToolsNotGranted`] when the profile has `tools` and the submitting user no
    /// longer holds `profile:tools`,
    /// [`StoreError::ModelDenied`] when the pinned model is outside the allowlist,
    /// [`StoreError::KeyConflict`] when the key exists with different parameters, and
    /// [`StoreError::Database`] when a query fails.
    pub async fn submit_job(&self, request: &SubmitJobRequest) -> Result<Job, StoreError> {
        self.submit_job_for(None, request).await
    }

    /// The login of the job `owner` already stored under `key`.
    ///
    /// `None` when no such job exists for `owner`. A job with no login gives an empty string,
    /// the form `SubmitJobRequest.claude_login` takes for "no login".
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when the query fails.
    pub async fn stored_login_for_key(
        &self,
        owner: i64,
        key: &str,
    ) -> Result<Option<String>, StoreError> {
        let row: Option<(Option<String>,)> = sqlx::query_as(
            "SELECT claude_login FROM jobs WHERE idempotency_key = $1 AND user_id = $2",
        )
        .bind(key)
        .bind(owner)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(login,)| login.unwrap_or_default()))
    }

    /// Queues a job owned by `owner`, or returns the one already stored under the same key.
    ///
    /// Works like [`Store::submit_job`] and binds `owner` as `jobs.user_id`. `None` is the
    /// legacy path and stamps the `bootstrap` user. The agent is bound explicitly too. A key
    /// already stored for another owner or another agent is a [`StoreError::KeyConflict`].
    ///
    /// # Errors
    ///
    /// The errors of [`Store::submit_job`].
    pub async fn submit_job_for(
        &self,
        owner: Option<i64>,
        request: &SubmitJobRequest,
    ) -> Result<Job, StoreError> {
        let job = validate_submit(request)?;
        self.insert_job(owner, job).await
    }

    /// Submits a judge job over the stored transcript of a finished agent job, idempotent by
    /// key like [`Store::submit_job`].
    ///
    /// The job has an empty repo and base ref, no branch and no pull request. The target must
    /// be an agent job in a terminal state. A target has at most one live judge: a request
    /// under a new key is refused while another judge Job of the target is `QUEUED` or
    /// `RUNNING` or already holds a verdict. A target whose judges all failed may be judged
    /// again.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidJob`] when the request fails validation or the target is
    /// not a finished agent job, [`StoreError::KeyConflict`] when the key exists with
    /// different parameters, and [`StoreError::Database`] when a query fails.
    pub async fn submit_judge(&self, request: &SubmitJudgeRequest) -> Result<Job, StoreError> {
        self.submit_judge_for(None, request).await
    }

    /// Submits a judge job owned by `owner`, like [`Store::submit_judge`].
    ///
    /// `None` is the legacy path and stamps the `bootstrap` user.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::submit_judge`].
    pub async fn submit_judge_for(
        &self,
        owner: Option<i64>,
        request: &SubmitJudgeRequest,
    ) -> Result<Job, StoreError> {
        let job = validate_judge(request)?;
        self.insert_job(owner, job).await
    }

    async fn pin_profile(
        &self,
        tx: &mut sqlx::PgConnection,
        caller: i64,
        name: &str,
    ) -> Result<profiles::Pinned, StoreError> {
        profiles::pin_for_submit(tx, caller, self.model_allowlist.as_ref(), name).await
    }

    async fn insert_pinned(
        &self,
        caller: i64,
        owner: i64,
        id: String,
        job: &NewJob,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        let stored: bool = sqlx::query_scalar(KEY_EXISTS)
            .bind(&job.key)
            .fetch_one(&mut *tx)
            .await?;
        if !stored {
            if let Some(login) = &job.login {
                let state: Option<String> = sqlx::query_scalar(LOGIN_STATE)
                    .bind(owner)
                    .bind(login.as_str())
                    .fetch_optional(&mut *tx)
                    .await?;
                match state.as_deref() {
                    None => return Err(StoreError::UnknownLogin),
                    Some("ready") => {}
                    Some(_) => return Err(StoreError::LoginNotReady),
                }
            }
            let profile = match &job.profile {
                Some(name) => Some((name, self.pin_profile(&mut tx, caller, name).await?)),
                None => None,
            };
            let keys = environments::DefaultKeys {
                repo_id: registered_repo(&mut tx, caller, &job.repo).await?,
                profile_id: profile.as_ref().map(|(_, pinned)| pinned.profile_id),
            };
            let pin =
                environments::resolve_pin_with_defaults(&mut tx, caller, &job.environment, keys)
                    .await?
                    .into_pin()?;
            let (environment_id, version) = pin.map_or((None, None), |pin| {
                (Some(pin.environment_id), Some(pin.version))
            });
            let platform_off = job.platform_off
                || profile
                    .as_ref()
                    .is_some_and(|(_, pinned)| pinned.platform_off);
            if let Some((name, pinned)) = profile {
                sqlx::query(INSERT_JOB_WITH_PROFILE)
                    .bind(&id)
                    .bind(&job.key)
                    .bind(&job.prompt)
                    .bind(&job.repo)
                    .bind(&job.base_ref)
                    .bind(job.open_pr)
                    .bind(owner)
                    .bind(job.agent)
                    .bind(name)
                    .bind(pinned.profile_id)
                    .bind(pinned.version)
                    .bind(pinned.hash)
                    .bind(pinned.tools_granted)
                    .bind(environment_id)
                    .bind(version)
                    .bind(platform_off)
                    .bind(job.login.as_ref().map(LoginName::as_str))
                    .execute(&mut *tx)
                    .await?;
            } else {
                sqlx::query(INSERT_JOB)
                    .bind(&id)
                    .bind(&job.key)
                    .bind(&job.prompt)
                    .bind(&job.repo)
                    .bind(&job.base_ref)
                    .bind(job.open_pr)
                    .bind(owner)
                    .bind(job.agent)
                    .bind(environment_id)
                    .bind(version)
                    .bind(platform_off)
                    .bind(job.login.as_ref().map(LoginName::as_str))
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn check_stored_pin(&self, owner: i64, job: &NewJob) -> Result<(), StoreError> {
        let (environment_id, version, profile_id, profile_hash, platform_off): StoredPin =
            sqlx::query_as(STORED_PIN)
                .bind(&job.key)
                .fetch_one(&self.pool)
                .await?;
        let held = environment_id
            .zip(version)
            .map(|(environment_id, version)| EnvPin {
                environment_id,
                version,
            });
        let mut conn = self.pool.acquire().await?;
        if platform_off != job.platform_off {
            let from_profile = match &profile_hash {
                Some(hash) if !job.platform_off => profile_platform_off(&mut conn, hash).await?,
                _ => false,
            };
            if !from_profile {
                return Err(StoreError::KeyConflict);
            }
        }
        let matches = if matches!(job.environment, EnvRequest::Default) {
            default_pin_matches(&mut conn, owner, &job.repo, profile_id, held).await?
        } else {
            environments::pin_matches(&mut conn, owner, &job.environment, held).await?
        };
        if matches {
            Ok(())
        } else {
            Err(StoreError::KeyConflict)
        }
    }

    async fn insert_job(&self, owner: Option<i64>, job: NewJob) -> Result<Job, StoreError> {
        let scoped = owner;
        let owner = match owner {
            Some(owner) => owner,
            None => {
                sqlx::query_scalar(SELECT_BOOTSTRAP_USER)
                    .fetch_one(&self.pool)
                    .await?
            }
        };
        let id = EventId::generate().to_string();
        if let Some(target) = &job.target_job_id {
            let mut tx = self.pool.begin().await?;
            sqlx::query(LOCK_JUDGE_TARGET)
                .bind(target)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some(scoped) = scoped {
                sqlx::query(SELECT_OWNED_JOB)
                    .bind(target)
                    .bind(scoped)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or(StoreError::NotFound)?;
            }
            sqlx::query(INSERT_JUDGE)
                .bind(id)
                .bind(&job.key)
                .bind(&job.prompt)
                .bind(target)
                .bind(owner)
                .bind(job.agent)
                .fetch_optional(&mut *tx)
                .await?;
            tx.commit().await?;
        } else if let Some(caller) = scoped {
            self.insert_pinned(caller, owner, id, &job).await?;
        } else {
            if job.profile.is_some() {
                return Err(ProfileFault::Unowned.into());
            }
            if matches!(job.environment, EnvRequest::Named(_)) {
                return Err(StoreError::UnknownEnvironment);
            }
            if job.login.is_some() {
                return Err(StoreError::UnknownLogin);
            }
            sqlx::query(INSERT_JOB)
                .bind(id)
                .bind(&job.key)
                .bind(&job.prompt)
                .bind(&job.repo)
                .bind(&job.base_ref)
                .bind(job.open_pr)
                .bind(owner)
                .bind(job.agent)
                .bind(None::<i64>)
                .bind(None::<i32>)
                .bind(job.platform_off)
                .bind(None::<&str>)
                .execute(&self.pool)
                .await?;
        }
        let row = sqlx::query(SELECT_JOB_BY_KEY)
            .bind(&job.key)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(JobInvalid::Target)?;
        let stored = job_from_row(&row)?;
        let inherits_owner = scoped.is_none() && job.target_job_id.is_some();
        if (!inherits_owner && i64::try_from(stored.user_id) != Ok(owner))
            || stored.agent != job.agent
            || stored.prompt != job.prompt
            || stored.repo != job.repo
            || stored.base_ref != job.base_ref
            || stored.open_pr != job.open_pr
            || stored.target_job_id != job.target_job_id
            || stored.profile.as_ref().map(|p| p.name.as_str()) != job.profile.as_deref()
            || (job.target_job_id.is_none()
                && stored.claude_login != job.login.as_ref().map_or("", LoginName::as_str))
        {
            return Err(StoreError::KeyConflict);
        }
        if job.target_job_id.is_none() {
            self.check_stored_pin(owner, &job).await?;
        }
        Ok(stored)
    }

    /// Claims the oldest queued job for `box_name`.
    ///
    /// One statement picks the head of the queue by `created_at` with
    /// `FOR UPDATE SKIP LOCKED`, so concurrent claimers never take the same job. The job
    /// becomes `RUNNING` with the box, the attempt incremented, `claimed_at` set and the
    /// lease expiry one store lease after the claim. Cancelled and other non-queued jobs
    /// are skipped, and so is a queued job whose `not_before` is after the store clock's now
    /// (ADR-0116 backoff). A Login Job whose login runs its cap of `RUNNING` Jobs, or is in
    /// backoff after a limit hit, is skipped and the next eligible job is taken (ADR-0116). An
    /// empty queue returns `None`. The claim clears any Box layer pin of
    /// an earlier attempt, and a static claim pins no Box layer.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when the statement fails.
    pub async fn claim_job(&self, box_name: &BoxName) -> Result<Option<Job>, StoreError> {
        self.claim_job_for(box_name, None).await
    }

    /// Claims the oldest queued job like [`Store::claim_job`], only among jobs `owner` owns.
    ///
    /// `Some(user)` is a per-Box token (ADR-0069). `None` is a static box token, the shared
    /// pool, and claims any job without a login.
    ///
    /// With `Some(user)` the transaction first locks the user's live login rows `FOR UPDATE` in
    /// id order, so two claimers cannot both pass the cap count of one login (ADR-0116).
    ///
    /// With `Some(user)` the claim transaction also pins the newest Box layer of `user` for
    /// `box_name` on a Job outside a Batch or in a Batch submitted with `with_box_layer`
    /// (ADR-0080). It reads the user's unrevoked, unexpired token row for that name and the
    /// newest layer row `FOR SHARE`; with no such token or no layer the Job pins no Box layer.
    /// A claim of a Job in a Batch submitted with `with_box_layer`, by either token kind, then
    /// locks the batch row `FOR UPDATE`. The first such claim to take that lock stores its Box
    /// hash, or none, as the Batch reference. A Job that pinned a Box layer gets
    /// `box_layer_mismatch` when its hash differs from the stored reference, so the flags follow
    /// the lock order alone and never the `claimed_at` order. The returned Job carries the
    /// stored layer pins in `layer_pins`, checked through [`fleet_proto::LayerPins`]: a stored
    /// pin that fails the check rolls the claim back with [`StoreError::OutOfRange`].
    ///
    /// # Errors
    ///
    /// The errors of [`Store::claim_job`].
    pub async fn claim_job_for(
        &self,
        box_name: &BoxName,
        owner: Option<i64>,
    ) -> Result<Option<Job>, StoreError> {
        self.claim_job_gated(box_name, owner, None).await
    }

    /// Every claim, scoped or not, takes the Managed Box rows of that name `FOR SHARE` and returns
    /// no Job while the box is mid image roll (ADR-0130). A static token is not bound to a box
    /// and can name one, so the gate does not depend on `owner`.
    ///
    /// Claims like [`Store::claim_job_for`], and with `margin` set skips a Login Job whose login
    /// is in `interactive_fanout` mode unless `box_name` holds an installed token with at least
    /// `margin` left (ADR-0121). `None` applies no gate.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::claim_job_for`].
    pub async fn claim_job_gated(
        &self,
        box_name: &BoxName,
        owner: Option<i64>,
        margin: Option<Duration>,
    ) -> Result<Option<Job>, StoreError> {
        let mut tx = self.pool.begin().await?;
        if let Some(owner) = owner {
            sqlx::query(LOCK_OWNER_LOGINS)
                .bind(owner)
                .fetch_all(&mut *tx)
                .await?;
        }
        let rolling: Vec<bool> = sqlx::query_scalar(LOCK_BOX_ROW)
            .bind(box_name.as_str())
            .fetch_all(&mut *tx)
            .await?;
        if rolling.contains(&true) {
            tx.commit().await?;
            return Ok(None);
        }
        let row = sqlx::query(CLAIM_JOB)
            .bind(box_name.as_str())
            .bind(self.lease.as_secs_f64())
            .bind(owner)
            .bind(self.clock.0.now_ms())
            .bind(margin.map(|margin| margin.as_secs_f64()))
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let job_id: String = row.try_get("job_id")?;
        if let Some(owner) = owner {
            pin_box_layer(&mut tx, &job_id, owner, box_name).await?;
        }
        mark_batch_box_layer(&mut tx, &job_id).await?;
        let row = sqlx::query(SELECT_JOB_BY_ID)
            .bind(&job_id)
            .bind(None::<i64>)
            .fetch_one(&mut *tx)
            .await?;
        let mut job = job_from_row(&row)?;
        checked_layer_pins(&mut job)?;
        job.resume = crate::checkpoint::resume_info(&mut tx, &job_id)
            .await
            .map_err(|e| match e {
                crate::checkpoint::CheckpointError::Db(db) => StoreError::Database(db),
                crate::checkpoint::CheckpointError::Lease => StoreError::OutOfRange("resume info"),
            })?;
        tx.commit().await?;
        Ok(Some(job))
    }

    /// Whether `user_id` owns the job `job_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when the query fails.
    pub async fn job_owned_by(&self, job_id: &str, user_id: i64) -> Result<bool, StoreError> {
        Ok(sqlx::query(SELECT_OWNED_JOB)
            .bind(job_id)
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .is_some())
    }

    /// Returns the job with `job_id` with no owner check.
    ///
    /// This is [`Store::get_job_for`] with `None`, the box token and legacy view that reads any
    /// job. A handler that acts for a user calls [`Store::get_job_for`] with that user.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidJob`] when `job_id` fails validation,
    /// [`StoreError::NotFound`] when no job has it, and [`StoreError::Database`] when the
    /// query fails.
    pub async fn get_job(&self, job_id: &str) -> Result<Job, StoreError> {
        self.get_job_for(None, job_id).await
    }

    /// Returns the job with `job_id` when `owner` may read it.
    ///
    /// `Some(user)` reads only that user's jobs and answers [`StoreError::NotFound`] for
    /// another user's job exactly as for an unknown id. `None` is the box token and reads any
    /// job.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::get_job`].
    pub async fn get_job_for(&self, owner: Option<i64>, job_id: &str) -> Result<Job, StoreError> {
        validate_job_id(job_id)?;
        let row = sqlx::query(SELECT_JOB_BY_ID)
            .bind(job_id)
            .bind(owner)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::NotFound)?;
        job_from_row(&row)
    }

    /// Reads the Profile, Platform layer and Box layer pins of a Job for `user_id`.
    ///
    /// The query returns the row only when `user_id` owns the Job. An admin who does not own the
    /// Job gets the same answer as any other user.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] for an invalid id, an unknown Job and another user's
    /// Job alike, admin or not, [`StoreError::OutOfRange`] for a stored pin that does not fit the reply, and
    /// [`StoreError::Database`] when the query fails.
    pub async fn get_job_pins_for(
        &self,
        user_id: i64,
        job_id: &str,
    ) -> Result<fleet_proto::v1::GetJobPinsReply, StoreError> {
        validate_job_id(job_id).map_err(|_| StoreError::NotFound)?;
        let row = sqlx::query(SELECT_JOB_PINS)
            .bind(job_id)
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::NotFound)?;
        Ok(fleet_proto::v1::GetJobPinsReply {
            profile: profile_ref(&row)?,
            platform: layer_pin(&row, "platform_layer_version", "platform_layer_hash")?,
            platform_off: row.try_get("platform_off")?,
            box_layer: layer_pin(&row, "box_layer_version", "box_layer_hash")?,
            box_layer_mismatch: row.try_get("box_layer_mismatch")?,
        })
    }

    /// Lists jobs newest first, optionally only those in `state`.
    ///
    /// `state` is the wire value of a [`JobState`]. A `limit` of 0 means
    /// [`DEFAULT_LIST_LIMIT`]; larger values are cut to [`MAX_LIST_LIMIT`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidJob`] when `state` is unspecified or unknown, and
    /// [`StoreError::Database`] when the query fails.
    pub async fn list_jobs(&self, state: Option<i32>, limit: u32) -> Result<Vec<Job>, StoreError> {
        self.list_jobs_for(None, state, limit).await
    }

    /// Lists jobs like [`Store::list_jobs`], only those `owner` owns. `None` lists all.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::list_jobs`].
    pub async fn list_jobs_for(
        &self,
        owner: Option<i64>,
        state: Option<i32>,
        limit: u32,
    ) -> Result<Vec<Job>, StoreError> {
        let state = state
            .map(|raw| match JobState::try_from(raw) {
                Ok(JobState::Unspecified) | Err(_) => Err(JobInvalid::State),
                Ok(known) => Ok(job_state_text(known)),
            })
            .transpose()?;
        let limit = match limit {
            0 => DEFAULT_LIST_LIMIT,
            n => n.min(MAX_LIST_LIMIT),
        };
        let rows = sqlx::query(LIST_JOBS)
            .bind(state)
            .bind(i64::from(limit))
            .bind(owner)
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(job_from_row).collect()
    }

    /// Reads transcript chunks of a job after `after_seq`, in `seq` order.
    ///
    /// A `limit` of 0 means [`DEFAULT_TRANSCRIPT_LIMIT`]; larger values are cut to
    /// [`MAX_TRANSCRIPT_LIMIT`]. `done` is true when the job has ended and no chunk
    /// follows the last one returned.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidJob`] when `job_id` fails validation,
    /// [`StoreError::NotFound`] when no job has it, and [`StoreError::Database`] when a
    /// query fails.
    pub async fn read_transcript(
        &self,
        job_id: &str,
        after_seq: u64,
        limit: u32,
    ) -> Result<ReadTranscriptReply, StoreError> {
        self.read_transcript_for(None, job_id, after_seq, limit)
            .await
    }

    /// Reads transcript chunks like [`Store::read_transcript`] for a job `owner` may read.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::read_transcript`], with [`StoreError::NotFound`] for another
    /// user's job.
    pub async fn read_transcript_for(
        &self,
        owner: Option<i64>,
        job_id: &str,
        after_seq: u64,
        limit: u32,
    ) -> Result<ReadTranscriptReply, StoreError> {
        let job = self.get_job_for(owner, job_id).await?;
        let limit = match limit {
            0 => DEFAULT_TRANSCRIPT_LIMIT,
            n => n.min(MAX_TRANSCRIPT_LIMIT),
        };
        let after = i64::try_from(after_seq).unwrap_or(i64::MAX);
        let rows = sqlx::query(READ_TRANSCRIPT)
            .bind(job_id)
            .bind(after)
            .bind(i64::from(limit) + 1)
            .fetch_all(&self.pool)
            .await?;
        let more = rows.len() > limit as usize;
        let chunks = rows
            .iter()
            .take(limit as usize)
            .map(|row| {
                Ok(TranscriptChunk {
                    seq: count(row.try_get("seq")?, "seq")?,
                    ts_ms: count(row.try_get("ts_ms")?, "ts_ms")?,
                    text: row.try_get("chunk")?,
                    truncated: row.try_get("truncated")?,
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let ended = !matches!(job.state(), JobState::Queued | JobState::Running);
        Ok(ReadTranscriptReply {
            chunks,
            done: ended && !more,
        })
    }

    /// Returns the job with `job_id` and its telemetry summary, when one is stored.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Store::get_job`].
    pub async fn get_job_with_summary(&self, job_id: &str) -> Result<Job, StoreError> {
        self.get_job_with_summary_for(None, job_id).await
    }

    /// Returns the job and its summary like [`Store::get_job_with_summary`] when `owner` may
    /// read it.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::get_job_for`].
    pub async fn get_job_with_summary_for(
        &self,
        owner: Option<i64>,
        job_id: &str,
    ) -> Result<Job, StoreError> {
        let mut job = self.get_job_for(owner, job_id).await?;
        job.summary = telemetry::read_summary(&self.pool, job_id).await?;
        Ok(job)
    }

    /// Reads telemetry events of a job after `after_seq`, in `seq` order.
    ///
    /// `after_seq` is exclusive and `None` starts at the first event, whose `seq` may be 0.
    /// A `limit` of 0 means [`DEFAULT_EVENTS_LIMIT`]; larger values are cut to
    /// [`MAX_EVENTS_LIMIT`]. `next_seq` is the `seq` of the last event returned, else
    /// `after_seq` (0 when unset): a client keeps its own cursor and stops on an empty page.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidJob`] when `job_id` fails validation,
    /// [`StoreError::NotFound`] when no job has it, and [`StoreError::Database`] when a
    /// query fails.
    pub async fn read_job_events(
        &self,
        job_id: &str,
        after_seq: Option<u32>,
        limit: u32,
    ) -> Result<ReadJobEventsReply, StoreError> {
        self.read_job_events_for(None, job_id, after_seq, limit)
            .await
    }

    /// Reads telemetry events like [`Store::read_job_events`] for a job `owner` may read.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::read_job_events`], with [`StoreError::NotFound`] for another
    /// user's job.
    pub async fn read_job_events_for(
        &self,
        owner: Option<i64>,
        job_id: &str,
        after_seq: Option<u32>,
        limit: u32,
    ) -> Result<ReadJobEventsReply, StoreError> {
        self.get_job_for(owner, job_id).await?;
        let limit = match limit {
            0 => DEFAULT_EVENTS_LIMIT,
            n => n.min(MAX_EVENTS_LIMIT),
        };
        let events = telemetry::read_events(&self.pool, job_id, after_seq, limit).await?;
        let next_seq = events
            .last()
            .map_or_else(|| after_seq.unwrap_or(0), |event| event.seq);
        Ok(ReadJobEventsReply { events, next_seq })
    }

    /// Aggregates job outcomes and telemetry over a time window.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidJob`] when the window, a filter or the grouping fails
    /// validation, and [`StoreError::Database`] when the query fails.
    pub async fn stats(&self, request: &GetStatsRequest) -> Result<GetStatsReply, StoreError> {
        self.stats_for(None, request).await
    }

    /// Aggregates like [`Store::stats`] over the jobs `owner` may read.
    ///
    /// `Some(user)` counts only that user's jobs in every group and under every filter, so a
    /// repo or box filter cannot probe another user's jobs. `None` is the box token and legacy
    /// view and counts every job.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::stats`].
    pub async fn stats_for(
        &self,
        owner: Option<i64>,
        request: &GetStatsRequest,
    ) -> Result<GetStatsReply, StoreError> {
        stats::stats(&self.pool, owner, request).await
    }

    /// Stores a profile under `name` for `caller` and returns its version.
    ///
    /// Delegates to [`profiles::create_owned`]: the request is validated once, the caller is
    /// recorded as the private owner, and content already stored under the name returns that
    /// version with `created` false.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidProfile`] when the name or content fails validation, when a
    /// path fails the strict path guard, when the content carries any selection
    /// ([`ProfileFault::Selection`], refused before the store is queried), or when `caller` is
    /// `None` or not a stored user ([`ProfileFault::Unowned`]),
    /// [`StoreError::ToolsNotGranted`] when the content has tools and `caller` does not hold
    /// `profile:tools`, [`StoreError::ModelDenied`] when the store has an allowlist and the
    /// profile model is outside it, and [`StoreError::Database`] when a query fails.
    pub async fn create_profile(
        &self,
        caller: Option<i64>,
        name: &str,
        content_json: &str,
    ) -> Result<fleet_proto::v1::ProfileVersion, StoreError> {
        let content = ProfileContent::Json(content_json);
        self.create_profile_content(caller, name, content).await
    }

    /// Stores a profile from either input form, checked like [`Store::create_profile`].
    ///
    /// TOML content may carry tools, which need the `profile:tools` capability of `caller`.
    ///
    /// # Errors
    ///
    /// Same as [`Store::create_profile`]: [`ProfileFault::Selection`] for any selection, a
    /// path that fails the strict guard, [`StoreError::ToolsNotGranted`] when tools are present
    /// and `caller` does not hold the capability, and [`StoreError::ModelDenied`] when the
    /// store has an allowlist and the profile model is outside it.
    pub async fn create_profile_content(
        &self,
        caller: Option<i64>,
        name: &str,
        content: ProfileContent<'_>,
    ) -> Result<fleet_proto::v1::ProfileVersion, StoreError> {
        profiles::create_owned(
            &self.pool,
            caller,
            self.model_allowlist.as_ref(),
            name,
            content,
        )
        .await
    }

    /// Saves a new version of the caller's own profile, checked like [`Store::create_profile`].
    ///
    /// # Errors
    ///
    /// Same as [`Store::create_profile_content`], plus [`ProfileFault::NotOwner`] when only
    /// someone else's shared profile has the name and [`StoreError::NotFound`] when the caller
    /// owns none and can see none. Nothing is written on a refusal.
    pub async fn edit_profile_content(
        &self,
        caller: Option<i64>,
        name: &str,
        content: ProfileContent<'_>,
    ) -> Result<fleet_proto::v1::ProfileVersion, StoreError> {
        profiles::edit_owned(
            &self.pool,
            caller,
            self.model_allowlist.as_ref(),
            name,
            content,
        )
        .await
    }

    /// Reads a profile version as `viewer`, or the latest one when `version` is `None`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidProfile`] for a bad name, [`StoreError::NotFound`] when
    /// the name or version is missing and [`StoreError::Database`] when a query fails.
    pub async fn get_profile(
        &self,
        viewer: Viewer,
        name: &str,
        version: Option<u32>,
    ) -> Result<fleet_proto::v1::ProfileVersion, StoreError> {
        profiles::get_for(&self.pool, viewer, name, version).await
    }

    /// Lists the profile names `viewer` may read, in order, with their latest version and hash.
    ///
    /// A `limit` of 0 means [`DEFAULT_LIST_LIMIT`] and any limit is capped at
    /// [`MAX_LIST_LIMIT`]. `after_name` resumes after that name.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when the query fails.
    pub async fn list_profiles(
        &self,
        viewer: Viewer,
        limit: u32,
        after_name: Option<&str>,
    ) -> Result<fleet_proto::v1::ListProfilesReply, StoreError> {
        profiles::list_for(&self.pool, viewer, limit, after_name).await
    }

    /// Queues one job per named profile as one batch, or returns the stored batch.
    ///
    /// The request is validated once, by [`batches::validate_batch`]. One transaction inserts
    /// the batch row, takes `FOR SHARE` on each visible profile row and then the advisory lock of
    /// each profile id in sorted order, pins the
    /// latest version and hash of each profile, and inserts one job per profile in list
    /// order. Any failure rolls back the batch and every job. A repeat of the same key with
    /// identical parameters returns the stored batch with `created` false.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidBatch`], [`StoreError::InvalidProfile`] or
    /// [`StoreError::InvalidJob`] when the request fails validation,
    /// [`StoreError::UnknownProfile`] when a profile is absent or hidden from the submitter, has
    /// no version, or the owner row is missing,
    /// [`StoreError::OutOfRange`] when a stored profile blob fails its own validation,
    /// [`StoreError::ToolsNotGranted`] when a profile has tools and the submitter lacks
    /// `profile:tools`, which is always so on this legacy path,
    /// [`StoreError::ModelDenied`] when a pinned model is outside the allowlist,
    /// [`StoreError::KeyConflict`] when the key exists with other parameters and
    /// [`StoreError::Database`] when a query fails.
    pub async fn submit_batch(
        &self,
        request: &SubmitBatchRequest,
    ) -> Result<SubmitBatchReply, StoreError> {
        batches::submit(&self.pool, None, self.model_allowlist.as_ref(), request).await
    }

    /// Submits a batch owned by `owner`, like [`Store::submit_batch`].
    ///
    /// Every job of the batch binds `owner` as `jobs.user_id` and the agent of the request;
    /// an empty agent means claude. `None` is the legacy path and stamps the `bootstrap` user.
    /// A key already stored for another owner or another agent is a [`StoreError::KeyConflict`].
    /// A profile with tools needs `profile:tools` of `owner`, read `FOR SHARE` in the batch
    /// transaction, and every job stamps `profile_tools_granted` with that grant.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::submit_batch`], [`StoreError::ToolsNotGranted`] among them.
    pub async fn submit_batch_for(
        &self,
        owner: Option<i64>,
        request: &SubmitBatchRequest,
    ) -> Result<SubmitBatchReply, StoreError> {
        batches::submit(&self.pool, owner, self.model_allowlist.as_ref(), request).await
    }

    /// Returns a batch with its jobs in profile order, each with its profile and telemetry
    /// summary.
    ///
    /// A job's prompt is cleared because the batch carries it once. The batch holds at most
    /// 16 jobs.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidBatch`] when `batch_id` is not a job-shaped id,
    /// [`StoreError::NotFound`] when no batch has it and [`StoreError::Database`] when a
    /// query fails.
    pub async fn get_batch(
        &self,
        batch_id: &str,
    ) -> Result<fleet_proto::v1::GetBatchReply, StoreError> {
        self.get_batch_for(None, batch_id).await
    }

    /// Returns a batch like [`Store::get_batch`] when `owner` owns any of its jobs.
    ///
    /// The batch row shows to the owner of any member job, and the reply lists only the jobs
    /// `owner` owns. A batch with none of `owner`'s jobs is [`StoreError::NotFound`], the same
    /// as an unknown id. `None` reads any batch.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::get_batch`].
    pub async fn get_batch_for(
        &self,
        owner: Option<i64>,
        batch_id: &str,
    ) -> Result<fleet_proto::v1::GetBatchReply, StoreError> {
        let (mut reply, ids) = batches::get_head(&self.pool, owner, batch_id).await?;
        for id in &ids {
            let mut job = self.get_job_with_summary_for(owner, id).await?;
            job.prompt.clear();
            reply.jobs.push(job);
        }
        Ok(reply)
    }

    /// Reads the profile blob a running job pins, authorised against its lease. The reply catalog
    /// is the snapshot stored on a job queued by an earlier release, or empty, never the live
    /// catalog.
    ///
    /// The job must be `RUNNING` at `attempt` on `box_name` with an unexpired lease. A job
    /// that does not exist gives the same error as a lease mismatch. The model allowlist is
    /// checked against the pinned blob, so a job queued before the list changed is refused.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidJob`] when `job_id` fails validation,
    /// [`StoreError::LeaseDenied`] when no job matches the lease,
    /// [`StoreError::UnknownProfile`] when the leased job pins no profile,
    /// [`StoreError::ToolsNotGranted`] when the blob has tools and the job owner no longer
    /// holds `profile:tools`, [`StoreError::ModelDenied`] when the pinned model is outside the
    /// configured allowlist, [`StoreError::CatalogTooLarge`] when the job's stored catalog
    /// snapshot passes the item or byte cap, [`StoreError::OutOfRange`] when the stored blob or
    /// snapshot fails the hash check and [`StoreError::Database`] when the query fails.
    pub async fn get_profile_blob(
        &self,
        job_id: &str,
        attempt: u32,
        box_name: &BoxName,
    ) -> Result<GetProfileBlobReply, StoreError> {
        validate_job_id(job_id)?;
        profiles::blob_for_lease(
            &self.pool,
            job_id,
            attempt,
            box_name.as_str(),
            self.model_allowlist.as_ref(),
        )
        .await
    }

    /// Reads the whole transcript of the job a running judge job targets, authorised against
    /// the judge's lease.
    ///
    /// The judge must be a `RUNNING` judge job at `attempt` on `box_name` with an unexpired
    /// lease. The target comes from the judge row, never from the request. Any mismatch,
    /// including a job that does not exist, gives the same [`StoreError::LeaseDenied`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidJob`] when `job_id` fails validation,
    /// [`StoreError::LeaseDenied`] when no judge job matches the lease,
    /// [`StoreError::OutOfRange`] when the stored transcript passes [`MAX_TRANSCRIPT_ROWS`]
    /// rows or [`MAX_TRANSCRIPT_BYTES`] bytes of text and [`StoreError::Database`] when a
    /// query fails.
    pub async fn get_job_transcript(
        &self,
        job_id: &str,
        attempt: u32,
        box_name: &BoxName,
    ) -> Result<GetJobTranscriptReply, StoreError> {
        validate_job_id(job_id)?;
        let attempt = i32::try_from(attempt).map_err(|_| StoreError::LeaseDenied)?;
        let target: String = sqlx::query_scalar(SELECT_JUDGE_TARGET)
            .bind(job_id)
            .bind(attempt)
            .bind(box_name.as_str())
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::LeaseDenied)?;
        let rows = sqlx::query(READ_ALL_TRANSCRIPT)
            .bind(&target)
            .bind(MAX_TRANSCRIPT_ROWS + 1)
            .fetch_all(&self.pool)
            .await?;
        if i64::try_from(rows.len()).map_or(true, |len| len > MAX_TRANSCRIPT_ROWS) {
            return Err(StoreError::OutOfRange("transcript"));
        }
        let chunks = rows
            .iter()
            .map(|row| {
                Ok(TranscriptChunk {
                    seq: count(row.try_get("seq")?, "seq")?,
                    ts_ms: count(row.try_get("ts_ms")?, "ts_ms")?,
                    text: row.try_get("chunk")?,
                    truncated: row.try_get("truncated")?,
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let bytes: usize = chunks.iter().map(|chunk| chunk.text.len()).sum();
        if bytes > MAX_TRANSCRIPT_BYTES {
            return Err(StoreError::OutOfRange("transcript"));
        }
        Ok(GetJobTranscriptReply {
            target_job_id: target,
            chunks,
        })
    }

    /// Cancels a job.
    ///
    /// One statement decides by the stored state. A `QUEUED` job becomes `CANCELLED` at
    /// once with `finished_at` set. A `RUNNING` job only gets `cancel_requested`; its box
    /// sees the flag on the next report and ends the job. Any other state is returned
    /// unchanged, so a repeat cancel is safe.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidJob`] when `job_id` fails validation,
    /// [`StoreError::NotFound`] when no job has it, and [`StoreError::Database`] when the
    /// statement fails.
    pub async fn cancel_job(&self, job_id: &str) -> Result<Job, StoreError> {
        self.cancel_job_for(None, job_id).await
    }

    /// Cancels a job like [`Store::cancel_job`] when `owner` may cancel it.
    ///
    /// `Some(user)` matches only that user's jobs. Another user's job is
    /// [`StoreError::NotFound`], the same as an unknown id, and stays untouched. `None` is the
    /// box token and legacy view and matches any job.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::cancel_job`].
    pub async fn cancel_job_for(
        &self,
        owner: Option<i64>,
        job_id: &str,
    ) -> Result<Job, StoreError> {
        validate_job_id(job_id)?;
        let row = sqlx::query(CANCEL_JOB)
            .bind(job_id)
            .bind(owner)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::NotFound)?;
        job_from_row(&row)
    }

    /// Records a progress or final report from the box that holds the job and renews its
    /// lease.
    ///
    /// One statement matches the job id, the attempt and the box on a `RUNNING` row, then
    /// stores `phase` and `progress` and moves the lease expiry to one store lease from
    /// now. Only that holder can append `chunks`, in the same transaction. `phase` is cut
    /// to [`MAX_PHASE_CHARS`] characters and `progress` to [`MAX_PROGRESS_CHARS`].
    ///
    /// With `terminal_state` set to `SUCCEEDED`, `FAILED` or `CANCELLED`, the same
    /// statement also ends the job: it stores the state, `finished_at`, `exit_code`,
    /// `error` (cut to [`crate::jobs::MAX_ERROR_CHARS`] characters), `pr_url` and `branch`. The row
    /// is then no longer `RUNNING`, so a second final report is stale. Result fields on a
    /// report without `terminal_state` are ignored.
    ///
    /// A chunk whose `seq` is already stored is skipped and counts as acked. A report
    /// carries at most [`MAX_CHUNKS_PER_REPORT`] chunks, each `seq` at least 1 and strictly
    /// greater than the one before it. Each stored chunk is charged its text length or
    /// [`MIN_CHUNK_COST_BYTES`], whichever is larger. Once the charge would pass
    /// [`MAX_TRANSCRIPT_BYTES`] or the row count would pass [`MAX_TRANSCRIPT_ROWS`], one
    /// marker row with `truncated` set takes the first dropped `seq`, and that chunk and
    /// every later one is dropped and acked. All new chunks go in with one
    /// `INSERT ... ON CONFLICT DO NOTHING`.
    ///
    /// The reply carries the new expiry, the cancel flag, `transcript_truncated` and
    /// `acked_through_seq`, the end of the contiguous stored prefix starting at 1. After
    /// truncation it also covers the dropped chunks of this report.
    ///
    /// A `CANCELLED` final report matches only when `cancel_requested` is set.
    ///
    /// Telemetry `events` and the `summary` go in through [`crate::telemetry`] in the same
    /// transaction, so only the holder of the running job can write them. A repeated event
    /// `seq` is skipped, and the summary replaces the stored snapshot.
    ///
    /// A `ci` status is stored on the job when the job opened a pull request and is an agent
    /// job. Once the stored state is terminal (`success`, `failure` or `timeout`) a later
    /// status changes nothing and stores no log. A `failure` log goes to `job_ci_log`. Any
    /// terminal report turns a `pending` CI state into `timeout`, so a job never ends with CI
    /// still pending. A bad status, or one for a job without a pull request, gives
    /// [`StoreError::InvalidTelemetry`] and stores nothing.
    ///
    /// A `failure` that this report stores, on a `SUCCEEDED` report, ends in the retry decision
    /// of the same transaction: with `max_ci_retries` above 0, fewer fix Jobs in the chain than
    /// that and a failure log, one fix Job is inserted for the same repo and branch, and
    /// `ci_retry` on the failed job records the outcome. The unique key and the unique parent
    /// make a second insert impossible. A report of any other ending, a `timeout`, or a
    /// repeated `failure` decides nothing.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidJob`] when the terminal state, `pr_url`, `error` or
    /// `branch` is invalid (a reported `branch` must be `swarm/` and the id of the chain
    /// root), [`StoreError::InvalidChunk`] when a report has too many chunks,
    /// a `seq` is 0, out of the database range or not increasing, or a chunk text holds a
    /// NUL character, [`StoreError::TelemetryTooLarge`] when a report carries too many
    /// events, [`StoreError::InvalidTelemetry`] when an event or the summary holds a value
    /// the store cannot keep, [`StoreError::StaleReport`] when no running row matches the job,
    /// attempt and box (a reaped `LOST` row no longer matches) or a `CANCELLED` report
    /// arrives without a cancel request, and [`StoreError::Database`] when a statement
    /// fails. A failed call stores nothing.
    pub async fn report_job(
        &self,
        box_name: &BoxName,
        request: &ReportJobRequest,
    ) -> Result<ReportJobReply, StoreError> {
        self.report_job_with::<dyn ReportHook>(box_name, request, None)
            .await
    }

    /// Stores a report like [`Store::report_job`] and runs `hook` in the same transaction,
    /// after every report write and before the commit.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::report_job`], and any error of `hook`, which rolls the whole
    /// report back.
    pub async fn report_job_with<H: ReportHook + ?Sized>(
        &self,
        box_name: &BoxName,
        request: &ReportJobRequest,
        hook: Option<&H>,
    ) -> Result<ReportJobReply, StoreError> {
        let job_id = request.job_id.as_str();
        let attempt = i32::try_from(request.attempt).map_err(|_| StoreError::StaleReport)?;
        let root_id = self.report_root(request).await?;
        let terminal = validate_terminal(request, &root_id)?;
        let rows = check_chunks(&request.chunks)?;
        let telemetry = telemetry::check(&request.events, request.summary.as_ref())?;
        let ci = request
            .ci
            .as_ref()
            .map(|ci| validate_ci(request, ci).ok_or(StoreError::InvalidTelemetry))
            .transpose()?;
        let phase: String = request.phase.chars().take(MAX_PHASE_CHARS).collect();
        let progress: String = request.progress.chars().take(MAX_PROGRESS_CHARS).collect();
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(REPORT_JOB)
            .bind(job_id)
            .bind(attempt)
            .bind(box_name.as_str())
            .bind(&phase)
            .bind(&progress)
            .bind(self.lease.as_secs_f64())
            .bind(terminal.as_ref().map(|t| t.state))
            .bind(terminal.as_ref().and_then(|t| t.pr_url.as_deref()))
            .bind(terminal.as_ref().and_then(|t| t.error.as_deref()))
            .bind(terminal.as_ref().and_then(|t| t.exit_code))
            .bind(terminal.as_ref().and_then(|t| t.branch.as_deref()))
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::StaleReport)?;
        let lease_ms: Option<i64> = row.try_get("lease_ms")?;
        let cancel_requested: bool = row.try_get("cancel_requested")?;
        let stored: i64 = row.try_get("transcript_bytes")?;
        let mut bytes =
            usize::try_from(stored).map_err(|_| StoreError::OutOfRange("transcript"))?;
        let (row_count, mut truncated): (i64, bool) = sqlx::query_as(TRANSCRIPT_STATE)
            .bind(job_id)
            .fetch_one(&mut *tx)
            .await?;
        if !rows.is_empty() {
            let seqs: Vec<i64> = rows.iter().map(|row| row.0).collect();
            let known: HashSet<i64> = sqlx::query_scalar(TRANSCRIPT_KNOWN_SEQS)
                .bind(job_id)
                .bind(&seqs)
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
            let plan = plan_chunks(&rows, &known, bytes, row_count, truncated);
            (bytes, truncated) = (plan.bytes, plan.truncated);
            if !plan.seqs.is_empty() {
                sqlx::query(INSERT_CHUNKS)
                    .bind(job_id)
                    .bind(&plan.seqs)
                    .bind(&plan.ts_ms)
                    .bind(&plan.text)
                    .bind(&plan.marks)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(SET_TRANSCRIPT_BYTES)
                    .bind(job_id)
                    .bind(i64::try_from(bytes).map_err(|_| StoreError::OutOfRange("transcript"))?)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        telemetry::persist(&mut tx, job_id, &telemetry).await?;
        if terminal.is_some() || request.verdict.is_some() {
            let succeeded = terminal.as_ref().is_some_and(|t| t.state == "SUCCEEDED");
            store_verdict(&mut tx, job_id, succeeded, request.verdict.as_ref()).await?;
        }
        if let (Some(state), Some(report)) = (ci, request.ci.as_ref()) {
            let succeeded = terminal.as_ref().is_some_and(|t| t.state == "SUCCEEDED");
            let retry = succeeded.then_some(self.max_ci_retries);
            record_ci(&mut tx, job_id, state, report, retry).await?;
        }
        if terminal.is_some() {
            sqlx::query(END_CI).bind(job_id).execute(&mut *tx).await?;
        }
        if let Some(hook) = hook {
            let failed = terminal.as_ref().is_some_and(|t| t.state == "FAILED");
            run_hook(hook, &mut tx, job_id, attempt, failed).await?;
        }
        let mut acked: i64 = sqlx::query_scalar(TRANSCRIPT_PREFIX)
            .bind(job_id)
            .fetch_one(&mut *tx)
            .await?;
        if truncated && let Some(last) = rows.last() {
            acked = acked.max(last.0);
        }
        tx.commit().await?;
        Ok(ReportJobReply {
            lease_expires_at_ms: ms(lease_ms, "lease")?.unwrap_or_default(),
            cancel_requested,
            acked_through_seq: u64::try_from(acked).map_err(|_| StoreError::OutOfRange("seq"))?,
            transcript_truncated: truncated,
        })
    }

    /// Returns the redacted failure log fleetd reported with the `failure` CI state of
    /// `job_id`, or `None` when the job has none.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when the query fails.
    pub async fn get_ci_log(&self, job_id: &str) -> Result<Option<String>, StoreError> {
        Ok(sqlx::query_scalar(SELECT_CI_LOG)
            .bind(job_id)
            .fetch_optional(&self.pool)
            .await?)
    }

    /// Marks every `RUNNING` job whose lease has expired as `LOST` and returns how many.
    ///
    /// One statement tests `state = 'RUNNING'` and `lease_expires_at < now()` and sets
    /// `state`, `finished_at` and the fixed `error` text `lease expired`, so a report that
    /// renews the lease first wins and a report that arrives after the reap is stale. A
    /// `LOST` job is never retried: the box may have pushed commits before it vanished. A
    /// `pending` CI state of the job becomes `timeout` in the same statement.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when the statement fails.
    pub async fn reap_expired(&self) -> Result<u64, StoreError> {
        let done = sqlx::query(REAP_EXPIRED).execute(&self.pool).await?;
        Ok(done.rows_affected())
    }

    /// Deletes up to `limit` event rows of terminal jobs finished more than `days` days ago.
    ///
    /// `days` and `limit` are not range checked here: the caller (`retention::Policy`) holds
    /// the validated bounds.
    ///
    /// The cutoff is `now()` in the database minus `days`, measured from `finished_at` and
    /// from `created_at` when that is null. Rows another transaction holds are skipped.
    /// Jobs in `QUEUED` or `RUNNING` are never touched. Returns the rows deleted.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when the statement fails.
    pub async fn prune_events(&self, days: i32, limit: i64) -> Result<u64, StoreError> {
        let done = sqlx::query(PRUNE_EVENTS)
            .bind(days)
            .bind(limit)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected())
    }

    /// Deletes up to `limit` summary rows by the same rule as [`Store::prune_events`]. The
    /// same statement deletes up to `limit` rows of each of the CI failure log, timing,
    /// timing span and shell command tables for the same kind of job, so they follow the
    /// summary age. Jobs are never deleted, so no cascade removes them. The count holds
    /// summary rows only.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when the statement fails.
    pub async fn prune_summaries(&self, days: i32, limit: i64) -> Result<u64, StoreError> {
        let done = sqlx::query(PRUNE_SUMMARIES)
            .bind(days)
            .bind(limit)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected())
    }

    /// Starts a `REPEATABLE READ`, read only transaction, so every query in it sees one
    /// snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when the transaction cannot start.
    pub async fn begin_read(&self) -> Result<Transaction<'static, Postgres>, StoreError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }

    /// Lists boxes with their sessions, optionally one box.
    ///
    /// Box status and every age come from the database clock at read time: `UNKNOWN`
    /// with no heartbeat, `LIVE` under 90 seconds, `STALE` under 10 minutes, `LOST`
    /// beyond. Returns the server time in milliseconds with the views.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Database`] when a query fails.
    pub async fn list_fleet(&self, only: Option<&str>) -> Result<(u64, Vec<BoxView>), StoreError> {
        self.list_fleet_for(None, only).await
    }

    /// Lists boxes like [`Store::list_fleet`] for `owner`.
    ///
    /// Boxes and sessions have no user owner. `None` and the bootstrap user see every field.
    /// Any other user gets each session with `last_prompt`, `last_message` and `workdir`
    /// cleared, because those carry the text of other people's work.
    ///
    /// # Errors
    ///
    /// The errors of [`Store::list_fleet`].
    pub async fn list_fleet_for(
        &self,
        owner: Option<i64>,
        only: Option<&str>,
    ) -> Result<(u64, Vec<BoxView>), StoreError> {
        let redact = match owner {
            Some(user) => {
                let bootstrap: i64 = sqlx::query_scalar(SELECT_BOOTSTRAP_USER)
                    .fetch_one(&self.pool)
                    .await?;
                user != bootstrap
            }
            None => false,
        };
        let mut tx = self.begin_read().await?;
        let as_of_ms = count(
            sqlx::query_scalar::<_, i64>(NOW_MS)
                .fetch_one(&mut *tx)
                .await?,
            "as_of_ms",
        )?;
        #[cfg(test)]
        if let Some(gate) = &self.snapshot_gate {
            gate.reached.notify_one();
            gate.resume.notified().await;
        }
        let box_rows = sqlx::query(LIST_BOXES)
            .bind(only)
            .fetch_all(&mut *tx)
            .await?;
        let session_rows = sqlx::query(LIST_SESSIONS)
            .bind(only)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;

        let mut sessions: BTreeMap<String, Vec<SessionView>> = BTreeMap::new();
        for row in &session_rows {
            sessions
                .entry(row.try_get("box")?)
                .or_default()
                .push(session_view(row)?);
        }
        let mut bad_counts = 0;
        let mut boxes = Vec::with_capacity(box_rows.len());
        for row in &box_rows {
            let name: String = row.try_get("box")?;
            let status: String = row.try_get("status")?;
            let mut sessions = sessions.remove(&name).unwrap_or_default();
            if redact {
                for session in &mut sessions {
                    session.last_prompt = None;
                    session.last_message = None;
                    session.workdir = None;
                }
            }
            boxes.push(BoxView {
                sessions,
                ..box_view(row, name, &status, &mut bad_counts)?
            });
        }
        if bad_counts > 0 {
            tracing::warn!(bad_counts, "stored queue values are not counts; read as 0");
        }
        Ok((as_of_ms, boxes))
    }
}

async fn store_ci(
    tx: &mut Transaction<'_, Postgres>,
    job_id: &str,
    state: CiState,
    report: &JobCi,
) -> Result<bool, StoreError> {
    let (open_pr, kind, stored): (bool, String, Option<String>) = sqlx::query_as(SELECT_CI)
        .bind(job_id)
        .fetch_one(&mut **tx)
        .await?;
    if !open_pr || kind != "agent" {
        return Err(StoreError::InvalidTelemetry);
    }
    if stored
        .as_deref()
        .map(ci_state)
        .transpose()?
        .is_some_and(CiState::is_terminal)
    {
        return Ok(false);
    }
    sqlx::query(SET_CI)
        .bind(job_id)
        .bind(ci_name(state))
        .bind(report.url.as_deref())
        .execute(&mut **tx)
        .await?;
    if let Some(log) = &report.failure_log {
        sqlx::query(INSERT_CI_LOG)
            .bind(job_id)
            .bind(log)
            .execute(&mut **tx)
            .await?;
    }
    Ok(state == CiState::Failure)
}

async fn record_ci(
    tx: &mut Transaction<'_, Postgres>,
    job_id: &str,
    state: CiState,
    report: &JobCi,
    retry: Option<u32>,
) -> Result<(), StoreError> {
    let failed = store_ci(tx, job_id, state, report).await?;
    if let (true, Some(max)) = (failed, retry) {
        decide_ci_retry(tx, job_id, report.failure_log.as_deref(), max).await?;
    }
    Ok(())
}

impl Store {
    async fn report_root(&self, request: &ReportJobRequest) -> Result<String, StoreError> {
        if request.terminal_state.is_none() || request.branch.is_none() {
            return Ok(String::new());
        }
        sqlx::query_scalar(ROOT_ID)
            .bind(request.job_id.as_str())
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::StaleReport)
    }
}

async fn store_verdict(
    tx: &mut Transaction<'_, Postgres>,
    job_id: &str,
    succeeded: bool,
    verdict: Option<&JobVerdict>,
) -> Result<(), StoreError> {
    let kind: String = sqlx::query_scalar(SELECT_KIND)
        .bind(job_id)
        .fetch_one(&mut **tx)
        .await?;
    let judge = kind == "judge";
    let Some(verdict) = verdict else {
        return if succeeded && judge {
            Err(StoreError::InvalidTelemetry)
        } else {
            Ok(())
        };
    };
    if !succeeded || !judge || validate_verdict(verdict).is_err() {
        return Err(StoreError::InvalidTelemetry);
    }
    let stored = sqlx::query(INSERT_VERDICT)
        .bind(job_id)
        .bind(i16::try_from(verdict.score).map_err(|_| StoreError::InvalidTelemetry)?)
        .bind(&verdict.reason)
        .bind(&verdict.judge_model)
        .execute(&mut **tx)
        .await?;
    if stored.rows_affected() == 0 {
        return Err(StoreError::InvalidTelemetry);
    }
    Ok(())
}

async fn insert_events(
    tx: &mut Transaction<'_, Postgres>,
    rows: &[Prepared],
) -> Result<HashSet<(String, String)>, sqlx::Error> {
    let boxes: Vec<&str> = rows.iter().map(|r| r.envelope.box_name.as_str()).collect();
    let ids: Vec<String> = rows.iter().map(|r| r.envelope.id.to_string()).collect();
    let boots: Vec<&str> = rows.iter().map(|r| r.envelope.boot_id.as_str()).collect();
    let seqs: Vec<i64> = rows.iter().map(|r| r.seq).collect();
    let versions: Vec<i32> = rows.iter().map(|r| r.schema_version).collect();
    let sources: Vec<&str> = rows.iter().map(|r| r.envelope.source.as_str()).collect();
    let kinds: Vec<&str> = rows.iter().map(|r| r.envelope.kind.as_str()).collect();
    let captured: Vec<i64> = rows.iter().map(|r| r.captured_at_ms).collect();
    let occurred: Vec<Option<i64>> = rows.iter().map(|r| r.occurred_at_ms).collect();
    let sessions: Vec<Option<&str>> = rows
        .iter()
        .map(|r| r.envelope.session_id.as_deref())
        .collect();
    let prompts: Vec<Option<&str>> = rows
        .iter()
        .map(|r| r.envelope.prompt_id.as_deref())
        .collect();
    let workdirs: Vec<Option<&str>> = rows.iter().map(|r| r.envelope.workdir.as_deref()).collect();
    let payloads: Vec<&str> = rows.iter().map(|r| r.payload.as_str()).collect();

    let inserted = sqlx::query(INSERT_EVENTS)
        .bind(boxes)
        .bind(ids)
        .bind(boots)
        .bind(seqs)
        .bind(versions)
        .bind(sources)
        .bind(kinds)
        .bind(captured)
        .bind(occurred)
        .bind(sessions)
        .bind(prompts)
        .bind(workdirs)
        .bind(payloads)
        .fetch_all(&mut **tx)
        .await?;
    inserted
        .iter()
        .map(|row| Ok((row.try_get("box")?, row.try_get("id")?)))
        .collect()
}

async fn apply_projection(
    tx: &mut Transaction<'_, Postgres>,
    env: &Envelope,
    captured_at_ms: i64,
    projection: &Projection,
) -> Result<(), sqlx::Error> {
    sqlx::query(UPSERT_SESSION)
        .bind(&env.box_name)
        .bind(&projection.session_id)
        .bind(&projection.session_kind)
        .bind(projection.state.as_str())
        .bind(captured_at_ms)
        .bind(&projection.workdir)
        .bind(&projection.prompt)
        .bind(&projection.message)
        .bind(&projection.notification)
        .bind(&env.kind)
        .bind(projection.apply_state)
        .bind(projection.reopen)
        .bind(projection.creates_row)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn session_state(raw: &str) -> SessionState {
    match State::parse(raw) {
        Some(State::Active) => SessionState::Active,
        Some(State::Working) => SessionState::Working,
        Some(State::Idle) => SessionState::Idle,
        Some(State::Stalled) => SessionState::Stalled,
        Some(State::Ended) => SessionState::Ended,
        Some(State::Crashed) => SessionState::Crashed,
        None => SessionState::Unspecified,
    }
}

fn box_status(raw: &str) -> BoxStatus {
    match raw {
        "unknown" => BoxStatus::Unknown,
        "live" => BoxStatus::Live,
        "stale" => BoxStatus::Stale,
        "lost" => BoxStatus::Lost,
        _ => BoxStatus::Unspecified,
    }
}

fn session_view(row: &PgRow) -> Result<SessionView, StoreError> {
    let state: String = row.try_get("state")?;
    Ok(SessionView {
        session_id: row.try_get("session_id")?,
        kind: row.try_get("kind")?,
        state: session_state(&state).into(),
        state_age_s: count(row.try_get("state_age_s")?, "state_age_s")?,
        workdir: row.try_get("workdir")?,
        last_prompt: row.try_get("last_prompt")?,
        last_message: row.try_get("last_message")?,
        last_event_age_s: count(row.try_get("last_event_age_s")?, "last_event_age_s")?,
    })
}

fn box_view(row: &PgRow, name: String, status: &str, bad: &mut u32) -> Result<BoxView, StoreError> {
    let heartbeat_age: Option<i64> = row.try_get("heartbeat_age_s")?;
    Ok(BoxView {
        hostname: row.try_get("hostname")?,
        status: box_status(status).into(),
        heartbeat_age_s: heartbeat_age
            .map(|age| count(age, "heartbeat_age_s"))
            .transpose()?,
        boot_id: row.try_get("boot_id")?,
        fleetd_version: row.try_get("fleetd_version")?,
        queue_pending: parse_count(row.try_get("queue_pending")?, bad),
        queue_oldest_age_s: parse_count(row.try_get("queue_oldest_age_s")?, bad),
        sessions: Vec::new(),
        r#box: name,
    })
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;

    const GATE_TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn a_lost_lease_displays_the_shared_constant() {
        assert_eq!(
            StoreError::LeaseDenied.to_string(),
            fleet_proto::ERR_LEASE_MISMATCH
        );
    }

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn heartbeat_for(name: &str) -> HeartbeatRequest {
        HeartbeatRequest {
            r#box: name.to_owned(),
            ..HeartbeatRequest::default()
        }
    }

    #[sqlx::test]
    async fn list_fleet_ignores_commits_made_after_its_snapshot(pool: PgPool) {
        let [first, second] = [1, 2].map(|n| format!("box-{n}"));
        let mut store = Store::new(pool);
        let gate = Arc::new(SnapshotGate::default());
        store.snapshot_gate = Some(gate.clone());
        let name = BoxName::new(&first).unwrap();
        store
            .heartbeat(&name, &heartbeat_for(&first))
            .await
            .unwrap();
        let reader = store.clone();
        let read = tokio::spawn(async move { reader.list_fleet(None).await });
        tokio::time::timeout(GATE_TIMEOUT, gate.reached.notified())
            .await
            .unwrap_or_else(|_| panic!("list_fleet never reached the snapshot gate"));
        let late = BoxName::new(&second).unwrap();
        store
            .heartbeat(&late, &heartbeat_for(&second))
            .await
            .unwrap();
        gate.resume.notify_one();
        let (_, boxes) = tokio::time::timeout(GATE_TIMEOUT, read)
            .await
            .unwrap_or_else(|_| panic!("list_fleet did not finish after the gate resumed"))
            .unwrap()
            .unwrap();
        assert_eq!(boxes.len(), 1);
        store.snapshot_gate = None;
        let (_, boxes) = store.list_fleet(None).await.unwrap();
        assert_eq!(boxes.len(), 2);
    }

    #[sqlx::test]
    async fn list_fleet_warns_once_for_many_bad_counts(pool: PgPool) {
        let store = Store::new(pool.clone());
        for n in 0..3 {
            let raw = format!("box-{n}");
            let name = BoxName::new(&raw).unwrap();
            store.heartbeat(&name, &heartbeat_for(&raw)).await.unwrap();
        }
        sqlx::query(
            "UPDATE boxes SET state = jsonb_set(jsonb_set(state, '{queue_pending}', '\"x\"'), '{queue_oldest_age_s}', '\"y\"')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        let (_, boxes) = store.list_fleet(None).await.unwrap();
        drop(guard);
        assert_eq!(boxes.len(), 3);
        let output = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert_eq!(output.matches("not counts").count(), 1, "{output}");
        assert!(output.contains("bad_counts=6"), "{output}");
    }

    #[test]
    fn parse_count_tallies_bad_values_without_logging() {
        let mut bad = 0;
        assert_eq!(parse_count(None, &mut bad), 0);
        assert_eq!(parse_count(Some("12".into()), &mut bad), 12);
        assert_eq!(bad, 0);
        assert_eq!(parse_count(Some("junk".into()), &mut bad), 0);
        assert_eq!(parse_count(Some("-1".into()), &mut bad), 0);
        assert_eq!(bad, 2);
    }
}
