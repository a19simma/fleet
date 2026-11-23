//! Postgres credential store over a [`Sealer`] (ADR-0040).
//!
//! Plaintext is held in [`Secret`] values, which zero their buffer on drop. The release reply
//! copies each value into a plain `String` for the wire, and that copy is not zeroed. No error
//! or `Debug` output carries it.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_core::capability::Capability;
use fleet_core::credential::{
    BotIdentity, CredentialError, CredentialKind, CredentialShape, GITHUB_HOST, Secret,
    fingerprint, validate,
};
use fleet_core::host::{HostError, HostKind, HostName};
use fleet_core::pool::{CredentialLabel, MAX_POOL_SIZE};
use fleet_proto::MAX_CREDENTIALS_PER_USER;
use sqlx::{PgPool, Row};

use super::app_jwt::{AppJwt, AppKey};
use super::app_mint::{
    AppClient, Installation, InstallationDirectory, InstallationToken, MintError,
    REQUESTED_PERMISSIONS,
};
use super::app_policy::AppPolicy;
use super::capability::ERR_CAPABILITY_NOT_GRANTED;
use super::clock::{Clock, SystemClock};
use super::github::MAX_EXPIRY_MS;
use super::seal::{Aad, SealError, Sealer};

#[path = "app_lane.rs"]
mod app_lane;
mod limits;
mod pools;
mod requeue;
mod select;

pub use limits::{PRIOR_HITS, STREAK_SCAN_CAP, cooldown_for};
pub use pools::{DEFAULT_ROW_PRIORITY, PoolMember, WindowState};
pub use requeue::{
    ERR_LIMITS_EXHAUSTED, LOGIN_BACKOFF_BASE, LimitReport, MAX_CREDENTIAL_REQUEUES,
    MAX_EXHAUSTED_WAIT,
};

pub use app_lane::MintPolicy;
use app_lane::{MintScope, MintedToken};

const UPSERT: &str = "\
INSERT INTO credentials (user_id, kind, shape, ciphertext, key_id, fingerprint, login, expires_at, host, label, \
priority) \
VALUES ($1, $2, $3, '\\x'::bytea, 'pending', $4, $5, to_timestamp($6::bigint / 1000.0), $7, $8, $9) \
ON CONFLICT (user_id, kind, host, label) DO UPDATE SET shape = EXCLUDED.shape, \
fingerprint = EXCLUDED.fingerprint, login = EXCLUDED.login, expires_at = EXCLUDED.expires_at, \
priority = COALESCE($10, credentials.priority) \
WHERE credentials.tombstoned_at IS NULL RETURNING id, priority";

const LOCK_USER: &str = "SELECT pg_advisory_xact_lock($1)";

const COUNT_OTHERS: &str = "\
SELECT count(*) FROM credentials WHERE user_id = $1 AND NOT (kind = $2 AND host = $3 AND label = $4) \
AND kind <> 'claude_login' AND tombstoned_at IS NULL";

const ENSURE_POOL: &str =
    "INSERT INTO credential_pools (user_id, kind) VALUES ($1, $2) ON CONFLICT DO NOTHING";

const LOCK_POOL: &str =
    "SELECT user_id FROM credential_pools WHERE user_id = $1 AND kind = $2 FOR UPDATE";

const COUNT_POOL_OTHERS: &str = "\
SELECT count(*) FROM credentials WHERE user_id = $1 AND kind = $2 AND label <> $3 AND tombstoned_at IS NULL";

const KIND_OF_LIVE: &str = "SELECT kind FROM credentials WHERE id = $1 AND user_id = $2 AND kind <> 'claude_login' \
     AND tombstoned_at IS NULL";

const HOST_KIND_FOR_SHARE: &str = "SELECT kind FROM git_hosts WHERE host = $1 FOR SHARE";

const HOST_KIND: &str = "SELECT kind FROM git_hosts WHERE host = $1";

const INSERT_AUDIT: &str = "\
INSERT INTO credential_audit (user_id, host, kind, action, outcome) VALUES ($1, $2, $3, $4, $5)";

const SELECT_FOR_HOST: &str = "\
SELECT id, shape, fingerprint, login, (EXTRACT(EPOCH FROM expires_at) * 1000)::bigint AS expires_ms, \
ciphertext, key_id, label, priority FROM credentials \
WHERE user_id = $1 AND kind = $2 AND host = $3 AND label = 'default' AND tombstoned_at IS NULL FOR SHARE";

const STORE_SEALED: &str = "UPDATE credentials SET ciphertext = $1, key_id = $2 WHERE id = $3";

const LIST: &str = "\
SELECT id, kind, shape, fingerprint, login, host, label, priority, \
(EXTRACT(EPOCH FROM expires_at) * 1000)::bigint AS expires_ms \
FROM credentials WHERE user_id = $1 AND kind <> 'claude_login' AND tombstoned_at IS NULL ORDER BY id";

const LIST_FOR_HOST: &str = "\
SELECT id, kind, shape, fingerprint, login, host, label, priority, \
(EXTRACT(EPOCH FROM expires_at) * 1000)::bigint AS expires_ms \
FROM credentials WHERE user_id = $1 AND host = $2 AND kind <> 'claude_login' AND tombstoned_at IS NULL ORDER BY id";

const DELETE: &str = "DELETE FROM credentials WHERE id = $1 AND user_id = $2";

const LOCK_FOR_DELETE: &str = "\
SELECT kind, host FROM credentials WHERE id = $1 AND user_id = $2 AND tombstoned_at IS NULL FOR UPDATE";

const HAS_MINT_HISTORY: &str =
    "SELECT EXISTS (SELECT 1 FROM github_app_mint WHERE credential_id = $1)";

const TOMBSTONE: &str =
    "UPDATE credentials SET tombstoned_at = now() WHERE id = $1 AND user_id = $2";

const LIVE_CREDENTIAL: &str =
    "SELECT id FROM credentials WHERE id = $1 AND tombstoned_at IS NULL FOR SHARE";

const SELECT_FOR_USE: &str = "\
SELECT kind, ciphertext, key_id FROM credentials WHERE id = $1 AND user_id = $2 AND tombstoned_at IS NULL FOR SHARE";

const SELECT_LEASE: &str = "\
SELECT user_id, agent, repo, claude_login FROM jobs \
WHERE job_id = $1 AND attempt = $2 AND box = $3 AND state = 'RUNNING' \
AND lease_expires_at > now() FOR SHARE";

const SELECT_RELEASABLE: &str = "\
SELECT id, kind, (expires_at IS NOT NULL AND expires_at <= now()) AS expired \
FROM credentials WHERE user_id = $1 AND kind = ANY($2) AND host = 'github.com' AND tombstoned_at IS NULL ORDER BY id";

const SELECT_JOB_HOST: &str = "\
SELECT kind, allow_private, ARRAY(SELECT host(a) FROM unnest(approved_ips) AS a)::text[] AS approved_ips \
FROM git_hosts WHERE host = $1 FOR SHARE";

const REPO_REVOKED: &str = "\
SELECT EXISTS (SELECT 1 FROM user_repos WHERE user_id = $1 AND host = $2 AND path = $3 \
AND verified_at <= to_timestamp(0))";

const SELECT_HOST_PAT: &str = "\
SELECT id, (expires_at IS NOT NULL AND expires_at <= now()) AS expired \
FROM credentials WHERE user_id = $1 AND kind = 'forgejo_pat' AND host = $2 AND label = 'default' \
AND tombstoned_at IS NULL FOR UPDATE";

const LATEST_JOB: &str = "\
SELECT job_id, repo FROM jobs WHERE user_id = $1 ORDER BY created_at DESC, job_id DESC LIMIT 1";

const READ_CAPABILITY: &str =
    "SELECT user_id FROM user_capabilities WHERE user_id = $1 AND capability = $2 FOR SHARE";

const INSERT_USE: &str = "INSERT INTO credential_use (credential_id, job_id) VALUES ($1, $2)";

const LOCK_CREDENTIAL: &str = "SELECT id FROM credentials WHERE id = $1 AND user_id = $2 AND kind = 'github_app' AND tombstoned_at IS NULL FOR UPDATE";

const COUNT_ATTEMPTS: &str = "SELECT count(*) FROM github_app_mint WHERE job_id = $1 AND scope = 'job' AND outcome = 'attempt'";

const COUNT_USER_ATTEMPTS: &str = "\
SELECT count(*) FROM github_app_mint m JOIN credentials c ON c.id = m.credential_id \
WHERE c.user_id = $1 AND m.outcome = 'attempt' AND m.at > clock_timestamp() - $2::bigint * interval '1 second'";

const DENIED_RECENTLY: &str = "\
SELECT EXISTS (SELECT 1 FROM github_app_mint WHERE job_id IS NOT DISTINCT FROM $1 AND credential_id = $5 AND scope = $4 AND outcome = 'denied' \
AND reason = $2 AND at > now() - $3::bigint * interval '1 second')";

const INSERT_ROOT: &str = "\
WITH fresh AS (SELECT gen_random_uuid() AS id) \
INSERT INTO github_app_mint (mint_id, attempt_id, credential_id, job_id, repo, installation_id, \
requested_permissions, outcome, reason, scope) \
SELECT id, id, $1, $2, $3, $4, $5, $6, $7, $8 FROM fresh RETURNING attempt_id::text";

const INSERT_OUTCOME: &str = "\
INSERT INTO github_app_mint (mint_id, attempt_id, credential_id, job_id, repo, installation_id, \
requested_permissions, outcome, reason, expires_at, scope) \
VALUES (gen_random_uuid(), $1::uuid, $2, $3, $4, $5, $6, $7, $8, to_timestamp($9::bigint), $10)";

/// The longest a Job may run that the mint cap plans for, in seconds (ADR-0058, SEC-004).
pub const MAX_JOB_DURATION_SECS: u64 = 24 * 60 * 60;

/// Seconds between refreshes: the one-hour token life less the ten-minute refresh window.
pub const REFRESH_INTERVAL_SECS: u64 = 50 * 60;

/// Mints beyond the planned ones, for retries and a re-claimed attempt.
pub const MINT_CAP_MARGIN: u32 = 4;

/// Most `attempt` rows one Job may hold.
///
/// The cap counts the first mint, one refresh per [`REFRESH_INTERVAL_SECS`] across the
/// longest Job of [`MAX_JOB_DURATION_SECS`] (29 refreshes) and a margin of
/// [`MINT_CAP_MARGIN`] (4), which makes 34 (ADR-0058, SEC-004, SEC-011). A release past it fails
/// with [`StoreError::MintCapReached`].
pub const MAX_APP_MINTS_PER_JOB: u32 = 1 + 29 + MINT_CAP_MARGIN;

const _: () = assert!(
    MAX_JOB_DURATION_SECS.div_ceil(REFRESH_INTERVAL_SECS) == 29,
    "MAX_APP_MINTS_PER_JOB assumes 29 refreshes"
);

/// Most mint attempts one User may start in [`MINT_RATE_WINDOW_SECS`] (ADR-0058, SEC-003).
pub const MAX_APP_MINTS_PER_USER_PER_MINUTE: u32 = 20;

/// The window, in seconds, over which [`MAX_APP_MINTS_PER_USER_PER_MINUTE`] counts.
pub const MINT_RATE_WINDOW_SECS: i64 = 60;

/// A `denied` row for a Job is not written again while one with the same reason is younger than
/// this many seconds, so a Box that retries at the cap cannot grow the audit table.
pub const DENIED_DEDUPE_SECS: i64 = 60;

/// The longest the installation lookup and the token mint may take together on a release, a
/// refresh or a verify. A release or refresh finishes inside [`fleet_proto::CALL_BUDGET`] with
/// [`MINT_HEADROOM`] left.
pub const MINT_BUDGET: Duration = Duration::from_secs(7);

/// What the server keeps of [`fleet_proto::CALL_BUDGET`] for the database writes around the
/// mint: the outcome row, the recheck and the revoke.
pub const MINT_HEADROOM: Duration = Duration::from_secs(3);

const _: () = assert!(
    MINT_BUDGET.as_secs() + MINT_HEADROOM.as_secs() == fleet_proto::CALL_BUDGET.as_secs(),
    "the mint budget and its headroom must add up to the client call budget"
);

const REASON_CAP: &str = "job mint cap";
const REASON_CANCELLED: &str = "mint cancelled";
const REASON_USER_RATE: &str = "user mint rate";
const REASON_MINT_FAILED: &str = "mint failed";
const REASON_LEASE: &str = "lease lost after mint";
const REASON_CAPABILITY: &str = "capability gone after mint";
const REASON_OUTCOME: &str = "outcome write failed";
const REASON_REVOKE: &str = "revoke refused";
const REASON_CREDENTIAL: &str = "credential gone after mint";
const REASON_INSTALLATION_ALLOWLIST: &str = "installation not on allowlist";
const REASON_REPO_ALLOWLIST: &str = "repository not allowed";
const REASON_INSTALLATION_BINDING: &str = "installation binding refused";

const MAX_AUDIT_REPO_CHARS: usize = 140;

fn audit_repo(repo: &str) -> String {
    let bounded: String = repo.chars().take(MAX_AUDIT_REPO_CHARS).collect();
    if bounded.is_empty() {
        "-".to_owned()
    } else {
        bounded
    }
}

fn refusal_reason(err: &StoreError) -> &'static str {
    match err {
        StoreError::InstallationDenied => REASON_INSTALLATION_ALLOWLIST,
        StoreError::RepoDenied => REASON_REPO_ALLOWLIST,
        _ => REASON_MINT_FAILED,
    }
}

#[derive(Clone)]
struct MintRecord {
    credential_id: i64,
    job_id: Option<String>,
    repo: String,
    installation: String,
    scope: MintScope,
}

fn requested_permissions_text() -> String {
    REQUESTED_PERMISSIONS
        .iter()
        .map(|(name, level)| format!("{name}:{level}"))
        .collect::<Vec<_>>()
        .join(",")
}

impl MintRecord {
    async fn root(
        &self,
        conn: &mut sqlx::PgConnection,
        outcome: &str,
        reason: Option<&str>,
    ) -> Result<String, sqlx::Error> {
        sqlx::query_scalar(INSERT_ROOT)
            .bind(self.credential_id)
            .bind(&self.job_id)
            .bind(&self.repo)
            .bind(&self.installation)
            .bind(requested_permissions_text())
            .bind(outcome)
            .bind(reason)
            .bind(self.scope.wire())
            .fetch_one(conn)
            .await
    }

    async fn outcome(
        &self,
        conn: &mut sqlx::PgConnection,
        attempt_id: &str,
        outcome: &str,
        reason: Option<&str>,
        expires_at: Option<u64>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(INSERT_OUTCOME)
            .bind(attempt_id)
            .bind(self.credential_id)
            .bind(&self.job_id)
            .bind(&self.repo)
            .bind(&self.installation)
            .bind(requested_permissions_text())
            .bind(outcome)
            .bind(reason)
            .bind(expires_at.and_then(|at| i64::try_from(at).ok()))
            .bind(self.scope.wire())
            .execute(conn)
            .await
            .map(|_| ())
    }

    async fn outcome_pooled(
        &self,
        pool: &PgPool,
        attempt_id: &str,
        outcome: &str,
        reason: Option<&str>,
    ) {
        let written = async {
            let mut conn = pool.acquire().await?;
            self.outcome(&mut conn, attempt_id, outcome, reason, None)
                .await
        }
        .await;
        if let Err(err) = written {
            tracing::error!(%err, outcome, "github app mint audit row not written");
        }
    }
}

struct Armed {
    lane: Arc<AppLane>,
    pool: PgPool,
    record: MintRecord,
    attempt_id: String,
    token: InstallationToken,
}

impl Armed {
    async fn revoke(&self) -> bool {
        let revoked = self.lane.revoke(&self.token).await;
        let (outcome, reason) = if revoked {
            ("revoked", None)
        } else {
            ("revoke_failed", Some(REASON_REVOKE))
        };
        self.record
            .outcome_pooled(&self.pool, &self.attempt_id, outcome, reason)
            .await;
        revoked
    }
}

struct RevokeGuard {
    armed: Option<Armed>,
}

impl RevokeGuard {
    async fn revoke(&mut self) -> bool {
        let Some(armed) = &self.armed else {
            return true;
        };
        let revoked = armed.revoke().await;
        self.armed = None;
        revoked
    }

    fn disarm(&mut self) -> Option<InstallationToken> {
        self.armed.take().map(|a| a.token)
    }
}

impl Drop for RevokeGuard {
    fn drop(&mut self) {
        let Some(armed) = self.armed.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                armed.revoke().await;
            });
        } else {
            tracing::error!(
                attempt_id = %armed.attempt_id,
                credential_id = armed.record.credential_id,
                "github app token not revoked: guard dropped outside a runtime"
            );
        }
    }
}

/// What a probe mint is scoped to.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ProbeTarget<'a> {
    /// The repository of the User's most recent Job, which also names the audit row's Job.
    LatestJob,
    /// The given repository, with no Job.
    Repo(&'a str),
}

/// A probe-scope installation token held for one call. Dropping it revokes the token.
pub(crate) struct ProbeLease {
    guard: RevokeGuard,
}

impl ProbeLease {
    /// The token text, or `None` once the lease is finished.
    pub(crate) fn token(&self) -> Option<&str> {
        self.guard.armed.as_ref().map(|armed| armed.token.expose())
    }

    /// Revokes the token and reports whether GitHub accepted the revoke.
    pub(crate) async fn finish(mut self) -> bool {
        self.guard.revoke().await
    }
}

/// Closes an `attempt` row as `failed` when the future that holds it is dropped before the mint
/// returns.
///
/// The write-ahead `attempt` row exists before the GitHub calls. A dropped handler (the client
/// gave up, tonic enforced the deadline or the process is stopping) would leave it with no
/// outcome. GitHub may already have created a token that nothing holds and nothing can revoke,
/// because its value was never read. The row still counts toward the per-Job cap and the
/// per-User rate: the token may exist, so the slot stays spent.
struct AttemptGuard {
    open: Option<(PgPool, MintRecord, String)>,
}

impl AttemptGuard {
    fn open(pool: &PgPool, record: &MintRecord, attempt_id: &str) -> Self {
        Self {
            open: Some((pool.clone(), record.clone(), attempt_id.to_owned())),
        }
    }

    fn close(&mut self) {
        self.open = None;
    }
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        let Some((pool, record, attempt_id)) = self.open.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                record
                    .outcome_pooled(&pool, &attempt_id, "failed", Some(REASON_CANCELLED))
                    .await;
            });
        } else {
            tracing::error!(
                %attempt_id,
                credential_id = record.credential_id,
                "github app mint attempt not closed: guard dropped outside a runtime"
            );
        }
    }
}

#[cfg(test)]
pub(super) fn armed_guard_for_test(
    lane: AppLane,
    pool: PgPool,
    token: InstallationToken,
) -> impl Drop {
    RevokeGuard {
        armed: Some(Armed {
            lane: Arc::new(lane),
            pool,
            record: MintRecord {
                credential_id: 1,
                job_id: Some("job".to_owned()),
                repo: "o/widget".to_owned(),
                installation: "1".to_owned(),
                scope: MintScope::Job,
            },
            attempt_id: "attempt-under-test".to_owned(),
            token,
        }),
    }
}

fn wanted_kinds(agent: &str) -> Vec<&'static str> {
    let mut wanted: Vec<&'static str> = agent_kinds(agent)
        .iter()
        .map(|kind| kind.wire_name())
        .collect();
    wanted.extend(
        CredentialKind::ALL
            .into_iter()
            .filter(|kind| kind.is_forge())
            .map(CredentialKind::wire_name),
    );
    wanted
}

struct AppCredential {
    lane: Arc<AppLane>,
    id: i64,
}

struct Minted<'a> {
    record: &'a MintRecord,
    attempt_id: &'a str,
    expires_at: u64,
}

struct Release<'a> {
    job_id: &'a str,
    attempt: i32,
    box_name: &'a str,
    user_id: i64,
    repo: &'a str,
}

/// The result of comparing the configured App id with the one GitHub reports for the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppIdCheck {
    /// GitHub reports the configured App id.
    Match,
    /// GitHub reports a different App id: the key belongs to another App.
    Mismatch,
    /// GitHub could not answer, so the key was not compared.
    Unchecked,
}

/// The GitHub App mint lane: the parsed key, the App id, the token client, the operator
/// allowlists and the bot identity a Job commits under (ADR-0058).
pub struct AppLane {
    key: AppKey,
    app_id: String,
    client: AppClient,
    identity: BotIdentity,
    policy: AppPolicy,
    directory: Option<Arc<dyn InstallationDirectory>>,
    budget: Duration,
}

impl AppLane {
    async fn mint(
        &self,
        released: &[ReleasedCredential],
        repo: &str,
    ) -> Result<InstallationToken, StoreError> {
        let installation = released
            .iter()
            .find(|c| c.kind == CredentialKind::GithubApp)
            .and_then(|c| std::str::from_utf8(c.value.expose()).ok())
            .and_then(|text| text.parse::<u64>().ok())
            .ok_or(StoreError::MintFailed)?;
        self.mint_installation(installation, repo).await
    }

    fn sign(&self) -> Result<(AppJwt, u64), StoreError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| StoreError::MintFailed)?
            .as_secs();
        let jwt = self
            .key
            .sign(&self.app_id, now)
            .map_err(|_| StoreError::MintFailed)?;
        Ok((jwt, now))
    }

    fn allow_installation(&self, installation: u64) -> Result<(), StoreError> {
        if self.policy.installation_allowed(installation) {
            Ok(())
        } else {
            tracing::warn!("github app installation is not on the allowlist");
            Err(StoreError::InstallationDenied)
        }
    }

    fn allow_repo(&self, repo: &str) -> Result<(), StoreError> {
        if self.policy.repo_allowed(repo) {
            Ok(())
        } else {
            tracing::warn!("github app repository is not allowed");
            Err(StoreError::RepoDenied)
        }
    }

    fn binding_fault(&self, installation: u64, found: &Installation) -> Option<&'static str> {
        if found.id != installation {
            Some("installation id differs")
        } else if found.app_id.to_string() != self.app_id {
            Some("installation belongs to another app")
        } else if found.suspended {
            Some("installation is suspended")
        } else if !self.policy.account_matches(&found.account_login) {
            Some("installation account differs")
        } else {
            None
        }
    }

    async fn bind_installation(&self, jwt: &AppJwt, installation: u64) -> Result<(), StoreError> {
        let found = match &self.directory {
            Some(directory) => directory.installation(jwt, installation).await,
            None => self.client.installation(jwt, installation).await,
        }
        .map_err(|err: MintError| {
            tracing::warn!(error = %err, "github app installation lookup failed");
            StoreError::MintFailed
        })?;
        self.binding_fault(installation, &found)
            .map_or(Ok(()), |fault| {
                tracing::warn!(fault, "github app installation refused");
                Err(StoreError::InstallationDenied)
            })
    }

    async fn vet_installation(&self, installation: u64) -> Result<(), StoreError> {
        self.allow_installation(installation)?;
        let (jwt, _) = self.sign()?;
        self.bind_installation(&jwt, installation).await
    }

    async fn mint_installation(
        &self,
        installation: u64,
        repo: &str,
    ) -> Result<InstallationToken, StoreError> {
        let (jwt, now) = self.sign()?;
        let within = async {
            self.bind_installation(&jwt, installation).await?;
            self.client
                .mint(&jwt, installation, repo_name(repo), now)
                .await
                .map_err(|err| {
                    tracing::warn!(error = %err, "github app token mint failed");
                    StoreError::MintFailed
                })
        };
        tokio::time::timeout(self.budget, within)
            .await
            .unwrap_or_else(|_| {
                tracing::warn!("github app lookup and mint outlasted the budget");
                Err(StoreError::MintFailed)
            })
    }

    /// Compares the configured App id with the one GitHub reports for the key.
    pub async fn check_app_id(&self) -> AppIdCheck {
        let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return AppIdCheck::Unchecked;
        };
        let Ok(jwt) = self.key.sign(&self.app_id, now.as_secs()) else {
            return AppIdCheck::Unchecked;
        };
        match self.client.app_id(&jwt).await {
            Ok(id) if id.to_string() == self.app_id => AppIdCheck::Match,
            Ok(_) => AppIdCheck::Mismatch,
            Err(err) => {
                tracing::warn!(error = %err, "github app id check failed");
                AppIdCheck::Unchecked
            }
        }
    }

    async fn revoke(&self, token: &InstallationToken) -> bool {
        match self.client.revoke(token).await {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(error = %err, "github app token revoke failed");
                false
            }
        }
    }

    /// Builds the lane. `app_id` is the JWT `iss` text, `identity` is what the Box commits under
    /// and `policy` holds the operator allowlists.
    pub fn new(
        key: AppKey,
        app_id: String,
        client: AppClient,
        identity: BotIdentity,
        policy: AppPolicy,
    ) -> Self {
        Self {
            key,
            app_id,
            client,
            identity,
            policy,
            directory: None,
            budget: MINT_BUDGET,
        }
    }

    /// Replaces the lookup and mint budget, [`MINT_BUDGET`] by default. A seam for tests.
    #[must_use]
    pub const fn with_budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    /// Reads installations through `directory` instead of the client, for tests that cannot
    /// reach GitHub.
    #[must_use]
    pub fn with_directory(mut self, directory: Arc<dyn InstallationDirectory>) -> Self {
        self.directory = Some(directory);
        self
    }
}

impl fmt::Debug for AppLane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AppLane(..)")
    }
}

pub(super) fn repo_name(repo: &str) -> &str {
    let last = repo
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(repo);
    last.strip_suffix(".git").unwrap_or(last)
}

async fn record_uses(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ids: &[i64],
    job_id: &str,
) -> Result<(), StoreError> {
    for id in ids {
        sqlx::query(INSERT_USE)
            .bind(id)
            .bind(job_id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// One credential released to a Box for a leased Job.
pub struct ReleasedCredential {
    /// What the credential authenticates against.
    pub kind: CredentialKind,
    /// Storage shape.
    pub shape: CredentialShape,
    /// The secret value.
    pub value: Secret,
    /// Expiry in milliseconds since the Unix epoch, set on a minted installation token.
    pub expires_at_ms: Option<u64>,
    /// The git identity to commit under, set on the `github_app` credential only.
    pub git_identity: Option<BotIdentity>,
}

/// What `GetJobCredentials` releases for one leased Job: the agent and GitHub credentials the
/// reply lists directly, and the facts of the Job repository host.
#[derive(Debug)]
pub struct JobRelease {
    /// The agent credentials and, for a GitHub host, the forge credential.
    pub credentials: Vec<ReleasedCredential>,
    /// The Job repository host, read when the reply was built.
    pub host: ReleasedHost,
}

/// The Job repository host and its delivery facts, read live from `git_hosts`.
#[derive(Debug)]
pub struct ReleasedHost {
    /// The normalised host name of the Job repository.
    pub host: String,
    /// The kind stored for the host.
    pub kind: HostKind,
    /// Whether an admin approved the host for private addresses.
    pub allow_private: bool,
    /// The addresses approved with `allow_private`, as canonical text.
    pub approved_ips: Vec<String>,
    /// The owner's `forgejo_pat` for exactly this host, set on a Forgejo host only. A GitHub
    /// host's forge credential is the forge entry of [`JobRelease::credentials`].
    pub forgejo: Option<ReleasedCredential>,
}

struct JobTarget {
    host: String,
    path: String,
}

/// Whether `repo` names a path on the local filesystem, the only form the file-repo seam serves.
///
/// Accepted: `file://` followed by an absolute path (an empty authority, so `file:///srv/x.git`),
/// or an absolute path itself. The path must start with exactly one `/` and name something
/// after it. Refused: any authority (`file://host/x`, `file://localhost/x`), a leading `//`
/// (`//host/a/b`, `///x`, `file:////x`), a bare `/` or `file:///`, and any other prefix. The
/// match is case-sensitive and does not trim.
fn is_file_repo(repo: &str) -> bool {
    let path = repo.strip_prefix("file://").unwrap_or(repo);
    path.strip_prefix('/')
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'))
}

fn hostless_host() -> ReleasedHost {
    ReleasedHost {
        host: String::new(),
        kind: HostKind::Github,
        allow_private: false,
        approved_ips: Vec::new(),
        forgejo: None,
    }
}

fn select_github_lane(
    found: &mut Vec<(i64, CredentialKind, bool)>,
    login_job: bool,
) -> Result<CredentialKind, StoreError> {
    let forge = found
        .iter()
        .map(|(_, kind, _)| *kind)
        .filter(|kind| kind.is_forge())
        .min_by_key(|kind| *kind != CredentialKind::GithubApp)
        .ok_or(StoreError::NoGithub)?;
    found.retain(|(_, kind, _)| !kind.is_forge() || *kind == forge);
    if !login_job && found.iter().all(|(_, kind, _)| kind.is_forge()) {
        return Err(StoreError::NoAgentCredential);
    }
    let forge_expired = found
        .iter()
        .any(|(_, kind, expired)| kind.is_forge() && *expired);
    found.retain(|(_, kind, expired)| kind.is_forge() || !*expired);
    if forge_expired || (!login_job && found.iter().all(|(_, kind, _)| kind.is_forge())) {
        return Err(StoreError::Expired);
    }
    Ok(forge)
}

fn plain_release(kind: CredentialKind, value: Secret) -> ReleasedCredential {
    ReleasedCredential {
        kind,
        shape: CredentialShape::StaticSecret,
        value,
        expires_at_ms: None,
        git_identity: None,
    }
}

fn job_target(repo: &str) -> Option<JobTarget> {
    if let Some(github) = super::app_policy::RepoRef::parse(repo) {
        return Some(JobTarget {
            host: GITHUB_HOST.to_owned(),
            path: format!("{}/{}", github.owner(), github.name()),
        });
    }
    let (host, path) = fleet_core::repo::RepoRef::locate(repo).ok()?;
    Some(JobTarget { host, path })
}

impl fmt::Debug for ReleasedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReleasedCredential")
            .field("kind", &self.kind)
            .field("shape", &self.shape)
            .finish_non_exhaustive()
    }
}

/// The capability a User must hold to store or have released a credential of `kind`.
///
/// Only the `github_app` kind needs one: [`Capability::ForgeGithubApp`] (ADR-0058). `put`
/// checks it at save, and the release and verify paths check it again.
pub const fn required_capability(kind: CredentialKind) -> Option<Capability> {
    match kind {
        CredentialKind::GithubApp => Some(Capability::ForgeGithubApp),
        CredentialKind::AnthropicApiKey
        | CredentialKind::ClaudeSubscriptionToken
        | CredentialKind::GithubPat
        | CredentialKind::ForgejoPat
        | CredentialKind::KimiMembershipKey
        | CredentialKind::KimiPlatformKey
        | CredentialKind::CodexApiKey => None,
    }
}

fn agent_kinds(agent: &str) -> &'static [CredentialKind] {
    match agent {
        "claude" => &[
            CredentialKind::AnthropicApiKey,
            CredentialKind::ClaudeSubscriptionToken,
        ],
        "codex" => &[CredentialKind::CodexApiKey],
        "kimi" => &[
            CredentialKind::KimiMembershipKey,
            CredentialKind::KimiPlatformKey,
        ],
        _ => &[],
    }
}

/// The order in which an agent's interchangeable kinds are tried, first preferred.
///
/// The kinds [`agent_kinds`] lists for one agent are alternatives: any one usable credential
/// satisfies the job. Flat-rate subscription kinds come before metered API kinds, so paid API
/// credit is spent only when every subscription is out. Changing the preference is a change to
/// this list alone.
const AGENT_KIND_PREFERENCE: [CredentialKind; 5] = [
    CredentialKind::ClaudeSubscriptionToken,
    CredentialKind::AnthropicApiKey,
    CredentialKind::KimiMembershipKey,
    CredentialKind::KimiPlatformKey,
    CredentialKind::CodexApiKey,
];

fn preference_rank(kind: CredentialKind) -> usize {
    AGENT_KIND_PREFERENCE
        .iter()
        .position(|preferred| *preferred == kind)
        .unwrap_or(AGENT_KIND_PREFERENCE.len())
}

/// What a user sees of a stored credential. It holds no secret material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialSummary {
    /// Row id.
    pub id: i64,
    /// What the credential authenticates against.
    pub kind: CredentialKind,
    /// Storage shape.
    pub shape: CredentialShape,
    /// Short stable identifier of the value.
    pub fingerprint: String,
    /// Account name the credential belongs to, when known.
    pub login: Option<String>,
    /// Expiry in milliseconds since the Unix epoch, when known.
    pub expires_at_ms: Option<i64>,
    /// The normalised host the credential is stored for.
    pub host: String,
    /// The User-chosen label; `default` for a forge kind and for a put that named none.
    pub label: String,
    /// Selection order within the pool, lower first (ADR-0086).
    pub priority: i16,
}

/// Why a store operation failed. Messages are fixed text.
#[derive(Debug)]
pub enum StoreError {
    /// The value failed validation.
    Invalid(CredentialError),
    /// The expiry lies outside `0..=MAX_EXPIRY_MS`.
    InvalidExpiry,
    /// No such credential, or it belongs to another user.
    NotFound,
    /// Sealing or opening failed.
    Seal(SealError),
    /// The user already holds the most credentials allowed.
    TooMany,
    /// No running job holds this lease. Wrong box, wrong attempt, a job that is not `RUNNING`,
    /// an expired lease and an unknown job all give this.
    LeaseDenied,
    /// The job owner stored no GitHub credential.
    NoGithub,
    /// The job repository host is not in the host table, lost its grant, or the owner stored no
    /// credential for it. One fixed error covers every cause (ADR-0068, ADR-0033).
    NoHostCredential,
    /// The job owner stored no credential of a kind the job agent accepts.
    NoAgentCredential,
    /// A credential the job needs is past its expiry.
    Expired,
    /// The owner lacks the capability the credential kind needs.
    CapabilityDenied,
    /// The GitHub App token could not be minted. One fixed error covers every cause.
    MintFailed,
    /// The Job already holds [`MAX_APP_MINTS_PER_JOB`] mint attempts (ADR-0058, SEC-011).
    /// Terminal.
    MintCapReached,
    /// The User started [`MAX_APP_MINTS_PER_USER_PER_MINUTE`] mint attempts in the last minute,
    /// of every scope (ADR-0058, SEC-003). Retryable: it has its own fixed message.
    MintRateLimited,
    /// The owner has no Job whose repository a verify mint can be scoped to.
    NoJobRepo,
    /// The credential was deleted and kept as a tombstone because it has mint history. A
    /// `put` cannot replace it (ADR-0058, SEC-022).
    Tombstoned,
    /// The installation is not on the operator allowlist, or GitHub reports it suspended, owned
    /// by another App or installed on another account (ADR-0058, SEC-001, SEC-013).
    InstallationDenied,
    /// The Job repository is outside the operator allowlist or its owner is not the configured
    /// account (ADR-0058, SEC-002, SEC-009, SEC-014).
    RepoDenied,
    /// The host argument is outside the host grammar, or a kind that needs a host got none.
    HostInvalid(HostError),
    /// The host is not in `git_hosts`.
    HostUnknown,
    /// The credential kind does not belong to the kind of this host.
    HostKindMismatch,
    /// The User's pool of this kind already holds the most live Credentials allowed
    /// (ADR-0086, `MAX_POOL_SIZE`).
    PoolFull,
    /// A forge kind was given a label other than `default`. Forge kinds keep one Credential
    /// per host (ADR-0086).
    ForgeLabel,
    /// No live member of the pool is usable at selection time (ADR-0086).
    ///
    /// `earliest_reset_ms` is the earliest instant, in milliseconds since the Unix epoch, at
    /// which a member becomes usable. It counts only members that are neither disabled,
    /// expired nor held by an `exhausted` window with no `reset_at`, and is `None` when no
    /// such member exists.
    NoUsable {
        /// The agent kind whose pool has no usable member.
        kind: CredentialKind,
        /// Earliest usable instant across the pool, when one is known.
        earliest_reset_ms: Option<i64>,
    },
    /// The database failed.
    Db(sqlx::Error),
}

/// `INVALID_ARGUMENT` message: the credential kind does not belong to the host.
pub const ERR_HOST_KIND_MISMATCH: &str = "credential kind does not fit the host";

/// `RESOURCE_EXHAUSTED` message: the pool of this kind holds `MAX_POOL_SIZE` live Credentials.
pub const ERR_POOL_FULL: &str = "credential pool is full (8 per kind)";

const _: () = assert!(
    MAX_POOL_SIZE == 8,
    "ERR_POOL_FULL names MAX_POOL_SIZE; change both together"
);

/// `INVALID_ARGUMENT` message: a forge kind takes only the `default` label.
pub const ERR_FORGE_LABEL: &str = "forge credentials take only the default label";

/// `FAILED_PRECONDITION` message: no member of the pool is usable (ADR-0086).
pub const ERR_NO_USABLE: &str = "no usable credential";

/// The label a Credential gets when the put names none, and the only label of a forge kind.
pub const DEFAULT_LABEL: &str = "default";

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(e) => e.fmt(f),
            Self::InvalidExpiry => f.write_str("invalid expiry"),
            Self::NotFound => f.write_str("credential not found"),
            Self::TooMany => f.write_str("too many credentials"),
            Self::LeaseDenied => f.write_str(fleet_proto::ERR_LEASE_MISMATCH),
            Self::NoGithub => f.write_str("no github credential"),
            Self::NoHostCredential => f.write_str(fleet_proto::PRECONDITION_HOST_NO_CREDENTIAL),
            Self::NoAgentCredential => f.write_str("no agent credential"),
            Self::Expired => f.write_str("credential expired"),
            Self::CapabilityDenied => f.write_str(ERR_CAPABILITY_NOT_GRANTED),
            Self::MintFailed => f.write_str(fleet_proto::PRECONDITION_APP_MINT),
            Self::MintCapReached => f.write_str(fleet_proto::PRECONDITION_APP_MINT_CAP),
            Self::MintRateLimited => f.write_str(fleet_proto::PRECONDITION_APP_MINT_RATE),
            Self::NoJobRepo => f.write_str(fleet_proto::PRECONDITION_NO_VERIFY_REPO),
            Self::Tombstoned => f.write_str(fleet_proto::PRECONDITION_CREDENTIAL_TOMBSTONED),
            Self::InstallationDenied => f.write_str(fleet_proto::PRECONDITION_APP_INSTALLATION),
            Self::RepoDenied => f.write_str(fleet_proto::PRECONDITION_APP_REPO),
            Self::HostInvalid(e) => f.write_str(e.as_str()),
            Self::HostUnknown => f.write_str(fleet_proto::PRECONDITION_HOST_UNKNOWN),
            Self::HostKindMismatch => f.write_str(ERR_HOST_KIND_MISMATCH),
            Self::PoolFull => f.write_str(ERR_POOL_FULL),
            Self::ForgeLabel => f.write_str(ERR_FORGE_LABEL),
            Self::NoUsable { .. } => f.write_str(ERR_NO_USABLE),
            Self::Seal(e) => e.fmt(f),
            Self::Db(_) => f.write_str("credential store database error"),
        }
    }
}

impl StoreError {
    /// The gRPC status code the credential RPCs answer with for this error.
    #[must_use]
    pub const fn code(&self) -> tonic::Code {
        match self {
            Self::Invalid(_)
            | Self::InvalidExpiry
            | Self::HostInvalid(_)
            | Self::HostKindMismatch
            | Self::ForgeLabel => tonic::Code::InvalidArgument,
            Self::NotFound => tonic::Code::NotFound,
            Self::TooMany | Self::PoolFull => tonic::Code::ResourceExhausted,
            Self::LeaseDenied | Self::CapabilityDenied => tonic::Code::PermissionDenied,
            Self::NoGithub
            | Self::NoHostCredential
            | Self::NoAgentCredential
            | Self::Expired
            | Self::MintFailed
            | Self::MintCapReached
            | Self::MintRateLimited
            | Self::NoJobRepo
            | Self::Tombstoned
            | Self::InstallationDenied
            | Self::RepoDenied
            | Self::HostUnknown
            | Self::NoUsable { .. } => tonic::Code::FailedPrecondition,
            Self::Seal(_) => tonic::Code::Internal,
            Self::Db(_) => tonic::Code::Unavailable,
        }
    }

    /// The outcome and reason a failed mint writes to its audit row.
    ///
    /// An installation that fails the binding is `denied`. Every other error is `failed`.
    #[must_use]
    pub const fn audit(&self) -> (&'static str, &'static str) {
        match self {
            Self::InstallationDenied => ("denied", REASON_INSTALLATION_BINDING),
            _ => ("failed", REASON_MINT_FAILED),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<sqlx::Error> for StoreError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

impl From<SealError> for StoreError {
    fn from(e: SealError) -> Self {
        Self::Seal(e)
    }
}

impl From<CredentialError> for StoreError {
    fn from(e: CredentialError) -> Self {
        Self::Invalid(e)
    }
}

/// Stores sealed credentials per user.
#[derive(Clone)]
pub struct CredentialStore {
    pool: PgPool,
    sealer: Arc<dyn Sealer>,
    limit: usize,
    pool_cap: usize,
    gate: fn(CredentialKind) -> Option<Capability>,
    app: Option<Arc<AppLane>>,
    policy: MintPolicy,
    file_repos: bool,
    clock: Arc<dyn Clock>,
    streak_cap: u32,
    max_requeues: i16,
    max_wait: Duration,
}

impl fmt::Debug for CredentialStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CredentialStore(..)")
    }
}

fn parse_host(host: &str) -> Result<Option<HostName>, StoreError> {
    if host.is_empty() {
        return Ok(None);
    }
    HostName::normalise(host)
        .map(Some)
        .map_err(StoreError::HostInvalid)
}

fn host_for_kind(kind: CredentialKind, host: Option<HostName>) -> Result<String, StoreError> {
    match host {
        None if kind.needs_host() => Err(StoreError::HostInvalid(HostError::Empty)),
        None => Ok(GITHUB_HOST.to_owned()),
        Some(name) if !kind.needs_host() && name.as_str() != GITHUB_HOST => {
            Err(StoreError::HostKindMismatch)
        }
        Some(name) => Ok(name.as_str().to_owned()),
    }
}

/// Resolves the host argument of a credential call to the normalised host the row is keyed by.
///
/// An empty host means `github.com` for every kind except `forgejo_pat`, which must name its
/// host. A supplied host is normalised with [`HostName::normalise`], and a kind other than
/// `forgejo_pat` accepts only `github.com`. This does not read `git_hosts`.
///
/// # Errors
///
/// Returns [`StoreError::HostInvalid`] for a host outside the grammar or a missing host on a
/// `forgejo_pat`, and [`StoreError::HostKindMismatch`] for another host on a kind that belongs
/// to `github.com`.
pub fn credential_host(kind: CredentialKind, host: &str) -> Result<String, StoreError> {
    host_for_kind(kind, parse_host(host)?)
}

async fn require_host(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    kind: CredentialKind,
    host: &str,
) -> Result<(), StoreError> {
    let stored: Option<String> = sqlx::query_scalar(HOST_KIND_FOR_SHARE)
        .bind(host)
        .fetch_optional(&mut **tx)
        .await?;
    match stored {
        None => Err(StoreError::HostUnknown),
        Some(found) if found == kind.host_kind().as_str() => Ok(()),
        Some(_) => Err(StoreError::HostKindMismatch),
    }
}

/// Inserts the `credential_pools` row of `user_id` and `kind` if missing and locks it `FOR UPDATE`.
///
/// Every pool path takes its locks in one order (ADR-0086), so two of them never wait on each
/// other in a cycle:
///
/// 1. the `jobs` row, `FOR SHARE` on a path that reads a lease and `FOR UPDATE` on the
///    `ReportJob` path that records limits and requeues;
/// 2. `credential_pools` rows `FOR UPDATE`, in ascending kind wire-name order;
/// 3. `user_capabilities` rows `FOR SHARE`;
/// 4. `git_hosts` rows `FOR SHARE`;
/// 5. the per-user advisory lock;
/// 6. `credentials` rows, the `github_app` and `forgejo_pat` rows included.
///
/// A path skips the steps it does not need and never goes back to an earlier one.
/// `put_labelled`, `delete_for_host`, `record_limits`, `enable`, `select_for_job`,
/// `release_for_job` and the [`LimitReport`] hook follow it. Unlocked reads may come anywhere;
/// a member set read before step 2 is never trusted for selection.
async fn lock_pool(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: i64,
    kind: CredentialKind,
) -> Result<(), StoreError> {
    sqlx::query(ENSURE_POOL)
        .bind(user_id)
        .bind(kind.wire_name())
        .execute(&mut **tx)
        .await?;
    sqlx::query(LOCK_POOL)
        .bind(user_id)
        .bind(kind.wire_name())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn summaries(rows: &[sqlx::postgres::PgRow]) -> Result<Vec<CredentialSummary>, StoreError> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let kind: String = row.try_get("kind")?;
        let shape: String = row.try_get("shape")?;
        out.push(CredentialSummary {
            id: row.try_get("id")?,
            kind: kind_of(&kind)?,
            shape: shape_of(&shape),
            fingerprint: row.try_get("fingerprint")?,
            login: row.try_get("login")?,
            expires_at_ms: row.try_get("expires_ms")?,
            host: row.try_get("host")?,
            label: row.try_get("label")?,
            priority: row.try_get("priority")?,
        });
    }
    Ok(out)
}

impl CredentialStore {
    async fn releasable(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        user_id: i64,
        wanted: &[&'static str],
    ) -> Result<Vec<(i64, CredentialKind, bool)>, StoreError> {
        let rows = sqlx::query(SELECT_RELEASABLE)
            .bind(user_id)
            .bind(wanted)
            .fetch_all(&mut **tx)
            .await?;
        let mut found = Vec::with_capacity(rows.len());
        for row in &rows {
            let name: String = row.try_get("kind")?;
            let expired: bool = row.try_get("expired")?;
            found.push((row.try_get::<i64, _>("id")?, kind_of(&name)?, expired));
        }
        Ok(found)
    }
}

fn kind_of(name: &str) -> Result<CredentialKind, StoreError> {
    CredentialKind::from_wire_name(name).ok_or(StoreError::Seal(SealError::Open))
}

fn shape_of(name: &str) -> CredentialShape {
    if name == CredentialShape::StaticSecret.wire_name() {
        CredentialShape::StaticSecret
    } else {
        CredentialShape::RefreshingFile
    }
}

impl CredentialStore {
    /// Builds a store over `pool` that seals with `sealer`.
    pub fn new(pool: PgPool, sealer: Arc<dyn Sealer>) -> Self {
        Self::with_limit(pool, sealer, MAX_CREDENTIALS_PER_USER)
    }

    /// Builds a store that holds at most `limit` credentials per user.
    pub fn with_limit(pool: PgPool, sealer: Arc<dyn Sealer>, limit: usize) -> Self {
        Self {
            pool,
            sealer,
            limit,
            pool_cap: MAX_POOL_SIZE,
            gate: required_capability,
            app: None,
            policy: MintPolicy::default(),
            file_repos: false,
            clock: Arc::new(SystemClock),
            streak_cap: STREAK_SCAN_CAP,
            max_requeues: MAX_CREDENTIAL_REQUEUES,
            max_wait: MAX_EXHAUSTED_WAIT,
        }
    }

    /// The current instant of the store [`Clock`].
    pub fn now(&self) -> SystemTime {
        self.clock.now()
    }

    /// Reads `now` for manual limit writes from `clock` instead of [`SystemClock`].
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Reads back at most `cap` earlier events per cooldown hit count instead of
    /// [`STREAK_SCAN_CAP`]. A seam for tests that saturate the count with few rows.
    #[must_use]
    pub const fn with_streak_cap(mut self, cap: u32) -> Self {
        self.streak_cap = cap;
        self
    }

    /// Allows `max_requeues` credential limit requeues per Job instead of
    /// [`MAX_CREDENTIAL_REQUEUES`] and a wait of at most `max_wait` instead of
    /// [`MAX_EXHAUSTED_WAIT`]. A seam for tests that cross either cap cheaply.
    #[must_use]
    pub const fn with_requeue_caps(mut self, max_requeues: i16, max_wait: Duration) -> Self {
        self.max_requeues = max_requeues;
        self.max_wait = max_wait;
        self
    }

    /// Caps each pool at `cap` live Credentials instead of [`MAX_POOL_SIZE`]. A seam for tests
    /// that cross the cap with few rows.
    #[must_use]
    pub const fn with_pool_cap(mut self, cap: usize) -> Self {
        self.pool_cap = cap;
        self
    }

    /// Lets a Job whose repository is a local `file://` url or an absolute path release the
    /// GitHub credential with an empty host entry, which a Job on a real host never does.
    ///
    /// Off by default. A seam for a daemon that runs with its own `allow_file_repos` set: the
    /// server cannot see that flag, so the caller that builds the store passes it here.
    #[must_use]
    pub const fn with_file_repos(mut self) -> Self {
        self.file_repos = true;
        self
    }

    /// Replaces the mint limits, [`MintPolicy::default`] by default.
    ///
    /// A seam for tests, which cross a limit with a small value.
    #[must_use]
    pub const fn with_policy(mut self, policy: MintPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// The mint limits in force.
    #[must_use]
    pub const fn policy(&self) -> MintPolicy {
        self.policy
    }

    /// Attaches the GitHub App mint lane. Without it a release for a User holding a
    /// `github_app` credential fails with [`StoreError::MintFailed`], and a verify without it
    /// yields the same error, shown as `valid: false`.
    #[must_use]
    pub fn with_github_app(mut self, lane: AppLane) -> Self {
        self.app = Some(Arc::new(lane));
        self
    }

    /// Replaces the map from credential kind to the capability it needs.
    ///
    /// A seam for tests: production uses [`required_capability`].
    #[must_use]
    pub fn with_capability_gate(mut self, gate: fn(CredentialKind) -> Option<Capability>) -> Self {
        self.gate = gate;
        self
    }

    async fn require_capability(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        user_id: i64,
        kind: CredentialKind,
    ) -> Result<(), StoreError> {
        let Some(capability) = (self.gate)(kind) else {
            return Ok(());
        };
        let held = sqlx::query(READ_CAPABILITY)
            .bind(user_id)
            .bind(capability.as_str())
            .fetch_optional(&mut **tx)
            .await?;
        held.map(|_| ()).ok_or(StoreError::CapabilityDenied)
    }

    /// Validates, seals and stores `value`, replacing the user's credential of the same kind.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] for a rejected value, [`StoreError::InvalidExpiry`] for an
    /// expiry outside `0..=MAX_EXPIRY_MS`, [`StoreError::TooMany`] when a new kind would pass
    /// the per-user cap, [`StoreError::CapabilityDenied`] when the kind needs a capability the
    /// user lacks (checked before any write), [`StoreError::Seal`] when sealing fails and
    /// [`StoreError::Tombstoned`] when the user's credential of this kind was deleted and kept
    /// as a tombstone, and [`StoreError::Db`] for a database failure.
    pub async fn put(
        &self,
        user_id: i64,
        kind: CredentialKind,
        shape: CredentialShape,
        value: Secret,
        login: Option<String>,
        expires_at_ms: Option<i64>,
    ) -> Result<CredentialSummary, StoreError> {
        self.put_for_host(user_id, "", kind, shape, value, login, expires_at_ms)
            .await
    }

    /// Validates, seals and stores `value` for `host`, replacing the user's credential of the
    /// same kind and host (ADR-0068).
    ///
    /// The row is keyed by `(user, kind, host, label)` with the label `default`; see
    /// [`CredentialStore::put_labelled`] for the pool rules. `host` goes through
    /// [`credential_host`], then the row of `git_hosts` is read under `FOR SHARE` in the same transaction: the host must
    /// exist and its kind must be [`CredentialKind::host_kind`]. One `credential_audit` row
    /// with outcome `stored` is written in the same transaction.
    ///
    /// # Errors
    ///
    /// Every error of [`CredentialStore::put`], plus [`StoreError::HostInvalid`],
    /// [`StoreError::HostKindMismatch`] and [`StoreError::HostUnknown`]. A refused host writes
    /// nothing.
    #[expect(
        clippy::too_many_arguments,
        reason = "the credential, its host and the owner are separate inputs of one write"
    )]
    pub async fn put_for_host(
        &self,
        user_id: i64,
        host: &str,
        kind: CredentialKind,
        shape: CredentialShape,
        value: Secret,
        login: Option<String>,
        expires_at_ms: Option<i64>,
    ) -> Result<CredentialSummary, StoreError> {
        self.put_labelled(
            user_id,
            host,
            kind,
            None,
            shape,
            value,
            login,
            expires_at_ms,
        )
        .await
    }

    /// Validates, seals and stores `value` under `label` in the User's pool of `kind`
    /// (ADR-0086).
    ///
    /// `None` is the label `default`. The row is keyed by `(user, kind, host, label)`: an
    /// existing label is replaced in place and keeps its id, a new label adds a member. An
    /// agent kind first inserts its `credential_pools` row if missing and locks it `FOR
    /// UPDATE`, then refuses a new member once the pool holds the cap of live members
    /// ([`MAX_POOL_SIZE`] unless [`CredentialStore::with_pool_cap`] shrank it). A forge kind
    /// takes only the `default` label, so it keeps one Credential per host. The per-User cap
    /// counts every live Credential except the row being replaced. A replace of an agent
    /// Credential clears its `disabled` windows with `source = manual`, as
    /// [`CredentialStore::enable`] does. Locks follow the order stated on `lock_pool`: pool,
    /// capability, `git_hosts`, the per-user lock, then the Credential row.
    ///
    /// # Errors
    ///
    /// Every error of [`CredentialStore::put_for_host`], plus [`StoreError::ForgeLabel`] for
    /// a forge kind with another label and [`StoreError::PoolFull`] for a new member of a
    /// full pool. A refusal writes nothing.
    #[expect(
        clippy::too_many_arguments,
        reason = "the credential, its host, its label and the owner are separate inputs of one write"
    )]
    pub async fn put_labelled(
        &self,
        user_id: i64,
        host: &str,
        kind: CredentialKind,
        label: Option<&CredentialLabel>,
        shape: CredentialShape,
        value: Secret,
        login: Option<String>,
        expires_at_ms: Option<i64>,
    ) -> Result<CredentialSummary, StoreError> {
        self.put_member(
            user_id,
            host,
            kind,
            label,
            None,
            shape,
            value,
            login,
            expires_at_ms,
        )
        .await
    }

    /// [`CredentialStore::put_labelled`] with a `priority` (ADR-0086).
    ///
    /// `Some` stores that priority on insert and on a replace. `None` stores
    /// [`DEFAULT_ROW_PRIORITY`] on insert and keeps the stored priority on a replace.
    ///
    /// # Errors
    ///
    /// Every error of [`CredentialStore::put_labelled`].
    #[expect(
        clippy::too_many_arguments,
        reason = "the credential, its host, its label, its priority and the owner are separate inputs of one write"
    )]
    pub async fn put_member(
        &self,
        user_id: i64,
        host: &str,
        kind: CredentialKind,
        label: Option<&CredentialLabel>,
        priority: Option<i16>,
        shape: CredentialShape,
        value: Secret,
        login: Option<String>,
        expires_at_ms: Option<i64>,
    ) -> Result<CredentialSummary, StoreError> {
        let label = label.map_or(DEFAULT_LABEL, CredentialLabel::as_str);
        if !kind.is_agent() && label != DEFAULT_LABEL {
            return Err(StoreError::ForgeLabel);
        }
        let host = credential_host(kind, host)?;
        let text = std::str::from_utf8(value.expose()).map_err(|_| CredentialError::Whitespace)?;
        validate(kind, shape, text)?;
        if expires_at_ms.is_some_and(|ms| !(0..=MAX_EXPIRY_MS).contains(&ms)) {
            return Err(StoreError::InvalidExpiry);
        }
        let print = fingerprint(&value);
        let mut tx = self.pool.begin().await?;
        if kind.is_agent() {
            lock_pool(&mut tx, user_id, kind).await?;
            let members: i64 = sqlx::query_scalar(COUNT_POOL_OTHERS)
                .bind(user_id)
                .bind(kind.wire_name())
                .bind(label)
                .fetch_one(&mut *tx)
                .await?;
            if usize::try_from(members).map_or(true, |n| n >= self.pool_cap) {
                return Err(StoreError::PoolFull);
            }
        }
        self.require_capability(&mut tx, user_id, kind).await?;
        require_host(&mut tx, kind, &host).await?;
        sqlx::query(LOCK_USER)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        let others: i64 = sqlx::query_scalar(COUNT_OTHERS)
            .bind(user_id)
            .bind(kind.wire_name())
            .bind(&host)
            .bind(label)
            .fetch_one(&mut *tx)
            .await?;
        if usize::try_from(others).map_or(true, |n| n >= self.limit) {
            return Err(StoreError::TooMany);
        }
        let (id, priority): (i64, i16) = sqlx::query_as(UPSERT)
            .bind(user_id)
            .bind(kind.wire_name())
            .bind(shape.wire_name())
            .bind(&print)
            .bind(&login)
            .bind(expires_at_ms)
            .bind(&host)
            .bind(label)
            .bind(priority.unwrap_or(DEFAULT_ROW_PRIORITY))
            .bind(priority)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::Tombstoned)?;
        if kind.is_agent() {
            limits::clear_disabled(&mut tx, id, self.clock.now_ms()).await?;
        }
        let aad = Aad::new(&user_id.to_string(), &id.to_string(), kind);
        let sealed = self.sealer.seal(&aad, value.expose())?;
        sqlx::query(STORE_SEALED)
            .bind(&sealed.ciphertext)
            .bind(&sealed.key_id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(INSERT_AUDIT)
            .bind(user_id)
            .bind(&host)
            .bind(kind.wire_name())
            .bind("put")
            .bind("stored")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(CredentialSummary {
            id,
            kind,
            shape,
            fingerprint: print,
            login,
            expires_at_ms,
            host,
            label: label.to_owned(),
            priority,
        })
    }

    /// Vets a `github_app` installation id before [`CredentialStore::put`] saves it (ADR-0058,
    /// SEC-001, SEC-013, SEC-014).
    ///
    /// The capability check comes first, so a user without the capability sees that refusal and
    /// learns nothing about the allowlist. The id must be on the operator allowlist, and
    /// `GET /app/installations/{id}` must report that id, the configured App id, no suspension
    /// and the configured account. A store without the App lane has no allowlist and no mint, so
    /// it accepts the id and no token can ever be minted for it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::CapabilityDenied`] when the user lacks the capability,
    /// [`StoreError::InstallationDenied`] when the id is not a `u64`, is not allowed or fails the
    /// binding, [`StoreError::MintFailed`] when the installation lookup cannot answer or the
    /// App JWT cannot be signed, and [`StoreError::Db`] for a database failure.
    pub async fn vet_installation(
        &self,
        user_id: i64,
        installation: &Secret,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        self.require_capability(&mut tx, user_id, CredentialKind::GithubApp)
            .await?;
        tx.rollback().await?;
        let Some(lane) = self.app.clone() else {
            return Ok(());
        };
        let id = std::str::from_utf8(installation.expose())
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
            .ok_or(StoreError::InstallationDenied)?;
        lane.vet_installation(id).await
    }

    /// Lists the user's credentials without secret material.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Seal`] when a stored row names a kind this build does not know and
    /// [`StoreError::Db`] for a database failure.
    pub async fn list(&self, user_id: i64) -> Result<Vec<CredentialSummary>, StoreError> {
        let rows = sqlx::query(LIST)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?;
        summaries(&rows)
    }

    /// Lists the user's credentials stored for `host`, without secret material.
    ///
    /// An empty `host` lists every host. A supplied host is normalised and must be in
    /// `git_hosts`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::HostInvalid`] for a host outside the grammar,
    /// [`StoreError::HostUnknown`] for a host not in `git_hosts`, and the errors of
    /// [`CredentialStore::list`].
    pub async fn list_for_host(
        &self,
        user_id: i64,
        host: &str,
    ) -> Result<Vec<CredentialSummary>, StoreError> {
        let Some(name) = parse_host(host)? else {
            return self.list(user_id).await;
        };
        let known: Option<String> = sqlx::query_scalar(HOST_KIND)
            .bind(name.as_str())
            .fetch_optional(&self.pool)
            .await?;
        if known.is_none() {
            return Err(StoreError::HostUnknown);
        }
        let rows = sqlx::query(LIST_FOR_HOST)
            .bind(user_id)
            .bind(name.as_str())
            .fetch_all(&self.pool)
            .await?;
        summaries(&rows)
    }

    /// Deletes the user's credential. Use rows stay.
    ///
    /// An empty host is `github.com`, so a `forgejo_pat` row needs
    /// [`CredentialStore::delete_for_host`] with its host.
    ///
    /// # Errors
    ///
    /// See [`CredentialStore::delete_for_host`].
    pub async fn delete(&self, user_id: i64, credential_id: i64) -> Result<(), StoreError> {
        self.delete_for_host(user_id, credential_id, "").await
    }

    /// Deletes the user's credential, which must be stored for `host` (ADR-0068).
    ///
    /// An empty `host` means `github.com` for every kind but `forgejo_pat`, which needs its
    /// host. The host is normalised, must be in `git_hosts`, and must equal the row's host:
    /// any other host answers [`StoreError::NotFound`] and the row stays. One
    /// `credential_audit` row is written in the same transaction, with outcome `removed`, or
    /// `tombstoned` when the credential has mint history.
    ///
    /// A credential with mint history in `github_app_mint` is tombstoned instead of removed:
    /// the row stays, no read returns it and a `put` of the same kind is refused (ADR-0058,
    /// SEC-022). The history check runs under `FOR UPDATE` on the row, the lock every mint
    /// takes before it writes its first audit row. Any other credential is removed.
    ///
    /// For an agent kind the `credential_pools` row of the User and kind is inserted if missing
    /// and locked `FOR UPDATE` first, then `git_hosts` is read `FOR SHARE`, then the Credential
    /// row is locked, in the order stated on `lock_pool` (ADR-0086).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::HostInvalid`], [`StoreError::HostKindMismatch`] and
    /// [`StoreError::HostUnknown`] for a refused host, [`StoreError::NotFound`] when the id is
    /// unknown, owned by another user, already tombstoned or stored for another host, and
    /// [`StoreError::Db`] for a database failure.
    pub async fn delete_for_host(
        &self,
        user_id: i64,
        credential_id: i64,
        host: &str,
    ) -> Result<(), StoreError> {
        let parsed = parse_host(host)?;
        let mut tx = self.pool.begin().await?;
        let live_kind: Option<String> = sqlx::query_scalar(KIND_OF_LIVE)
            .bind(credential_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
        let kind = kind_of(live_kind.as_deref().ok_or(StoreError::NotFound)?)?;
        if kind.is_agent() {
            lock_pool(&mut tx, user_id, kind).await?;
        }
        let wanted = host_for_kind(kind, parsed)?;
        require_host(&mut tx, kind, &wanted).await?;
        let row = sqlx::query(LOCK_FOR_DELETE)
            .bind(credential_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::NotFound)?;
        let name: String = row.try_get("kind")?;
        let stored_host: String = row.try_get("host")?;
        if kind_of(&name)? != kind || wanted != stored_host {
            return Err(StoreError::NotFound);
        }
        let history: bool = sqlx::query_scalar(HAS_MINT_HISTORY)
            .bind(credential_id)
            .fetch_one(&mut *tx)
            .await?;
        let (statement, outcome) = if history {
            (TOMBSTONE, "tombstoned")
        } else {
            (DELETE, "removed")
        };
        sqlx::query(statement)
            .bind(credential_id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(INSERT_AUDIT)
            .bind(user_id)
            .bind(&stored_host)
            .bind(kind.wire_name())
            .bind("delete")
            .bind(outcome)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Opens the user's credential of `kind` stored for exactly `host`. No use row is written.
    ///
    /// The row is selected by `(user, kind, host)` and the label `default`, so a pool member
    /// with another label is never opened here. A credential of the same
    /// kind stored for another host is never returned, so a token reaches only the host it was
    /// stored for (ADR-0068).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::HostInvalid`] and [`StoreError::HostKindMismatch`] for a refused
    /// host, [`StoreError::NotFound`] when the user holds no live credential of this kind for
    /// this host, [`StoreError::Seal`] when the value cannot be opened and [`StoreError::Db`]
    /// for a database failure.
    pub async fn open_for_host(
        &self,
        user_id: i64,
        kind: CredentialKind,
        host: &str,
    ) -> Result<(CredentialSummary, Secret), StoreError> {
        let host = credential_host(kind, host)?;
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(SELECT_FOR_HOST)
            .bind(user_id)
            .bind(kind.wire_name())
            .bind(&host)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::NotFound)?;
        let id: i64 = row.try_get("id")?;
        let shape: String = row.try_get("shape")?;
        let ciphertext: Vec<u8> = row.try_get("ciphertext")?;
        let key_id: String = row.try_get("key_id")?;
        let aad = Aad::new(&user_id.to_string(), &id.to_string(), kind);
        let mut plain = self.sealer.open(&aad, &key_id, &ciphertext)?;
        let text = String::from_utf8(std::mem::take(&mut *plain))
            .map_err(|_| StoreError::Seal(SealError::Open))?;
        let summary = CredentialSummary {
            id,
            kind,
            shape: shape_of(&shape),
            fingerprint: row.try_get("fingerprint")?,
            login: row.try_get("login")?,
            expires_at_ms: row.try_get("expires_ms")?,
            host,
            label: row.try_get("label")?,
            priority: row.try_get("priority")?,
        };
        tx.commit().await?;
        Ok((summary, Secret::new(text)))
    }

    /// Unseals the user's credential to check it with its provider. No use row is written.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] when the id is unknown, owned by another user or
    /// tombstoned, [`StoreError::Seal`] when the value cannot be opened or the stored kind is
    /// unknown, and [`StoreError::Db`] for a database failure.
    pub async fn open_for_verify(
        &self,
        user_id: i64,
        credential_id: i64,
    ) -> Result<(CredentialKind, Secret), StoreError> {
        let mut tx = self.pool.begin().await?;
        let (kind, secret) = self.unseal(&mut tx, user_id, credential_id).await?;
        tx.commit().await?;
        Ok((kind, secret))
    }

    async fn unseal(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        user_id: i64,
        credential_id: i64,
    ) -> Result<(CredentialKind, Secret), StoreError> {
        let row = sqlx::query(SELECT_FOR_USE)
            .bind(credential_id)
            .bind(user_id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(StoreError::NotFound)?;
        let name: String = row.try_get("kind")?;
        let ciphertext: Vec<u8> = row.try_get("ciphertext")?;
        let key_id: String = row.try_get("key_id")?;
        let kind = kind_of(&name)?;
        let aad = Aad::new(&user_id.to_string(), &credential_id.to_string(), kind);
        let mut plain = self.sealer.open(&aad, &key_id, &ciphertext)?;
        let text = String::from_utf8(std::mem::take(&mut *plain))
            .map_err(|_| StoreError::Seal(SealError::Open))?;
        Ok((kind, Secret::new(text)))
    }

    /// Releases the credentials of the owner of a leased job and records each use.
    ///
    /// The lease must match on job, attempt and box, and the job must be `RUNNING` with an
    /// unexpired lease. The owner and the agent come from the job row, never from the request.
    /// The reply holds one agent credential, of the most preferred kind the agent accepts that
    /// has a usable member, plus one forge credential. One use row is written per credential,
    /// in the same transaction as the reads on the PAT path.
    ///
    /// The kinds an agent accepts form one group of alternatives. The agent credential is picked
    /// by the ADR-0086 selection for the lease `attempt` (`jobs.attempt`, which each claim raises
    /// by one) inside the release transaction, with now read from the store clock, trying the
    /// group's kinds that hold a live, unexpired member in `AGENT_KIND_PREFERENCE` order and
    /// taking the first kind with a usable member. Only that credential is picked and released.
    /// Stickiness is per group: a repeat fetch in one attempt gets the credential the attempt
    /// already picked, of whichever group kind, as long as that credential stays usable, even
    /// when a more preferred kind has since become usable. When it has become unusable the
    /// selection runs again and the attempt's pick rows of every other kind of the agent's
    /// static group are deleted, so `job_credential_pick` holds at most one agent row per attempt
    /// and group. The static group is fixed per agent (claude: `anthropic_api_key` and
    /// `claude_subscription_token`; kimi: `kimi_membership_key` and `kimi_platform_key`; codex:
    /// `codex_api_key`), so a row of a kind whose members were all removed is deleted too.
    ///
    /// When no kind of the group has a usable member the release fails with
    /// [`StoreError::NoUsable`], naming the kind with the earliest known reset across the group
    /// (or the most preferred kind when none is known), and the transaction rolls back: no pick,
    /// no use row, no secret. A group with no live, unexpired member fails earlier, with
    /// [`StoreError::NoAgentCredential`] or [`StoreError::Expired`].
    ///
    /// Locks follow the order stated on `lock_pool`: the job row, then the pool row of every
    /// accepted agent kind `FOR UPDATE` in ascending wire-name order, then capabilities, then
    /// `git_hosts`, then credential rows. The member set is read only after the pool locks, so a
    /// member committed by a concurrent add is either seen or waits for this release.
    ///
    /// The Job repository host comes from the job row and is read live from `git_hosts` under
    /// `FOR SHARE` in the same transaction, so `allow_private` and `approved_ips` in the reply
    /// are the stored values and an approve or revoke in flight waits. A host with no row, a
    /// GitHub row for any host but `github.com`, and a Forgejo host without `allow_private` whose
    /// registered repository of this owner has the epoch `verified_at` that a revoke writes, are
    /// refused with [`StoreError::NoHostCredential`] before any credential is opened. A `file://`
    /// url or absolute path has no host: it is refused the same way, unless the store was built
    /// with [`Self::with_file_repos`], which releases the GitHub credential with an empty host
    /// entry. A Forgejo
    /// host releases the owner's `forgejo_pat` stored for exactly that host and no GitHub
    /// credential; a GitHub host releases no `forgejo_pat`.
    ///
    /// The lease read takes `FOR SHARE` on the job row. A reclaim, a finish or any other write
    /// to that row waits until this transaction commits or rolls back, so the credentials are
    /// released against a lease that stays valid for the whole transaction. The lease expiring
    /// by the clock is not prevented: it is checked once, when the row is read.
    ///
    /// The forge kinds are `github_pat` and `github_app`. When the owner holds both, the App wins
    /// and the PAT is never released, even when the App path fails (ADR-0058, SEC-008). The App
    /// token is minted after the capability check and after the first transaction commits, so no
    /// row lock is held across the network call. A second transaction then re-reads the lease
    /// and the capability and writes the use rows, only after the mint succeeded. If that fails
    /// the token is revoked best effort. A failed mint step returns [`StoreError::MintFailed`]
    /// and a refusal by the allowlists or the installation binding returns
    /// [`StoreError::InstallationDenied`] or [`StoreError::RepoDenied`]. None of them writes a
    /// use row. A wrong lease never reaches the mint.
    ///
    /// Every call that reaches the mint step is a mint, the first fetch and each refresh alike
    /// (ADR-0058, SEC-004). The first transaction takes `FOR UPDATE` on the `github_app` credential
    /// row (SEC-021) and counts the Job's `attempt` rows in `github_app_mint`. The Job count must
    /// stay under [`MAX_APP_MINTS_PER_JOB`], or under the cap set with [`MintPolicy::mint_cap`].
    /// The transaction also counts the User's `attempt` rows of the last [`MINT_RATE_WINDOW_SECS`]
    /// across every Job and credential row of the User. That count must stay under
    /// [`MAX_APP_MINTS_PER_USER_PER_MINUTE`], or under the limit set with
    /// [`MintPolicy::user_rate`]. Under both limits the transaction inserts a fresh `attempt` row
    /// and commits before the mint (SEC-003, SEC-011, SEC-022). At either limit it writes a
    /// `denied` row, unless one with the same reason younger than [`DENIED_DEDUPE_SECS`] exists for
    /// the Job. It then commits and fails with [`StoreError::MintCapReached`] without a mint. After
    /// the mint the second transaction writes the `minted` row with the token expiry together with
    /// the use rows. A mint failure writes `failed`, except that an installation binding refusal
    /// writes `denied` with reason `installation binding refused`. A failed recheck writes `denied`
    /// or `failed`, the token is revoked and a `revoked` or `revoke_failed` row follows. A guard
    /// revokes the token on a task when this future is dropped between the mint and the reply.
    ///
    /// Expired credentials of an agent kind are skipped. The release fails with
    /// [`StoreError::Expired`] only when the GitHub credential is expired or when every
    /// credential of a kind the agent accepts is expired. Checks run in this order: lease,
    /// GitHub, agent, expiry.
    ///
    /// The opened plaintext moves into a [`Secret`] without a copy, and the [`Secret`] zeroes
    /// its buffer on drop. The reply built for the Box holds a plain `String` copy of each
    /// value that is not zeroed, so the server copy being zeroed does not shrink the exposure.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::LeaseDenied`] when no job matches the lease, which also happens
    /// after the mint when the recheck fails.
    /// Returns [`StoreError::NoGithub`] when the owner has no GitHub credential.
    /// Returns [`StoreError::NoHostCredential`] for the host refusals above and when the owner
    /// has no `forgejo_pat` for a Forgejo host.
    /// Returns [`StoreError::Expired`] when a needed credential is past its expiry.
    /// Returns [`StoreError::CapabilityDenied`] when the owner lacks the capability a stored
    /// kind needs, which also happens after the mint when the recheck fails.
    /// Returns [`StoreError::NoAgentCredential`] when the owner has none the agent accepts.
    /// Returns [`StoreError::NoUsable`] when no kind of the agent group has a usable member.
    /// Returns [`StoreError::NotFound`] when the credential row is gone or tombstoned after
    /// the mint.
    /// Returns [`StoreError::MintFailed`] when the App lane is absent, the installation id is
    /// malformed, the credential row is gone before the mint, or the App token cannot be
    /// minted, which covers a failed installation lookup, a signing failure and a lookup plus
    /// mint that outlasts [`MINT_BUDGET`]. A future dropped before the mint returns closes its
    /// `attempt` row as `failed` with reason `mint cancelled`; the row keeps its slot against the
    /// cap.
    /// Returns [`StoreError::MintCapReached`] when the Job already holds the cap of mint
    /// attempts, and [`StoreError::MintRateLimited`] when the User started the per-minute
    /// limit of them.
    /// Returns [`StoreError::InstallationDenied`] when the installation is not on the
    /// allowlist or its `GET /app/installations/{id}` binding fails, and
    /// [`StoreError::RepoDenied`] when the Job repository is outside the allowlist or its
    /// owner is not the configured account; both write a `denied` row and mint nothing.
    /// Returns [`StoreError::Seal`] when a value cannot be opened and [`StoreError::Db`] for a
    /// database failure, which includes an audit row that cannot be written before the mint.
    /// No use row is written on any error.
    pub async fn release_for_job(
        &self,
        job_id: &str,
        attempt: u32,
        box_name: &str,
    ) -> Result<JobRelease, StoreError> {
        let attempt = i32::try_from(attempt).map_err(|_| StoreError::LeaseDenied)?;
        let mut tx = self.pool.begin().await?;
        let lease = sqlx::query(SELECT_LEASE)
            .bind(job_id)
            .bind(attempt)
            .bind(box_name)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::LeaseDenied)?;
        let user_id: i64 = lease.try_get("user_id")?;
        let agent: String = lease.try_get("agent")?;
        let repo: String = lease.try_get("repo")?;
        let login_job = lease
            .try_get::<Option<String>, _>("claude_login")?
            .is_some_and(|login| !login.is_empty());
        let agent = if login_job { String::new() } else { agent };
        let group = agent_kinds(&agent);
        let mut pools = group.to_vec();
        pools.sort_by_key(|kind| kind.wire_name());
        for kind in pools {
            lock_pool(&mut tx, user_id, kind).await?;
        }
        let target = job_target(&repo);
        let forgejo = Self::forgejo_target(&mut tx, target.as_ref()).await?;
        let wanted = wanted_kinds(&agent);
        let mut found = Self::releasable(&mut tx, user_id, &wanted).await?;
        if forgejo {
            found.retain(|(_, kind, _)| !kind.is_forge());
        }
        for (_, kind, _) in &found {
            self.require_capability(&mut tx, user_id, *kind).await?;
        }
        if forgejo {
            self.require_capability(&mut tx, user_id, CredentialKind::ForgejoPat)
                .await?;
        }
        let host = self
            .host_for(&mut tx, user_id, &repo, target.as_ref())
            .await?;
        if (host.kind == HostKind::Forgejo) != forgejo {
            return Err(StoreError::NoHostCredential);
        }
        if forgejo {
            let target = target.ok_or(StoreError::NoHostCredential)?;
            return self
                .release_forgejo(
                    tx,
                    (job_id, attempt, group, login_job),
                    user_id,
                    found,
                    host,
                    &target,
                )
                .await;
        }
        let forge = select_github_lane(&mut found, login_job)?;
        if !login_job {
            self.pick_agents(&mut tx, user_id, job_id, attempt, group, &mut found)
                .await?;
        }
        let lane = self.app_lane(&mut tx, user_id, forge, &found).await?;
        let mut released = Vec::with_capacity(found.len());
        let mut ids = Vec::with_capacity(found.len());
        for (id, _, _) in found {
            let (kind, value) = self.unseal(&mut tx, user_id, id).await?;
            ids.push(id);
            released.push(plain_release(kind, value));
        }
        let Some(app) = lane else {
            record_uses(&mut tx, &ids, job_id).await?;
            tx.commit().await?;
            return Ok(JobRelease {
                credentials: released,
                host,
            });
        };
        let credentials = self
            .mint_released(
                tx,
                &Release {
                    job_id,
                    attempt,
                    box_name,
                    user_id,
                    repo: &repo,
                },
                app,
                released,
                ids,
            )
            .await?;
        Ok(JobRelease { credentials, host })
    }

    async fn forgejo_target(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        target: Option<&JobTarget>,
    ) -> Result<bool, StoreError> {
        let Some(target) = target else {
            return Ok(false);
        };
        let stored: Option<String> = sqlx::query_scalar(HOST_KIND)
            .bind(&target.host)
            .fetch_optional(&mut **tx)
            .await?;
        Ok(stored.as_deref().and_then(HostKind::from_stored) == Some(HostKind::Forgejo))
    }

    async fn app_lane(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        user_id: i64,
        forge: CredentialKind,
        found: &[(i64, CredentialKind, bool)],
    ) -> Result<Option<AppCredential>, StoreError> {
        if forge != CredentialKind::GithubApp {
            return Ok(None);
        }
        let lane = self.app.clone().ok_or(StoreError::MintFailed)?;
        let app_id = found
            .iter()
            .find(|(_, kind, _)| *kind == CredentialKind::GithubApp)
            .map(|(id, _, _)| *id)
            .ok_or(StoreError::MintFailed)?;
        sqlx::query(LOCK_CREDENTIAL)
            .bind(app_id)
            .bind(user_id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(StoreError::MintFailed)?;
        Ok(Some(AppCredential { lane, id: app_id }))
    }

    async fn host_for(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        user_id: i64,
        repo: &str,
        target: Option<&JobTarget>,
    ) -> Result<ReleasedHost, StoreError> {
        match target {
            Some(target) => Self::job_host(tx, user_id, target).await,
            None if self.file_repos && is_file_repo(repo) => Ok(hostless_host()),
            None => Err(StoreError::NoHostCredential),
        }
    }

    async fn job_host(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        user_id: i64,
        target: &JobTarget,
    ) -> Result<ReleasedHost, StoreError> {
        let row = sqlx::query(SELECT_JOB_HOST)
            .bind(&target.host)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(StoreError::NoHostCredential)?;
        let stored: String = row.try_get("kind")?;
        let kind = HostKind::from_stored(&stored).ok_or(StoreError::NoHostCredential)?;
        let allow_private: bool = row.try_get("allow_private")?;
        let approved_ips: Vec<String> = row.try_get("approved_ips")?;
        match kind {
            HostKind::Github if target.host != GITHUB_HOST => {
                return Err(StoreError::NoHostCredential);
            }
            HostKind::Forgejo if !allow_private => {
                let revoked: bool = sqlx::query_scalar(REPO_REVOKED)
                    .bind(user_id)
                    .bind(&target.host)
                    .bind(&target.path)
                    .fetch_one(&mut **tx)
                    .await?;
                if revoked {
                    return Err(StoreError::NoHostCredential);
                }
            }
            HostKind::Github | HostKind::Forgejo => {}
        }
        Ok(ReleasedHost {
            host: target.host.clone(),
            kind,
            allow_private,
            approved_ips,
            forgejo: None,
        })
    }

    async fn release_forgejo(
        &self,
        mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
        (job_id, attempt, group, login_job): (&str, i32, &[CredentialKind], bool),
        user_id: i64,
        mut found: Vec<(i64, CredentialKind, bool)>,
        mut host: ReleasedHost,
        target: &JobTarget,
    ) -> Result<JobRelease, StoreError> {
        let pat = sqlx::query(SELECT_HOST_PAT)
            .bind(user_id)
            .bind(&target.host)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::NoHostCredential)?;
        let pat_id: i64 = pat.try_get("id")?;
        let pat_expired: bool = pat.try_get("expired")?;
        if !login_job && found.is_empty() {
            return Err(StoreError::NoAgentCredential);
        }
        found.retain(|(_, _, expired)| !*expired);
        if pat_expired || (!login_job && found.is_empty()) {
            return Err(StoreError::Expired);
        }
        if !login_job {
            self.pick_agents(&mut tx, user_id, job_id, attempt, group, &mut found)
                .await?;
        }
        let mut released = Vec::with_capacity(found.len());
        let mut ids = Vec::with_capacity(found.len() + 1);
        for (id, _, _) in found {
            let (kind, value) = self.unseal(&mut tx, user_id, id).await?;
            ids.push(id);
            released.push(plain_release(kind, value));
        }
        let (kind, value) = self.unseal(&mut tx, user_id, pat_id).await?;
        ids.push(pat_id);
        host.forgejo = Some(plain_release(kind, value));
        record_uses(&mut tx, &ids, job_id).await?;
        tx.commit().await?;
        Ok(JobRelease {
            credentials: released,
            host,
        })
    }

    async fn mint_released(
        &self,
        tx: sqlx::Transaction<'_, sqlx::Postgres>,
        release: &Release<'_>,
        app: AppCredential,
        mut released: Vec<ReleasedCredential>,
        ids: Vec<i64>,
    ) -> Result<Vec<ReleasedCredential>, StoreError> {
        let Release {
            job_id,
            attempt,
            box_name,
            user_id,
            repo,
        } = *release;
        let AppCredential { lane, id: app_id } = app;
        let installation = released
            .iter()
            .find(|c| c.kind == CredentialKind::GithubApp)
            .and_then(|c| std::str::from_utf8(c.value.expose()).ok())
            .and_then(|text| text.parse::<u64>().ok())
            .ok_or(StoreError::MintFailed)?;
        let record = MintRecord {
            credential_id: app_id,
            job_id: Some(job_id.to_owned()),
            repo: audit_repo(repo),
            installation: installation.to_string(),
            scope: MintScope::Job,
        };
        let MintedToken {
            mut guard,
            attempt_id,
            expires_at,
        } = self
            .admit_and_mint(
                tx,
                &record,
                &lane,
                user_id,
                installation,
                repo,
                Box::pin(lane.mint(&released, repo)),
            )
            .await?;
        let rechecked = self
            .record_after_mint(
                job_id,
                attempt,
                box_name,
                user_id,
                &ids,
                &Minted {
                    record: &record,
                    attempt_id: &attempt_id,
                    expires_at,
                },
            )
            .await;
        if let Err(err) = rechecked {
            let (outcome, reason) = match err {
                StoreError::LeaseDenied => ("denied", REASON_LEASE),
                StoreError::CapabilityDenied => ("denied", REASON_CAPABILITY),
                StoreError::NotFound => ("denied", REASON_CREDENTIAL),
                _ => ("failed", REASON_OUTCOME),
            };
            record
                .outcome_pooled(&self.pool, &attempt_id, outcome, Some(reason))
                .await;
            guard.revoke().await;
            return Err(err);
        }
        let token = guard.disarm().ok_or(StoreError::MintFailed)?;
        for credential in &mut released {
            if credential.kind == CredentialKind::GithubApp {
                credential.value = Secret::new(token.expose().to_owned());
                credential.expires_at_ms = token.expires_at().checked_mul(1000);
                credential.git_identity = Some(lane.identity.clone());
            }
        }
        Ok(released)
    }

    async fn record_after_mint(
        &self,
        job_id: &str,
        attempt: i32,
        box_name: &str,
        user_id: i64,
        ids: &[i64],
        minted: &Minted<'_>,
    ) -> Result<(), StoreError> {
        let Minted {
            record,
            attempt_id,
            expires_at,
        } = *minted;
        let mut tx = self.pool.begin().await?;
        sqlx::query(SELECT_LEASE)
            .bind(job_id)
            .bind(attempt)
            .bind(box_name)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::LeaseDenied)?;
        self.require_capability(&mut tx, user_id, CredentialKind::GithubApp)
            .await?;
        sqlx::query(LIVE_CREDENTIAL)
            .bind(record.credential_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::NotFound)?;
        record_uses(&mut tx, ids, job_id).await?;
        record
            .outcome(&mut tx, attempt_id, "minted", None, Some(expires_at))
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Mints one installation token for a stored `github_app` credential and drops it.
    ///
    /// The token is scoped to the repository of the user's most recent Job (ADR-0058, SEC-009).
    /// A probe takes the release gate except the per-Job cap. A short
    /// transaction checks the capability under `FOR SHARE`, takes `FOR UPDATE` on the credential
    /// row and counts the User's attempts of the last minute against the per-User rate limit. The
    /// row has scope `probe`, so it never counts toward the per-Job cap of any Job. Under
    /// that limit it writes an `attempt` row and commits, and then the mint runs: no row
    /// lock is held across the network call. A mint failure writes `failed`, except that an
    /// installation binding refusal writes `denied`. A future dropped before the mint returns
    /// writes `failed` with reason `mint cancelled`. A mint writes
    /// `minted`, and the revoke then writes `revoked` or `revoke_failed`. A guard revokes the
    /// token when this future is dropped between the mint and the revoke. The token never
    /// leaves this function. No use row is written.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::CapabilityDenied`] when the user lacks the capability,
    /// [`StoreError::NotFound`] when the credential is gone or tombstoned,
    /// [`StoreError::NoJobRepo`] when the user has no Job, [`StoreError::MintRateLimited`] when
    /// the User started the per-minute limit of attempts,
    /// [`StoreError::InstallationDenied`] when the installation is not allowed or fails the
    /// binding, [`StoreError::RepoDenied`] when the Job repository is not allowed,
    /// [`StoreError::MintFailed`] when the lane is absent, the installation id is malformed,
    /// the installation lookup or the mint fails or outlasts [`MINT_BUDGET`], or GitHub refuses
    /// the revoke, and [`StoreError::Db`] for a database failure.
    pub async fn probe_app(
        &self,
        user_id: i64,
        credential_id: i64,
        installation: &Secret,
    ) -> Result<(), StoreError> {
        let lease = self
            .probe_lease(user_id, credential_id, installation, ProbeTarget::LatestJob)
            .await?;
        if lease.finish().await {
            Ok(())
        } else {
            Err(StoreError::MintFailed)
        }
    }

    /// Mints a probe-scope installation token and hands it to the caller as a [`ProbeLease`].
    ///
    /// The gate is [`CredentialStore::probe_app`]'s: capability, credential lock, per-User
    /// rate, allowlists, the write-ahead `attempt` row and a mint outside any lock. The token is
    /// scoped to `target`. A repository target has no Job, so the audit row carries no Job id.
    /// Dropping the lease revokes the token.
    ///
    /// # Errors
    ///
    /// The errors of [`CredentialStore::probe_app`], where [`StoreError::NoJobRepo`] applies to
    /// [`ProbeTarget::LatestJob`] only.
    pub(crate) async fn probe_lease(
        &self,
        user_id: i64,
        credential_id: i64,
        installation: &Secret,
        target: ProbeTarget<'_>,
    ) -> Result<ProbeLease, StoreError> {
        let installation = std::str::from_utf8(installation.expose())
            .ok()
            .and_then(|text| text.parse::<u64>().ok())
            .ok_or(StoreError::MintFailed)?;
        let lane = self.app.clone().ok_or(StoreError::MintFailed)?;
        let mut tx = self.pool.begin().await?;
        self.require_capability(&mut tx, user_id, CredentialKind::GithubApp)
            .await?;
        sqlx::query(LOCK_CREDENTIAL)
            .bind(credential_id)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::NotFound)?;
        let (job_id, repo) = match target {
            ProbeTarget::LatestJob => {
                let (job_id, repo): (String, String) = sqlx::query_as(LATEST_JOB)
                    .bind(user_id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or(StoreError::NoJobRepo)?;
                (Some(job_id), repo)
            }
            ProbeTarget::Repo(repo) => (None, repo.to_owned()),
        };
        let record = MintRecord {
            credential_id,
            job_id,
            repo: audit_repo(&repo),
            installation: installation.to_string(),
            scope: MintScope::Probe,
        };
        let MintedToken {
            guard,
            attempt_id,
            expires_at,
        } = self
            .admit_and_mint(
                tx,
                &record,
                &lane,
                user_id,
                installation,
                &repo,
                Box::pin(lane.mint_installation(installation, &repo)),
            )
            .await?;
        let minted = async {
            let mut conn = self.pool.acquire().await?;
            record
                .outcome(&mut conn, &attempt_id, "minted", None, Some(expires_at))
                .await
        }
        .await;
        minted?;
        Ok(ProbeLease { guard })
    }

    /// Unseals the user's credential for `job_id` and records the use in the same transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] when the id is unknown, owned by another user or
    /// tombstoned, [`StoreError::Seal`] when the value cannot be opened or the stored kind is
    /// unknown, and [`StoreError::Db`] for a database failure. No use row is written then.
    pub async fn open_for_use(
        &self,
        user_id: i64,
        credential_id: i64,
        job_id: &str,
    ) -> Result<Secret, StoreError> {
        let mut tx = self.pool.begin().await?;
        let (_, secret) = self.unseal(&mut tx, user_id, credential_id).await?;
        sqlx::query(INSERT_USE)
            .bind(credential_id)
            .bind(job_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(secret)
    }
}

#[cfg(test)]
mod audit_tests {
    use super::*;

    #[test]
    fn an_installation_refusal_audits_as_denied() {
        assert_eq!(
            StoreError::InstallationDenied.audit(),
            ("denied", "installation binding refused")
        );
    }

    #[test]
    fn every_other_error_audits_as_a_failed_mint() {
        for err in [
            StoreError::MintFailed,
            StoreError::RepoDenied,
            StoreError::LeaseDenied,
            StoreError::MintCapReached,
        ] {
            assert_eq!(err.audit(), ("failed", "mint failed"), "{err}");
        }
    }
}
