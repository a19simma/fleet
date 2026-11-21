//! Batch submission: one prompt dispatched once per Profile, stored in one transaction.

use std::collections::HashSet;
use std::fmt;

use fleet_core::model_allowlist::ModelAllowlist;
use fleet_core::{EventId, Profile};
use fleet_proto::v1::{GetBatchReply, SubmitBatchReply, SubmitBatchRequest, SubmitJobRequest};
use sqlx::{PgPool, Row};

use crate::environments::{self, EnvPin, EnvRequest};
use crate::jobs::{validate_job_id, validate_submit};
use crate::profiles::{
    Viewer, check_profile_tools, read_tools_grant, require_model, validate_name,
};
use crate::store::StoreError;

/// Most profiles one batch may name.
pub const MAX_BATCH_PROFILES: usize = 16;

const INSERT_BATCH: &str = "INSERT INTO batch (batch_id, idempotency_key, prompt, repo, base_sha, repeats, \
     with_box_layer) VALUES ($1, $2, $3, $4, $5, 1, $6) ON CONFLICT (idempotency_key) DO NOTHING RETURNING batch_id";
const SELECT_BATCH_BY_KEY: &str =
    "SELECT batch_id, prompt, repo, base_sha, with_box_layer FROM batch WHERE idempotency_key = $1";
const SELECT_BATCH_JOBS: &str = "SELECT job_id, profile_name, profile_id, user_id, agent, environment_id, environment_version FROM jobs WHERE batch_id = $1 ORDER BY batch_pos LIMIT $2";
const SELECT_BATCH_BY_ID: &str = "SELECT prompt, repo, base_sha, repeats, \
     (EXTRACT(EPOCH FROM created_at) * 1000)::bigint AS created_at_ms FROM batch WHERE batch_id = $1";
const SELECT_BATCH_JOB_IDS: &str = "SELECT job_id FROM jobs WHERE batch_id = $1 \
     AND ($3::bigint IS NULL OR user_id = $3) ORDER BY batch_pos LIMIT $2";
const LOCK_OWNER: &str = "SELECT id FROM users WHERE id = $1 FOR SHARE";
const LOCK_VISIBLE_PROFILE: &str = "SELECT id FROM profile \
     WHERE name = $1 AND (owner_user_id = $2 OR visibility = 'shared') \
     ORDER BY (owner_user_id = $2) DESC, id LIMIT 1 FOR SHARE";
const LOCK_PROFILE_ID: &str = "SELECT pg_advisory_xact_lock($1)";
const SELECT_LATEST: &str = "SELECT v.version, v.hash, b.content FROM profile p \
     JOIN profile_version v ON v.profile_id = p.id AND v.version = p.latest_version \
     JOIN profile_blob b ON b.hash = v.hash WHERE p.id = $1";
const INSERT_BATCH_JOB: &str = concat!(
    "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, \
     batch_id, repeat_idx, batch_pos, profile_name, profile_id, profile_version, profile_hash, \
     user_id, agent, profile_tools_granted, environment_id, environment_version, ",
    crate::store::platform_pin_columns!(),
    ") VALUES ($1, $2, $3, $4, 'swarm/' || $1, false, $5, 0, $6, $7, $8, $9, $10, $11, $12, $13, \
     $14, $15, ",
    crate::store::platform_pin!("$16::boolean", "2147483647"),
    ")"
);
const SELECT_BOOTSTRAP_USER: &str = "SELECT bootstrap_user_id()";

/// Why a batch request was refused. The variants carry no client input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BatchInvalid {
    /// `repeats` is neither 0 nor 1.
    Repeats,
    /// `base_sha` is not 40 lowercase hex characters.
    BaseSha,
    /// The profile list is empty or longer than [`MAX_BATCH_PROFILES`].
    ProfileCount,
    /// A profile name breaks the profile name rule.
    ProfileName,
    /// The profile list names one profile twice.
    DuplicateProfile,
    /// A batch id is not a job-shaped id.
    BatchId,
}

impl fmt::Display for BatchInvalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Repeats => "repeats above 1 is not supported",
            Self::BaseSha => "invalid base sha",
            Self::ProfileCount => "a batch needs 1 to 16 profiles",
            Self::ProfileName => "invalid profile name",
            Self::DuplicateProfile => "duplicate profile in batch",
            Self::BatchId => "invalid batch id",
        })
    }
}

impl std::error::Error for BatchInvalid {}

/// A validated batch request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBatch {
    key: String,
    prompt: String,
    repo: String,
    base_sha: String,
    profiles: Vec<String>,
    agent: &'static str,
    environment: EnvRequest,
    with_box_layer: bool,
}

fn is_sha(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validates a batch request. This is the only check on these fields.
///
/// The key, prompt and repo go through the job validator, with `base_sha` as the base ref.
///
/// # Errors
///
/// Returns the [`StoreError`] of the first rule that fails. It never carries the input.
pub fn validate_batch(request: &SubmitBatchRequest) -> Result<NewBatch, StoreError> {
    if request.repeats > 1 {
        return Err(StoreError::InvalidBatch(BatchInvalid::Repeats));
    }
    if !is_sha(&request.base_sha) {
        return Err(StoreError::InvalidBatch(BatchInvalid::BaseSha));
    }
    if request.profiles.is_empty() || request.profiles.len() > MAX_BATCH_PROFILES {
        return Err(StoreError::InvalidBatch(BatchInvalid::ProfileCount));
    }
    let mut seen = HashSet::with_capacity(MAX_BATCH_PROFILES);
    for name in &request.profiles {
        validate_name(name)?;
        if !seen.insert(name.as_str()) {
            return Err(StoreError::InvalidBatch(BatchInvalid::DuplicateProfile));
        }
    }
    let job = validate_submit(&SubmitJobRequest {
        idempotency_key: request.idempotency_key.clone(),
        prompt: request.prompt.clone(),
        repo: request.repo.clone(),
        base_ref: request.base_sha.clone(),
        open_pr: false,
        agent: request.agent.clone(),
        profile: String::new(),
        environment: request.environment.clone(),
        platform_off: false,
        claude_login: String::new(),
    })?;
    Ok(NewBatch {
        key: job.key,
        prompt: job.prompt,
        repo: job.repo,
        base_sha: job.base_ref,
        profiles: request.profiles.clone(),
        agent: job.agent,
        environment: job.environment,
        with_box_layer: request.with_box_layer,
    })
}

/// Reads a batch row and the ids of its jobs in profile order.
///
/// The reply carries no jobs; the caller fills them in. The id is checked once here and an
/// unknown id is [`StoreError::NotFound`]. With an `owner`, only that user's jobs count and a
/// batch without any is [`StoreError::NotFound`] too. At most [`MAX_BATCH_PROFILES`] ids come back.
pub(crate) async fn get_head(
    pool: &PgPool,
    owner: Option<i64>,
    batch_id: &str,
) -> Result<(GetBatchReply, Vec<String>), StoreError> {
    validate_job_id(batch_id).map_err(|_| StoreError::InvalidBatch(BatchInvalid::BatchId))?;
    let row = sqlx::query(SELECT_BATCH_BY_ID)
        .bind(batch_id)
        .fetch_optional(pool)
        .await?
        .ok_or(StoreError::NotFound)?;
    let ids = sqlx::query(SELECT_BATCH_JOB_IDS)
        .bind(batch_id)
        .bind(i64::try_from(MAX_BATCH_PROFILES).unwrap_or(i64::MAX))
        .bind(owner)
        .fetch_all(pool)
        .await?
        .iter()
        .map(|row| row.try_get::<String, _>("job_id"))
        .collect::<Result<Vec<_>, _>>()?;
    if owner.is_some() && ids.is_empty() {
        return Err(StoreError::NotFound);
    }
    let repeats = u32::try_from(row.try_get::<i32, _>("repeats")?)
        .map_err(|_| StoreError::OutOfRange("batch repeats"))?;
    let created_at_ms = u64::try_from(row.try_get::<i64, _>("created_at_ms")?)
        .map_err(|_| StoreError::OutOfRange("batch created_at"))?;
    let reply = GetBatchReply {
        batch_id: batch_id.to_owned(),
        prompt: row.try_get("prompt")?,
        repo: row.try_get("repo")?,
        base_sha: row.try_get("base_sha")?,
        repeats,
        created_at_ms,
        jobs: Vec::new(),
    };
    Ok((reply, ids))
}

struct Pin {
    profile_id: i64,
    version: i32,
    hash: Vec<u8>,
    tools_granted: bool,
    platform_off: bool,
}

/// Locks and pins the latest version of each named profile as `viewer`, in the caller's
/// transaction.
///
/// A name resolves like single submit: the viewer's own profile first, then a shared one. A
/// [`Viewer::Shared`] sees shared profiles only. Each chosen profile row is locked `FOR SHARE`.
/// A profile that is absent and one that is someone else's private one both give
/// [`StoreError::UnknownProfile`].
///
/// A [`Viewer::User`] holds `profile:tools` when the grant row exists, read `FOR SHARE` with the
/// owner row like single submit, and a [`Viewer::Shared`] caller has no grant. Every pin records
/// that grant, and one profile with tools and no grant refuses the whole batch.
///
/// # Errors
///
/// [`StoreError::UnknownProfile`] for an absent or hidden profile or a missing user,
/// [`StoreError::ToolsNotGranted`] when a profile has tools and the viewer lacks the grant,
/// [`StoreError::OutOfRange`] when a stored profile blob fails its own validation,
/// [`StoreError::ModelDenied`] when a pinned model is outside `allowlist`, and a database error.
async fn pin_profiles(
    tx: &mut sqlx::PgConnection,
    viewer: Viewer,
    allowlist: Option<&ModelAllowlist>,
    names: &[String],
) -> Result<Vec<Pin>, StoreError> {
    if let Viewer::User(user) = viewer {
        sqlx::query(LOCK_OWNER)
            .bind(user)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::UnknownProfile)?;
    }
    let tools_granted = match viewer {
        Viewer::User(user) => read_tools_grant(&mut *tx, user).await?,
        Viewer::Shared => false,
    };
    let mut ids = Vec::with_capacity(names.len());
    for name in names {
        let id: i64 = sqlx::query_scalar(LOCK_VISIBLE_PROFILE)
            .bind(name)
            .bind(viewer.id())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::UnknownProfile)?;
        ids.push(id);
    }
    let mut order = ids.clone();
    order.sort_unstable();
    for id in order {
        sqlx::query(LOCK_PROFILE_ID)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    let mut pins = Vec::with_capacity(ids.len());
    for profile_id in ids {
        let row = sqlx::query(SELECT_LATEST)
            .bind(profile_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::UnknownProfile)?;
        let content: Vec<u8> = row.try_get("content")?;
        let profile = Profile::from_stored_json(&content)
            .map_err(|_| crate::profiles::blob_refusal(&content, "profile blob"))?;
        check_profile_tools(&profile, tools_granted)?;
        require_model(allowlist, profile.model.as_deref())?;
        pins.push(Pin {
            profile_id,
            version: row.try_get("version")?,
            hash: row.try_get("hash")?,
            tools_granted,
            platform_off: !profile.platform_layer.is_on(),
        });
    }
    Ok(pins)
}

fn stored_pin(row: &sqlx::postgres::PgRow) -> Result<Option<EnvPin>, StoreError> {
    let id: Option<i64> = row.try_get("environment_id")?;
    let version: Option<i32> = row.try_get("environment_version")?;
    Ok(id.zip(version).map(|(environment_id, version)| EnvPin {
        environment_id,
        version,
    }))
}

async fn resolve_batch_pins(
    tx: &mut sqlx::PgConnection,
    viewer: Viewer,
    request: &EnvRequest,
    repo: &str,
    pins: &[Pin],
) -> Result<Vec<Option<EnvPin>>, StoreError> {
    let Viewer::User(user) = viewer else {
        return Ok(vec![None; pins.len()]);
    };
    if !matches!(request, EnvRequest::Default) {
        let one = environments::resolve_pin(tx, user, request)
            .await?
            .into_pin()?;
        return Ok(vec![one; pins.len()]);
    }
    let repo_id = crate::store::registered_repo(tx, user, repo).await?;
    let mut resolved = Vec::with_capacity(pins.len());
    for pin in pins {
        let keys = environments::DefaultKeys {
            repo_id,
            profile_id: Some(pin.profile_id),
        };
        resolved.push(
            environments::resolve_pin_with_defaults(tx, user, request, keys)
                .await?
                .into_pin()?,
        );
    }
    Ok(resolved)
}

/// Whether the pins a stored batch holds still match what `batch` asks for.
///
/// A `Default` request re-resolves the bindings per child and compares the
/// full pin. Any other request needs every child pinned alike and matching.
async fn replay_pins_equal(
    tx: &mut sqlx::PgConnection,
    owner: i64,
    batch: &NewBatch,
    held: &[Option<EnvPin>],
    profile_ids: &[Option<i64>],
) -> Result<bool, StoreError> {
    if matches!(batch.environment, EnvRequest::Default) {
        for (pin, profile_id) in held.iter().zip(profile_ids) {
            if !crate::store::default_pin_matches(tx, owner, &batch.repo, *profile_id, *pin).await?
            {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    match held.split_first() {
        Some((first, rest)) => Ok(rest.iter().all(|pin| pin == first)
            && environments::pin_matches(tx, owner, &batch.environment, *first).await?),
        None => Ok(true),
    }
}

/// Creates a batch and one job per profile for `owner`, or returns the stored batch of the key.
///
/// The `profile:tools` rule of single submit applies: a profile with tools needs the grant of
/// `owner`, a legacy `None` owner has none, and every job stamps `profile_tools_granted` with
/// the grant read in the batch transaction. A named Environment resolves once through
/// [`environments::resolve_pin`] after the profiles, and every child stores that pin. With no
/// Environment in the request each child resolves its own default through
/// [`environments::resolve_pin_with_defaults`]: the repository binding for all, else the
/// binding of the child's profile. A replay of a named or `-` request compares the stored pin
/// with the request like single submit. A replay of a default request re-resolves the default
/// bindings of every child and compares each stored pin with the resolved one (see
/// `replay_pins_equal`), so a binding edited or revoked since the first submit is a conflict.
///
/// # Errors
///
/// [`StoreError::InvalidBatch`], [`StoreError::InvalidProfile`] or [`StoreError::InvalidJob`] for
/// a bad request, [`StoreError::KeyConflict`] when the key exists with other parameters, owner,
/// agent, profile list or Environment, every error of `pin_profiles` including
/// [`StoreError::ToolsNotGranted`], the Environment refusals of single submit, and a database
/// error.
pub(crate) async fn submit(
    pool: &PgPool,
    owner: Option<i64>,
    allowlist: Option<&ModelAllowlist>,
    request: &SubmitBatchRequest,
) -> Result<SubmitBatchReply, StoreError> {
    let batch = validate_batch(request)?;
    let viewer = Viewer::from(owner);
    if owner.is_none() && matches!(batch.environment, EnvRequest::Named(_)) {
        return Err(StoreError::UnknownEnvironment);
    }
    let owner = match owner {
        Some(owner) => owner,
        None => {
            sqlx::query_scalar(SELECT_BOOTSTRAP_USER)
                .fetch_one(pool)
                .await?
        }
    };
    let batch_id = EventId::generate().to_string();
    let mut tx = pool.begin().await?;
    let inserted = sqlx::query(INSERT_BATCH)
        .bind(&batch_id)
        .bind(&batch.key)
        .bind(&batch.prompt)
        .bind(&batch.repo)
        .bind(&batch.base_sha)
        .bind(batch.with_box_layer)
        .fetch_optional(&mut *tx)
        .await?;
    if inserted.is_none() {
        let stored = sqlx::query(SELECT_BATCH_BY_KEY)
            .bind(&batch.key)
            .fetch_one(&mut *tx)
            .await?;
        let stored_id: String = stored.try_get("batch_id")?;
        let same = stored.try_get::<String, _>("prompt")? == batch.prompt
            && stored.try_get::<String, _>("repo")? == batch.repo
            && stored.try_get::<String, _>("base_sha")? == batch.base_sha
            && stored.try_get::<bool, _>("with_box_layer")? == batch.with_box_layer;
        let rows = sqlx::query(SELECT_BATCH_JOBS)
            .bind(&stored_id)
            .bind(i64::try_from(MAX_BATCH_PROFILES).unwrap_or(i64::MAX))
            .fetch_all(&mut *tx)
            .await?;
        let mut names = Vec::with_capacity(rows.len());
        let mut job_ids = Vec::with_capacity(rows.len());
        let mut same_owner = true;
        let mut held = Vec::with_capacity(rows.len());
        let mut profile_ids = Vec::with_capacity(rows.len());
        for row in &rows {
            held.push(stored_pin(row)?);
            profile_ids.push(row.try_get::<Option<i64>, _>("profile_id")?);
            names.push(row.try_get::<String, _>("profile_name")?);
            job_ids.push(row.try_get::<String, _>("job_id")?);
            same_owner &= row.try_get::<i64, _>("user_id")? == owner
                && row.try_get::<String, _>("agent")? == batch.agent;
        }
        let pin_equal = replay_pins_equal(&mut tx, owner, &batch, &held, &profile_ids).await?;
        if !same || !same_owner || names != batch.profiles || !pin_equal {
            return Err(StoreError::KeyConflict);
        }
        return Ok(SubmitBatchReply {
            batch_id: stored_id,
            job_ids,
            created: false,
        });
    }
    let pins = pin_profiles(&mut tx, viewer, allowlist, &batch.profiles).await?;
    let env_pins =
        resolve_batch_pins(&mut tx, viewer, &batch.environment, &batch.repo, &pins).await?;
    let mut job_ids = Vec::with_capacity(pins.len());
    for (pos, ((name, pin), env_pin)) in batch.profiles.iter().zip(pins).zip(env_pins).enumerate() {
        let (environment_id, environment_version) = env_pin.map_or((None, None), |pin| {
            (Some(pin.environment_id), Some(pin.version))
        });
        let job_id = EventId::generate().to_string();
        sqlx::query(INSERT_BATCH_JOB)
            .bind(&job_id)
            .bind(&batch.prompt)
            .bind(&batch.repo)
            .bind(&batch.base_sha)
            .bind(&batch_id)
            .bind(i32::try_from(pos).map_err(|_| StoreError::OutOfRange("batch position"))?)
            .bind(name)
            .bind(pin.profile_id)
            .bind(pin.version)
            .bind(pin.hash)
            .bind(owner)
            .bind(batch.agent)
            .bind(pin.tools_granted)
            .bind(environment_id)
            .bind(environment_version)
            .bind(pin.platform_off)
            .execute(&mut *tx)
            .await?;
        job_ids.push(job_id);
    }
    tx.commit().await?;
    Ok(SubmitBatchReply {
        batch_id,
        job_ids,
        created: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::JobInvalid;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn request() -> SubmitBatchRequest {
        SubmitBatchRequest {
            idempotency_key: "k1".to_owned(),
            prompt: "do it".to_owned(),
            repo: "https://example.com/r.git".to_owned(),
            base_sha: SHA.to_owned(),
            repeats: 0,
            profiles: vec!["a".to_owned(), "b".to_owned()],
            agent: String::new(),
            environment: String::new(),
            with_box_layer: false,
        }
    }

    fn invalid(request: &SubmitBatchRequest) -> Option<BatchInvalid> {
        match validate_batch(request) {
            Err(StoreError::InvalidBatch(reason)) => Some(reason),
            _ => None,
        }
    }

    #[test]
    fn a_good_request_passes_with_repeats_0_or_1() {
        assert!(validate_batch(&request()).is_ok());
        let mut one = request();
        one.repeats = 1;
        assert!(validate_batch(&one).is_ok());
    }

    #[test]
    fn repeats_above_one_is_refused() {
        for repeats in [2, 3, u32::MAX] {
            let mut bad = request();
            bad.repeats = repeats;
            assert_eq!(invalid(&bad), Some(BatchInvalid::Repeats));
        }
    }

    #[test]
    fn the_agent_is_resolved_and_an_unknown_one_is_refused() {
        for (given, resolved) in [("", "claude"), ("claude", "claude"), ("codex", "codex")] {
            let mut req = request();
            given.clone_into(&mut req.agent);
            assert_eq!(
                validate_batch(&req).ok().map(|batch| batch.agent),
                Some(resolved),
                "{given:?}"
            );
        }
        for bad in ["Claude", "gpt", " kimi"] {
            let mut req = request();
            bad.clone_into(&mut req.agent);
            assert!(
                matches!(
                    validate_batch(&req),
                    Err(StoreError::InvalidJob(JobInvalid::Agent))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn base_sha_must_be_40_lowercase_hex() {
        let upper = SHA.to_uppercase();
        let short = &SHA[..39];
        let long = format!("{SHA}0");
        let non_hex = format!("{}g", &SHA[..39]);
        for bad in [upper.as_str(), short, long.as_str(), non_hex.as_str(), ""] {
            let mut req = request();
            bad.clone_into(&mut req.base_sha);
            assert_eq!(invalid(&req), Some(BatchInvalid::BaseSha), "{bad}");
        }
    }

    #[test]
    fn profile_list_is_bounded_unique_and_named_well() {
        let mut none = request();
        none.profiles.clear();
        assert_eq!(invalid(&none), Some(BatchInvalid::ProfileCount));
        let mut many = request();
        many.profiles = (0..=MAX_BATCH_PROFILES).map(|n| format!("p{n}")).collect();
        assert_eq!(invalid(&many), Some(BatchInvalid::ProfileCount));
        let mut full = request();
        full.profiles = (0..MAX_BATCH_PROFILES).map(|n| format!("p{n}")).collect();
        assert!(validate_batch(&full).is_ok());
        let mut dup = request();
        dup.profiles = vec!["a".to_owned(), "a".to_owned()];
        assert_eq!(invalid(&dup), Some(BatchInvalid::DuplicateProfile));
        let mut bad = request();
        bad.profiles = vec!["a b".to_owned()];
        assert!(matches!(
            validate_batch(&bad),
            Err(StoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn job_rules_apply_to_key_prompt_and_repo() {
        let mut key = request();
        key.idempotency_key.clear();
        assert!(matches!(
            validate_batch(&key),
            Err(StoreError::InvalidJob(_))
        ));
        let mut prompt = request();
        prompt.prompt = " ".to_owned();
        assert!(matches!(
            validate_batch(&prompt),
            Err(StoreError::InvalidJob(_))
        ));
        let mut repo = request();
        repo.repo = "http://example.com/r".to_owned();
        assert!(matches!(
            validate_batch(&repo),
            Err(StoreError::InvalidJob(_))
        ));
    }
}
