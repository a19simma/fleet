//! Per-job checkpoint columns (ADR-0111): the WIP branch a box pushed before its pod may be
//! deleted, and the Claude session id that lets a fresh pod resume.
//!
//! [`Checkpoints::ack`] records a checkpoint for a leased, running Job. The branch, the commit
//! and the session id are validated once, by [`CheckpointBranch`], [`CommitSha`] and
//! [`ClaudeSessionId`], and the store takes only those types. The row keeps the checkpoint
//! across attempts: a requeued Job resumes from it. [`Checkpoints::mark_missing`] flags a Job
//! whose pod vanished before an ack, so its resume starts from the base ref.

use std::fmt;

use fleet_proto::v1::ResumeInfo;
use serde_json::Value;
use sqlx::{PgConnection, PgPool};

use crate::ask::JobLease;

/// Longest checkpoint branch name, in bytes.
pub const MAX_BRANCH_BYTES: usize = 200;

/// Longest Claude session id, in bytes.
pub const MAX_SESSION_ID_BYTES: usize = 64;

const ACK: &str = "\
UPDATE jobs SET checkpoint_branch = $5, checkpoint_sha = $6, claude_session_id = $7, \
checkpoint_acked_at = now(), checkpoint_missing = false \
WHERE job_id = $1 AND user_id = $2 AND box = $3 AND attempt = $4 \
AND state = 'RUNNING' AND lease_expires_at > now()";

const MARK_MISSING: &str = "\
UPDATE jobs SET checkpoint_missing = true WHERE job_id = $1 AND checkpoint_acked_at IS NULL \
AND state IN ('QUEUED', 'RUNNING')";

type ResumeSource = (Option<String>, Option<String>, Option<String>, bool);

const RESUME_SOURCE: &str = "\
SELECT checkpoint_branch, checkpoint_sha, claude_session_id, checkpoint_missing \
FROM jobs WHERE job_id = $1 AND attempt > 1 \
AND (checkpoint_acked_at IS NOT NULL OR checkpoint_missing)";

const LATEST_ASK: &str = "\
SELECT v.spec_json, v.outcome_json FROM ask a \
JOIN ask_version v ON v.ask_id = a.ask_id AND v.version = a.version \
WHERE a.job_id = $1 AND a.parent_ask_id IS NULL AND a.state <> 'cancelled' \
ORDER BY a.seq DESC LIMIT 1";

const GET: &str = "\
SELECT checkpoint_branch, checkpoint_sha, claude_session_id, checkpoint_acked_at::text, \
checkpoint_missing FROM jobs WHERE job_id = $1";

/// Why a checkpoint value was refused. It carries none of the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointValueError {
    /// The branch is empty, longer than [`MAX_BRANCH_BYTES`], holds a byte outside ASCII
    /// letters, digits and `._/-`, starts with `-` or `/`, ends with `/` or `.lock`, or holds
    /// `..`, `//` or `/.`.
    Branch,
    /// The commit is not 40 or 64 lowercase hex digits.
    Sha,
    /// The session id is empty, longer than [`MAX_SESSION_ID_BYTES`] or holds a byte outside
    /// ASCII letters, digits and `-`.
    SessionId,
}

impl CheckpointValueError {
    /// A fixed reason for statuses, logs and tests.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Branch => "invalid checkpoint branch",
            Self::Sha => "invalid checkpoint commit",
            Self::SessionId => "invalid claude session id",
        }
    }
}

impl fmt::Display for CheckpointValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for CheckpointValueError {}

/// A validated checkpoint branch name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointBranch(String);

impl CheckpointBranch {
    /// Validates a branch name.
    ///
    /// # Errors
    ///
    /// Returns [`CheckpointValueError::Branch`].
    pub fn new(raw: &str) -> Result<Self, CheckpointValueError> {
        let bad = raw.is_empty()
            || raw.len() > MAX_BRANCH_BYTES
            || !raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
            || raw.starts_with(['-', '/'])
            || raw.ends_with(['/', '.'])
            || std::path::Path::new(raw)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
            || raw.contains("..")
            || raw.contains("//")
            || raw.contains("/.");
        if bad {
            return Err(CheckpointValueError::Branch);
        }
        Ok(Self(raw.to_owned()))
    }

    /// The branch name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A validated commit id: 40 or 64 lowercase hex digits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSha(String);

impl CommitSha {
    /// Validates a commit id.
    ///
    /// # Errors
    ///
    /// Returns [`CheckpointValueError::Sha`].
    pub fn new(raw: &str) -> Result<Self, CheckpointValueError> {
        let hex = raw
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'));
        if !matches!(raw.len(), 40 | 64) || !hex {
            return Err(CheckpointValueError::Sha);
        }
        Ok(Self(raw.to_owned()))
    }

    /// The commit id.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A validated Claude session id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeSessionId(String);

impl ClaudeSessionId {
    /// Validates a session id.
    ///
    /// # Errors
    ///
    /// Returns [`CheckpointValueError::SessionId`].
    pub fn new(raw: &str) -> Result<Self, CheckpointValueError> {
        if raw.is_empty()
            || raw.len() > MAX_SESSION_ID_BYTES
            || !raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(CheckpointValueError::SessionId);
        }
        Ok(Self(raw.to_owned()))
    }

    /// The session id.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a checkpoint operation failed. Messages are fixed text.
#[derive(Debug)]
pub enum CheckpointError {
    /// The Job is not running on that box and attempt for that user, or its lease ran out.
    Lease,
    /// The database failed.
    Db(sqlx::Error),
}

impl fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Lease => "lease does not match",
            Self::Db(_) => "checkpoint database error",
        })
    }
}

impl std::error::Error for CheckpointError {}

impl From<sqlx::Error> for CheckpointError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

/// The checkpoint columns of one Job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    /// The pushed branch, once acked.
    pub branch: Option<String>,
    /// The pushed commit, once acked.
    pub sha: Option<String>,
    /// The Claude session id, when the box reported one.
    pub claude_session_id: Option<String>,
    /// When the ack arrived, as Postgres renders it.
    pub acked_at: Option<String>,
    /// Whether the pod went away before an ack.
    pub missing: bool,
}

type CheckpointRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
);

/// Reads and writes the checkpoint columns of `jobs`.
#[derive(Clone)]
pub struct Checkpoints {
    pool: PgPool,
}

impl Checkpoints {
    /// A store over `pool`.
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Records the checkpoint of a Job the box holds and clears `checkpoint_missing`. A repeat
    /// replaces the earlier checkpoint.
    ///
    /// # Errors
    ///
    /// Returns [`CheckpointError::Lease`] when the Job is not `RUNNING` on that box, attempt
    /// and user with a live lease, and [`CheckpointError::Db`].
    pub async fn ack(
        &self,
        lease: JobLease<'_>,
        branch: &CheckpointBranch,
        sha: &CommitSha,
        session: Option<&ClaudeSessionId>,
    ) -> Result<(), CheckpointError> {
        let done = sqlx::query(ACK)
            .bind(lease.job_id)
            .bind(lease.user_id)
            .bind(lease.box_name)
            .bind(lease.attempt)
            .bind(branch.as_str())
            .bind(sha.as_str())
            .bind(session.map(ClaudeSessionId::as_str))
            .execute(&self.pool)
            .await?;
        if done.rows_affected() == 1 {
            Ok(())
        } else {
            Err(CheckpointError::Lease)
        }
    }

    /// Flags a queued or running Job that has no ack: its pod went away first. Returns whether
    /// a row changed.
    ///
    /// # Errors
    ///
    /// Returns [`CheckpointError::Db`].
    pub async fn mark_missing(&self, job_id: &str) -> Result<bool, CheckpointError> {
        let done = sqlx::query(MARK_MISSING)
            .bind(job_id)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() == 1)
    }

    /// The checkpoint columns of `job_id`, or `None` when no such Job exists.
    ///
    /// # Errors
    ///
    /// Returns [`CheckpointError::Db`].
    pub async fn get(&self, job_id: &str) -> Result<Option<Checkpoint>, CheckpointError> {
        let found: Option<CheckpointRow> = sqlx::query_as(GET)
            .bind(job_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(found.map(
            |(branch, sha, claude_session_id, acked_at, missing)| Checkpoint {
                branch,
                sha,
                claude_session_id,
                acked_at,
                missing,
            },
        ))
    }
}

fn question_of(spec: &Value) -> Option<String> {
    let text = spec.get("question").or_else(|| spec.get("summary"))?;
    text.as_str().map(str::to_owned)
}

fn answer_of(spec: &Value, outcome: &Value) -> Option<String> {
    let note = |outcome: &Value| {
        outcome
            .get("note")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .map(|n| format!(": {n}"))
            .unwrap_or_default()
    };
    Some(match outcome.get("outcome")?.as_str()? {
        "pick" => {
            let key = outcome.get("key")?.as_str()?;
            let label = spec
                .get("options")
                .and_then(Value::as_array)
                .and_then(|options| {
                    options
                        .iter()
                        .find(|o| o.get("key").and_then(Value::as_str) == Some(key))
                })
                .and_then(|o| o.get("label"))
                .and_then(Value::as_str)
                .unwrap_or(key);
            format!("chose {label} ({key}){}", note(outcome))
        }
        "dismiss" => "dismissed the question: decide and record your assumption".to_owned(),
        "approve" => "approved".to_owned(),
        "reject" => format!(
            "rejected{}",
            outcome
                .get("reason")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
                .map(|r| format!(": {r}"))
                .unwrap_or_default()
        ),
        "expired" => "no answer arrived before the question expired".to_owned(),
        _ => return None,
    })
}

/// The resume data of a freshly claimed Job: the checkpoint it acked or the missing flag, and
/// the question and answer of its latest Ask. `None` for a first attempt or a Job that never
/// checkpointed.
///
/// # Errors
///
/// Returns [`CheckpointError::Db`].
pub(crate) async fn resume_info(
    conn: &mut PgConnection,
    job_id: &str,
) -> Result<Option<ResumeInfo>, CheckpointError> {
    let source: Option<ResumeSource> = sqlx::query_as(RESUME_SOURCE)
        .bind(job_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some((branch, sha, session, missing)) = source else {
        return Ok(None);
    };
    let ask: Option<(String, Option<String>)> = sqlx::query_as(LATEST_ASK)
        .bind(job_id)
        .fetch_optional(&mut *conn)
        .await?;
    let (mut question, mut answer) = (None, None);
    if let Some((spec_json, outcome_json)) = ask
        && let Ok(spec) = serde_json::from_str::<Value>(&spec_json)
    {
        question = question_of(&spec);
        answer = outcome_json
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|outcome| answer_of(&spec, &outcome));
    }
    Ok(Some(ResumeInfo {
        checkpoint_branch: branch.unwrap_or_default(),
        checkpoint_sha: sha.unwrap_or_default(),
        claude_session_id: session,
        checkpoint_missing: missing,
        question,
        answer,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_branches_are_refused() {
        let long = "a".repeat(MAX_BRANCH_BYTES + 1);
        for bad in [
            "",
            "-x",
            "/x",
            "x/",
            "x.",
            "x.lock",
            "a..b",
            "a//b",
            "a/.b",
            "a b",
            "a\nb",
            "a\r\nb",
            "a\u{85}b",
            "a\u{2028}b",
            "a\\b",
            "a:b",
            "a@{b",
            "caf\u{e9}",
            long.as_str(),
        ] {
            assert_eq!(
                CheckpointBranch::new(bad).unwrap_err(),
                CheckpointValueError::Branch,
                "{bad:?}"
            );
        }
        for ok in ["fleet/wip/job-1", "a", &"a".repeat(MAX_BRANCH_BYTES)] {
            assert!(CheckpointBranch::new(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn shas_and_session_ids_are_closed_sets() {
        let sha40 = "0123456789abcdef0123456789abcdef01234567";
        assert!(CommitSha::new(sha40).is_ok());
        assert!(CommitSha::new(&sha40.repeat(2)[..64]).is_ok());
        for bad in [
            "",
            &sha40[..39],
            &sha40.to_uppercase(),
            "g123456789abcdef0123456789abcdef01234567",
        ] {
            assert_eq!(
                CommitSha::new(bad).unwrap_err(),
                CheckpointValueError::Sha,
                "{bad:?}"
            );
        }
        assert!(ClaudeSessionId::new("3f2b8c1e-9d4a-4e6f-8a1b-0c2d3e4f5a6b").is_ok());
        for bad in [
            "",
            "a b",
            "a\n",
            "a/b",
            &"a".repeat(MAX_SESSION_ID_BYTES + 1),
        ] {
            assert_eq!(
                ClaudeSessionId::new(bad).unwrap_err(),
                CheckpointValueError::SessionId,
                "{bad:?}"
            );
        }
    }
}
