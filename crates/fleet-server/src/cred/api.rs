//! The `FleetCredentials` handlers (ADR-0040, ADR-0043).
//!
//! Every call acts on the caller's own credentials. Replies and errors carry fixed text and
//! never the secret value.

use std::sync::Arc;

use fleet_core::credential::{CredentialKind, CredentialShape, Secret, validate};
use fleet_core::pool::CredentialLabel;
use fleet_proto::pool::ErrorClass;
use fleet_proto::v1::{
    CredentialInfo, CredentialPool, CredentialPoolMember, CredentialWindowState,
    DeleteCredentialReply, DeleteCredentialRequest, EnableCredentialReply, EnableCredentialRequest,
    GetJobCredentialsReply, GitIdentity, JobCredential, JobHostCredential,
    ListCredentialPoolsReply, ListCredentialsReply, PutCredentialRequest, VerifyCredentialReply,
    VerifyCredentialRequest,
};
use fleet_proto::{MAX_CREDENTIAL_VALUE_BYTES, MAX_CREDENTIALS_PER_USER};
use tonic::Status;

use super::github::{GithubApi, GithubError, GithubUser, MAX_EXPIRY_MS};
use super::limit::LimitObservation;
use super::repo_api::RepoService;
use super::store::{
    CredentialStore, CredentialSummary, DEFAULT_LABEL, LimitReport, PoolMember, ReleasedCredential,
    StoreError, WindowState, credential_host,
};

/// `INVALID_ARGUMENT` message for a label outside the `CredentialLabel` grammar. It never
/// carries the label.
pub const ERR_INVALID_LABEL: &str = "invalid credential label";

/// The priority a new Credential gets when the put names none; the `credentials.priority`
/// column default in migration 0057.
pub const DEFAULT_PRIORITY: u32 = 100;

/// The highest priority a put accepts: the largest `smallint`.
pub const MAX_PRIORITY: u32 = 32_767;

/// `INVALID_ARGUMENT` message for a priority above [`MAX_PRIORITY`]. It never carries the
/// priority.
pub const ERR_INVALID_PRIORITY: &str = "invalid credential priority";

/// The credential RPC logic over a sealed store and a GitHub seam.
#[derive(Clone)]
pub struct CredentialService {
    store: CredentialStore,
    github: Arc<dyn GithubApi>,
    repos: Option<RepoService>,
}

impl std::fmt::Debug for CredentialService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CredentialService(..)")
    }
}

fn store_status(err: &StoreError) -> Status {
    match err {
        StoreError::Seal(_) => {
            tracing::error!(%err, "credential sealing failed");
            Status::new(err.code(), "credential store error")
        }
        StoreError::Db(_) => {
            tracing::error!(%err, "credential storage failed");
            Status::new(err.code(), "storage unavailable")
        }
        StoreError::NoUsable {
            kind,
            earliest_reset_ms,
        } => {
            let detail = fleet_proto::v1::NoUsableCredential {
                kind: kind.wire_name().to_owned(),
                earliest_reset_at_ms: earliest_reset_ms.and_then(|ms| u64::try_from(ms).ok()),
            };
            Status::with_details(
                err.code(),
                err.to_string(),
                tonic_prost::prost::Message::encode_to_vec(&detail).into(),
            )
        }
        _ => Status::new(err.code(), err.to_string()),
    }
}

fn github_status(err: GithubError) -> Status {
    match err {
        GithubError::Rejected => Status::invalid_argument(fleet_proto::ERR_GITHUB_REJECTED),
        GithubError::Unavailable => Status::unavailable("github is unavailable"),
    }
}

fn info(summary: CredentialSummary) -> CredentialInfo {
    CredentialInfo {
        id: u64::try_from(summary.id).unwrap_or_default(),
        kind: summary.kind.wire_name().to_owned(),
        shape: summary.shape.wire_name().to_owned(),
        fingerprint: summary.fingerprint,
        login: summary.login,
        expires_at_ms: summary.expires_at_ms.and_then(|ms| u64::try_from(ms).ok()),
        host: summary.host,
        label: Some(summary.label),
        priority: u32::try_from(summary.priority).ok(),
    }
}

fn wire_ms(ms: i64) -> u64 {
    u64::try_from(ms).unwrap_or_default()
}

fn wire_window(state: WindowState) -> CredentialWindowState {
    CredentialWindowState {
        window: fleet_proto::pool::wire_window(state.window).into(),
        status: fleet_proto::pool::wire_status(state.status).into(),
        remaining: state.remaining.and_then(|n| u64::try_from(n).ok()),
        limit: state.limit.and_then(|n| u64::try_from(n).ok()),
        utilization_bp: state.utilization_bp.and_then(|n| u32::try_from(n).ok()),
        reset_at_ms: state.reset_at_ms.and_then(|ms| u64::try_from(ms).ok()),
        observed_at_ms: wire_ms(state.observed_at_ms),
        age_ms: wire_ms(state.age_ms),
        source: fleet_proto::pool::wire_source(state.source).into(),
        reason: fleet_proto::pool::wire_reason(state.reason).into(),
    }
}

fn wire_member(member: PoolMember) -> CredentialPoolMember {
    CredentialPoolMember {
        credential: Some(info(member.credential)),
        windows: member.windows.into_iter().map(wire_window).collect(),
    }
}

fn wire_kind(kind: CredentialKind) -> &'static str {
    if kind == CredentialKind::GithubApp {
        fleet_proto::GITHUB_INSTALLATION_TOKEN_KIND
    } else {
        kind.wire_name()
    }
}

fn wire_credential(item: &ReleasedCredential) -> Result<JobCredential, Status> {
    let value = String::from_utf8(item.value.expose().to_vec()).map_err(|_| {
        tracing::error!("released credential is not text");
        Status::internal("credential store error")
    })?;
    Ok(JobCredential {
        kind: wire_kind(item.kind).to_owned(),
        shape: item.shape.wire_name().to_owned(),
        value,
        expires_at_ms: item.expires_at_ms,
        git_identity: item.git_identity.as_ref().map(|identity| GitIdentity {
            name: identity.name().to_owned(),
            email: identity.email().to_owned(),
        }),
    })
}

fn row_id(id: u64) -> Result<i64, Status> {
    i64::try_from(id).map_err(|_| Status::not_found("credential not found"))
}

impl CredentialService {
    /// Builds the service over `store`, verifying GitHub tokens through `github`.
    pub fn new(store: CredentialStore, github: Arc<dyn GithubApi>) -> Self {
        Self {
            store,
            github,
            repos: None,
        }
    }

    /// The current instant of the credential store [`Clock`](crate::cred::clock::Clock), the
    /// receive time of a Box limit report.
    pub fn now(&self) -> std::time::SystemTime {
        self.store.now()
    }

    /// The [`ReportHook`](crate::store::ReportHook) that records the validated limit
    /// `observations` of a Box report and acts on its error `class` inside the report
    /// transaction (ADR-0086). See [`CredentialStore::report_hook`].
    #[must_use]
    pub fn report_hook(
        &self,
        observations: Vec<LimitObservation>,
        class: Option<ErrorClass>,
    ) -> LimitReport<'_> {
        self.store.report_hook(observations, class)
    }

    /// Enables the repository registry RPCs.
    #[must_use]
    pub fn with_repos(mut self, repos: RepoService) -> Self {
        self.repos = Some(repos);
        self
    }

    /// The repository registry, when enabled.
    pub fn repos(&self) -> Option<&RepoService> {
        self.repos.as_ref()
    }

    /// Validates, verifies where the kind allows it and stores a credential for `user_id`.
    ///
    /// # Errors
    ///
    /// `INVALID_ARGUMENT` for an unknown kind, an unsupported shape, an invalid value or a
    /// token GitHub refuses (a `github_app` value must be a `u64` installation id with no
    /// leading zero) or an expiry outside the allowed range, `PERMISSION_DENIED` with
    /// `ERR_CAPABILITY_NOT_GRANTED` when the kind needs a capability the user lacks (the check
    /// runs at save, under `FOR SHARE`),
    /// `RESOURCE_EXHAUSTED` past the per-user cap.
    ///
    /// `FAILED_PRECONDITION` with `PRECONDITION_APP_INSTALLATION` when a `github_app`
    /// installation id is off the operator allowlist or GitHub reports it suspended, owned by
    /// another App or installed on another account (checked after the capability, before
    /// anything is stored), and with `PRECONDITION_CREDENTIAL_TOMBSTONED` when the user's
    /// credential of this kind was deleted and kept as a tombstone.
    ///
    /// `INTERNAL` when the value cannot be sealed or a stored kind is unknown.
    ///
    /// The host follows ADR-0068. An empty host is `github.com` for every kind but
    /// `forgejo_pat`, which must name its host. `INVALID_ARGUMENT` for a host outside the host
    /// grammar or a kind stored for a host of another kind, `FAILED_PRECONDITION` with
    /// `PRECONDITION_HOST_UNKNOWN` for a host that is not in the host table.
    ///
    /// The label follows ADR-0086: none means `default`, an existing label replaces that
    /// Credential and a new one adds a pool member. `INVALID_ARGUMENT` with
    /// [`ERR_INVALID_LABEL`] for a label outside the `CredentialLabel` grammar or with the
    /// store's forge-label message for a forge kind with another label, `RESOURCE_EXHAUSTED`
    /// for a new member of a full pool. The priority is stored on insert and on a replace;
    /// none means [`DEFAULT_PRIORITY`] for a new Credential and keeps the stored one on a
    /// replace. `INVALID_ARGUMENT` with [`ERR_INVALID_PRIORITY`] above [`MAX_PRIORITY`].
    ///
    /// `UNAVAILABLE` when GitHub or storage cannot answer. Nothing is stored on any error.
    pub async fn put(
        &self,
        user_id: i64,
        request: PutCredentialRequest,
    ) -> Result<CredentialInfo, Status> {
        let kind = CredentialKind::from_wire_name(&request.kind)
            .ok_or_else(|| Status::invalid_argument("unknown credential kind"))?;
        if request.shape != CredentialShape::StaticSecret.wire_name() {
            return Err(Status::invalid_argument(
                "credential shape is not supported in v1",
            ));
        }
        if request.value.len() > MAX_CREDENTIAL_VALUE_BYTES {
            return Err(Status::invalid_argument("credential is too long"));
        }
        validate(kind, CredentialShape::StaticSecret, &request.value)
            .map_err(|fault| Status::invalid_argument(fault.to_string()))?;
        let host = credential_host(kind, &request.host).map_err(|e| store_status(&e))?;
        let label = request
            .label
            .as_deref()
            .map(CredentialLabel::new)
            .transpose()
            .map_err(|_| Status::invalid_argument(ERR_INVALID_LABEL))?;
        let priority = request
            .priority
            .map(i16::try_from)
            .transpose()
            .map_err(|_| Status::invalid_argument(ERR_INVALID_PRIORITY))?;
        let stored_label = label
            .as_ref()
            .map_or(DEFAULT_LABEL, CredentialLabel::as_str);
        let mut expires_at_ms = match request.expires_at_ms {
            Some(ms) => Some(
                i64::try_from(ms)
                    .ok()
                    .filter(|ms| (0..=MAX_EXPIRY_MS).contains(ms))
                    .ok_or_else(|| Status::invalid_argument("invalid expiry"))?,
            ),
            None => None,
        };
        let existing = self
            .store
            .list(user_id)
            .await
            .map_err(|e| store_status(&e))?;
        if existing.len() >= MAX_CREDENTIALS_PER_USER
            && existing
                .iter()
                .all(|c| c.kind != kind || c.host != host || c.label != stored_label)
        {
            return Err(Status::resource_exhausted("too many credentials"));
        }
        let value = Secret::new(request.value);
        let mut login = None;
        if kind == CredentialKind::GithubPat {
            let GithubUser {
                login: name,
                expires_at_ms: expiry,
            } = self.github.user(&value).await.map_err(github_status)?;
            login = Some(name);
            expires_at_ms = expiry;
        } else if kind == CredentialKind::GithubApp {
            expires_at_ms = None;
            self.store
                .vet_installation(user_id, &value)
                .await
                .map_err(|err| match err {
                    StoreError::MintFailed => github_status(GithubError::Unavailable),
                    other => store_status(&other),
                })?;
        }
        let summary = self
            .store
            .put_member(
                user_id,
                &host,
                kind,
                label.as_ref(),
                priority,
                CredentialShape::StaticSecret,
                value,
                login,
                expires_at_ms,
            )
            .await
            .map_err(|e| store_status(&e))?;
        Ok(info(summary))
    }

    /// Lists the credentials of `user_id`.
    ///
    /// # Errors
    ///
    /// `INTERNAL` when a stored kind is unknown, `UNAVAILABLE` when storage fails.
    pub async fn list(&self, user_id: i64) -> Result<ListCredentialsReply, Status> {
        let credentials = self
            .store
            .list(user_id)
            .await
            .map_err(|e| store_status(&e))?
            .into_iter()
            .map(info)
            .collect();
        Ok(ListCredentialsReply { credentials })
    }

    /// Lists the Pools of `user_id`: one per agent kind with a live member, in kind wire-name
    /// order, each member with its windows in window-name order (ADR-0086). `age_ms` is the
    /// store [`Clock`](super::clock::Clock) time minus `observed_at_ms`.
    ///
    /// # Errors
    ///
    /// `INTERNAL` when a stored kind or limit value is unknown, `UNAVAILABLE` when storage
    /// fails.
    pub async fn pools(&self, user_id: i64) -> Result<ListCredentialPoolsReply, Status> {
        let members = self
            .store
            .pool_members(user_id, None)
            .await
            .map_err(|e| store_status(&e))?;
        let mut pools: Vec<CredentialPool> = Vec::new();
        for member in members {
            let kind = member.credential.kind.wire_name();
            if pools.last().is_none_or(|pool| pool.kind != kind) {
                pools.push(CredentialPool {
                    kind: kind.to_owned(),
                    members: Vec::new(),
                });
            }
            if let Some(pool) = pools.last_mut() {
                pool.members.push(wire_member(member));
            }
        }
        Ok(ListCredentialPoolsReply { pools })
    }

    /// Clears every `disabled` window of an agent Credential of `user_id` and answers the
    /// member as it stands after the clear (`fleet credential enable`).
    ///
    /// # Errors
    ///
    /// `NOT_FOUND` with the fixed `credential not found` for an id that is unknown, another
    /// user's, tombstoned or a forge kind, with nothing written. `UNAVAILABLE` when storage
    /// fails.
    pub async fn enable(
        &self,
        user_id: i64,
        request: &EnableCredentialRequest,
    ) -> Result<EnableCredentialReply, Status> {
        let id = row_id(request.id)?;
        self.store
            .enable(user_id, id)
            .await
            .map_err(|e| store_status(&e))?;
        let member = self
            .store
            .pool_members(user_id, Some(id))
            .await
            .map_err(|e| store_status(&e))?
            .into_iter()
            .next()
            .ok_or_else(|| store_status(&StoreError::NotFound))?;
        Ok(EnableCredentialReply {
            member: Some(wire_member(member)),
        })
    }

    /// Deletes a credential of `user_id`. A credential with mint history is tombstoned, not
    /// removed, and cannot be replaced.
    ///
    /// # Errors
    ///
    /// `NOT_FOUND` when the id is unknown, belongs to another user, is already tombstoned or is
    /// stored for another host than `request.host`, `INVALID_ARGUMENT` for a host outside the
    /// grammar, `FAILED_PRECONDITION` for a host not in the host table, `UNAVAILABLE` when
    /// storage fails. An empty host is `github.com`, so a `forgejo_pat` is deleted with its host.
    pub async fn delete(
        &self,
        user_id: i64,
        request: &DeleteCredentialRequest,
    ) -> Result<DeleteCredentialReply, Status> {
        self.store
            .delete_for_host(user_id, row_id(request.id)?, &request.host)
            .await
            .map_err(|e| store_status(&e))?;
        Ok(DeleteCredentialReply {})
    }

    /// Releases the credentials of the owner of the job a Box holds the lease for.
    ///
    /// A released `github_app` credential carries `expires_at_ms` and the bot `GitIdentity`; a
    /// PAT carries neither.
    ///
    /// `hosts` holds exactly one entry, for the Job repository host: its name, kind,
    /// `allow_private` and `approved_ips` as stored when the reply is built, and the owner's
    /// credential for that host. On a Forgejo host that credential is the `forgejo_pat` and
    /// `credentials` holds agent credentials only; on `github.com` it repeats the forge entry of
    /// `credentials`. No credential of another host is released (ADR-0068).
    ///
    /// # Errors
    ///
    /// `PERMISSION_DENIED` with [`fleet_proto::ERR_LEASE_MISMATCH`] for any lease mismatch, and
    /// with `ERR_CAPABILITY_NOT_GRANTED` when the owner lost the capability a stored kind needs.
    ///
    /// `FAILED_PRECONDITION` with `PRECONDITION_HOST_NO_CREDENTIAL` when the Job repository host
    /// has no row, lost its private grant, or the owner holds no `forgejo_pat` for it.
    ///
    /// `FAILED_PRECONDITION` with `PRECONDITION_APP_MINT` when the App token cannot be minted,
    /// with `PRECONDITION_APP_INSTALLATION` when the installation is off the allowlist or fails
    /// the owner binding, with `PRECONDITION_APP_REPO` when the Job repository is not allowed
    /// (neither falls back to a PAT), with `PRECONDITION_APP_MINT_CAP` when the per-Job mint
    /// cap is reached (terminal), with `PRECONDITION_APP_MINT_RATE` when the per-User mint rate
    /// limit is reached (retryable; no PAT fallback), and with another
    /// message when the owner has no GitHub credential, no credential the agent accepts, or a
    /// needed credential is expired.
    ///
    /// `NOT_FOUND` when a credential row vanishes during release.
    ///
    /// `INTERNAL` when a sealed value cannot be opened, a stored kind is unknown or a value is
    /// not text.
    ///
    /// `UNAVAILABLE` when storage fails. No use row is written on error; mint attempts write
    /// `github_app_mint` audit rows.
    pub async fn job_credentials(
        &self,
        job_id: &str,
        attempt: u32,
        box_name: &str,
    ) -> Result<GetJobCredentialsReply, Status> {
        let release = self
            .store
            .release_for_job(job_id, attempt, box_name)
            .await
            .map_err(|e| store_status(&e))?;
        let host_credential = match release.host.forgejo.as_ref() {
            Some(item) => item,
            None => release
                .credentials
                .iter()
                .find(|item| item.kind.is_forge())
                .ok_or_else(|| {
                    tracing::error!("released job holds no forge credential");
                    Status::internal("credential store error")
                })?,
        };
        let hosts = vec![JobHostCredential {
            host: release.host.host.clone(),
            host_kind: release.host.kind.as_str().to_owned(),
            allow_private: release.host.allow_private,
            approved_ips: release.host.approved_ips.clone(),
            credential: Some(wire_credential(host_credential)?),
        }];
        let credentials = release
            .credentials
            .iter()
            .map(wire_credential)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(GetJobCredentialsReply { credentials, hosts })
    }

    /// Checks a stored GitHub credential against GitHub. No use row is written.
    ///
    /// A `github_pat` is checked with a user lookup. A `github_app` mints one installation
    /// token, revokes it and drops it, so the reply holds no token text: `valid` is true when
    /// the mint succeeded and the revoke was accepted, and false on any mint failure (lane
    /// absent, malformed id, GitHub refusal) and when GitHub refuses the revoke.
    ///
    /// # Errors
    ///
    /// `NOT_FOUND` for an unknown, foreign or tombstoned id, `FAILED_PRECONDITION` for a kind
    /// without a verifier and, for `github_app`, when the user has no Job to scope the mint to,
    /// with `PRECONDITION_APP_INSTALLATION` or `PRECONDITION_APP_REPO` when the installation or
    /// the repository of the user's latest Job is refused, and with
    /// `PRECONDITION_APP_MINT_RATE` when the per-User mint rate limit is reached (a probe
    /// never counts toward a Job's cap), `PERMISSION_DENIED` with `ERR_CAPABILITY_NOT_GRANTED` when
    /// a `github_app` owner lacks the capability, `INTERNAL` when a sealed value cannot be opened
    /// or a stored kind is unknown, `UNAVAILABLE` when GitHub or storage cannot answer.
    ///
    /// A `github_app` mint failure, including a failed installation lookup and a signing
    /// failure, is a reply with `valid: false`, not an error.
    pub async fn verify(
        &self,
        user_id: i64,
        request: &VerifyCredentialRequest,
    ) -> Result<VerifyCredentialReply, Status> {
        let (kind, value) = self
            .store
            .open_for_verify(user_id, row_id(request.id)?)
            .await
            .map_err(|e| store_status(&e))?;
        if kind == CredentialKind::GithubApp {
            return match self
                .store
                .probe_app(user_id, row_id(request.id)?, &value)
                .await
            {
                Ok(()) => Ok(VerifyCredentialReply {
                    valid: true,
                    login: None,
                    expires_at_ms: None,
                }),
                Err(StoreError::MintFailed) => Ok(VerifyCredentialReply {
                    valid: false,
                    login: None,
                    expires_at_ms: None,
                }),
                Err(err) => Err(store_status(&err)),
            };
        }
        if kind != CredentialKind::GithubPat {
            return Err(Status::failed_precondition(
                "this credential kind cannot be verified",
            ));
        }
        match self.github.user(&value).await {
            Ok(user) => Ok(VerifyCredentialReply {
                valid: true,
                login: Some(user.login),
                expires_at_ms: user.expires_at_ms.and_then(|ms| u64::try_from(ms).ok()),
            }),
            Err(GithubError::Rejected) => Ok(VerifyCredentialReply {
                valid: false,
                login: None,
                expires_at_ms: None,
            }),
            Err(err) => Err(github_status(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use fleet_core::credential::CredentialError;
    use tonic::Code;

    use super::super::seal::SealError;
    use super::*;

    #[test]
    fn every_store_error_keeps_its_wire_code_and_message() {
        let cases = [
            (
                StoreError::Invalid(CredentialError::Empty),
                Code::InvalidArgument,
                None,
            ),
            (
                StoreError::InvalidExpiry,
                Code::InvalidArgument,
                Some("invalid expiry"),
            ),
            (
                StoreError::NotFound,
                Code::NotFound,
                Some("credential not found"),
            ),
            (
                StoreError::TooMany,
                Code::ResourceExhausted,
                Some("too many credentials"),
            ),
            (
                StoreError::LeaseDenied,
                Code::PermissionDenied,
                Some("lease does not match"),
            ),
            (
                StoreError::NoGithub,
                Code::FailedPrecondition,
                Some("no github credential"),
            ),
            (
                StoreError::NoAgentCredential,
                Code::FailedPrecondition,
                Some("no agent credential"),
            ),
            (
                StoreError::Expired,
                Code::FailedPrecondition,
                Some("credential expired"),
            ),
            (
                StoreError::CapabilityDenied,
                Code::PermissionDenied,
                Some("credential kind needs a capability the user lacks"),
            ),
            (
                StoreError::MintFailed,
                Code::FailedPrecondition,
                Some("github app token unavailable"),
            ),
            (
                StoreError::MintCapReached,
                Code::FailedPrecondition,
                Some("github app token limit reached"),
            ),
            (
                StoreError::MintRateLimited,
                Code::FailedPrecondition,
                Some("github app token rate limited"),
            ),
            (
                StoreError::NoJobRepo,
                Code::FailedPrecondition,
                Some("no job to verify the github app against"),
            ),
            (
                StoreError::Tombstoned,
                Code::FailedPrecondition,
                Some("credential was deleted and cannot be replaced"),
            ),
            (
                StoreError::InstallationDenied,
                Code::FailedPrecondition,
                Some("github app installation is not allowed"),
            ),
            (
                StoreError::RepoDenied,
                Code::FailedPrecondition,
                Some("repository is not allowed for the github app"),
            ),
            (
                StoreError::Seal(SealError::Open),
                Code::Internal,
                Some("credential store error"),
            ),
            (
                StoreError::Db(sqlx::Error::PoolTimedOut),
                Code::Unavailable,
                Some("storage unavailable"),
            ),
        ];
        for (err, code, message) in cases {
            let status = store_status(&err);
            assert_eq!(status.code(), code, "{err}");
            assert_eq!(err.code(), code, "{err}");
            if let Some(message) = message {
                assert_eq!(status.message(), message, "{err}");
            }
        }
    }

    #[test]
    fn the_wire_priority_bounds_match_the_store_column() {
        assert_eq!(
            i16::try_from(DEFAULT_PRIORITY).ok(),
            Some(super::super::store::DEFAULT_ROW_PRIORITY)
        );
        assert_eq!(i16::try_from(MAX_PRIORITY).ok(), Some(i16::MAX));
        assert!(i16::try_from(MAX_PRIORITY + 1).is_err());
    }

    #[test]
    fn a_missing_host_credential_is_a_failed_precondition_with_the_fixed_message() {
        let err = StoreError::NoHostCredential;
        let status = store_status(&err);
        assert_eq!(status.code(), Code::FailedPrecondition);
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert_eq!(status.message(), "no credential for the job host");
    }

    #[test]
    fn host_errors_keep_their_wire_code_and_message() {
        let cases = [
            (
                StoreError::HostInvalid(fleet_core::host::HostError::Empty),
                Code::InvalidArgument,
                "host is empty",
            ),
            (
                StoreError::HostUnknown,
                Code::FailedPrecondition,
                fleet_proto::PRECONDITION_HOST_UNKNOWN,
            ),
            (
                StoreError::HostKindMismatch,
                Code::InvalidArgument,
                "credential kind does not fit the host",
            ),
        ];
        for (err, code, message) in cases {
            let status = store_status(&err);
            assert_eq!(status.code(), code, "{err}");
            assert_eq!(err.code(), code, "{err}");
            assert_eq!(status.message(), message, "{err}");
        }
    }

    #[test]
    fn a_lost_lease_answers_with_the_shared_constant() {
        let status = store_status(&StoreError::LeaseDenied);
        assert_eq!(status.message(), fleet_proto::ERR_LEASE_MISMATCH);
        assert_eq!(
            StoreError::LeaseDenied.to_string(),
            fleet_proto::ERR_LEASE_MISMATCH
        );
    }
}
