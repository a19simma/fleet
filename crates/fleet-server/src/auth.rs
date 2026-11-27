//! Bearer token and browser session check, applied once as a tower layer around the gRPC router.
//!
//! One table, [`requirement`], maps every gRPC path to the credential it needs; [`BearerAuth::check`],
//! [`BearerAuth::resolve`] and the session arm all read it. The box token and a per-Box `fbx_`
//! token (a [`BoxCaller`], ADR-0069) reach `FleetIngest` and `FleetWorker` only. The client scope
//! covers `FleetQuery`, `FleetJobs`, `FleetJudge`, `FleetProfiles`, `FleetBatches`,
//! `FleetCredentials`, `FleetRepos`, `FleetWork`, `FleetRetro`,
//! `FleetEdit`, `FleetEnvironments`, `FleetHosts`, `FleetBoxTokens`, `FleetBoxes`, `FleetAccount`
//! and `FleetLayers`. Any other path is denied.
//!
//! Some client-scope paths need a person: `DecideEdit` (ADR-0066), `ImportWork`,
//! `FleetEnvironments` (ADR-0067), `GetJobPins` (ADR-0079), `FleetBoxTokens`, `FleetLayers`
//! (ADR-0081) and `FleetAccount`. The static client token
//! acts as the `bootstrap` user and names no person, so it gets a fixed refusal there. The
//! session-only paths, `FleetSession`, `CreateDeviceCode`, `CreateApiToken`, `RevokeApiToken` and
//! `DeletePasskey`, refuse every bearer token with [`SESSION_REQUIRED`].
//!
//! The admin RPCs in [`ADMIN_RPCS`], [`HOST_ADMIN_RPCS`], [`LAYER_ADMIN_RPCS`] and
//! [`MANAGED_BOX_ADMIN_RPCS`] pass only for a caller whose `users.is_admin` is set, read on
//! every request with no cache, so a demotion bites on the next call. Everyone else, and any admin-service path outside the list, gets [`ADMIN_REQUIRED`]. A
//! bad or revoked token is `UNAUTHENTICATED` before the path is looked at.
//!
//! The resolved user rides the request as a [`Caller`] extension. `FLEET_CLIENT_TOKEN` maps to
//! the `bootstrap` user and the box token carries no user.
//!
//! A browser session is the third credential (ADR-0072), accepted only on the internal listener
//! built with [`BearerAuth::with_session_arm`]. See [`session`].
//!
//! The internal listener checks the caller's workload identity in [`client_identity`] before
//! this layer runs (ADR-0082).

pub mod client_identity;
pub mod client_verifier;
pub mod enrol_verifier;
mod session;

pub use session::{
    Authorized, BrowserSession, CSRF_HEADER, CSRF_INVALID, CSRF_REQUIRED, Metadata, Presented,
    READ_RPCS, SESSION_AND_BEARER, SESSION_HEADER, SESSION_INVALID, SESSION_NOT_FOR_SERVICE,
    SESSION_NOT_ON_LISTENER, SESSION_VALUE_LEN, WRITE_RPCS, is_read,
};

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Once;
use std::task::{Context, Poll};

use fleet_core::{BOX_TOKEN_PREFIX, Redactor, constant_time_eq};
use tonic::body::Body;
use tonic::codegen::http::{HeaderValue, Request, Response};
use tonic::transport::server::TcpConnectInfo;
use tonic::{Code, Status};
use tower::{Layer, Service};

use crate::config::{Secret, Token};
use crate::cred::Users;
use crate::cred::users::TokenOwner;

const INGEST: &str = "/fleet.v1.FleetIngest/";
const WORKER: &str = "/fleet.v1.FleetWorker/";
const ENVIRONMENTS: &str = "/fleet.v1.FleetEnvironments/";
const BOX_TOKENS: &str = "/fleet.v1.FleetBoxTokens/";
const SESSION: &str = "/fleet.v1.FleetSession/";

const GET_SESSION: &str = "/fleet.v1.FleetSession/GetSession";
const ACCOUNT: &str = "/fleet.v1.FleetAccount/";
const IDENTITY: &str = "/fleet.v1.FleetIdentity/";
const LAYERS: &str = fleet_proto::LAYERS_PATH;

/// The Job pins read, which needs a signed-in user: the shared client token names no owner.
pub const JOB_PINS: &str = "/fleet.v1.FleetJobs/GetJobPins";

const CLIENT_SERVICES: [&str; 17] = [
    "/fleet.v1.FleetQuery/",
    "/fleet.v1.FleetJobs/",
    "/fleet.v1.FleetJudge/",
    "/fleet.v1.FleetProfiles/",
    "/fleet.v1.FleetBatches/",
    "/fleet.v1.FleetCredentials/",
    "/fleet.v1.FleetRepos/",
    "/fleet.v1.FleetWork/",
    "/fleet.v1.FleetRetro/",
    "/fleet.v1.FleetEdit/",
    ENVIRONMENTS,
    "/fleet.v1.FleetHosts/",
    BOX_TOKENS,
    "/fleet.v1.FleetBoxes/",
    ACCOUNT,
    IDENTITY,
    LAYERS,
];

/// The one account RPC that enrols a new passkey: session only.
pub const CREATE_DEVICE_CODE: &str = "/fleet.v1.FleetAccount/CreateDeviceCode";

/// The account RPCs outside `FleetSession` that accept a browser session only: they mint or
/// remove a credential, so a leaked API token cannot use them to persist or lock the owner out.
pub const SESSION_ONLY_RPCS: [&str; 4] = [
    CREATE_DEVICE_CODE,
    "/fleet.v1.FleetAccount/CreateApiToken",
    "/fleet.v1.FleetAccount/RevokeApiToken",
    "/fleet.v1.FleetAccount/DeletePasskey",
];

/// The fixed `PERMISSION_DENIED` reason when a bearer token asks for a session-only RPC.
pub const SESSION_REQUIRED: &str = "a browser session is required";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks for the account
/// service.
pub const ACCOUNT_NEEDS_USER: &str = "a per-user API token or a session is required";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks to manage
/// per-Box tokens.
pub const BOX_TOKENS_NEED_USER_TOKEN: &str =
    "a per-user API token is required to manage box tokens";

const MY_BOX: &str = "/fleet.v1.FleetMyBox/";

const ASK_WORKER: &str = "/fleet.v1.FleetAskWorker/";
const BOX_LIFECYCLE: &str = "/fleet.v1.FleetBoxLifecycle/";

const ASKS: &str = "/fleet.v1.FleetAsks/";

const OWN_BOX: &str = "/fleet.v1.FleetOwnBox/";

const PUSH: &str = "/fleet.v1.FleetPush/";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks to manage push
/// subscriptions.
pub const PUSH_NEEDS_USER_TOKEN: &str =
    "a per-user API token or a session is required to manage push subscriptions";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks for the ask RPCs.
pub const ASKS_NEED_USER_TOKEN: &str = "a per-user API token or a session is required for asks";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks to manage own
/// boxes.
pub const OWN_BOX_NEEDS_USER_TOKEN: &str =
    "a per-user API token or a session is required to manage your own boxes";

const LOGINS: &str = "/fleet.v1.FleetLogins/";

const REPORT_LOGIN: &str = "/fleet.v1.FleetLogins/ReportLogin";

const SYNC_LOGINS: &str = "/fleet.v1.FleetLogins/SyncLogins";

const BOX_FACTS: &str = "/fleet.v1.FleetBoxFacts/";

const REPORT_BOX_FACTS: &str = "/fleet.v1.FleetBoxFacts/ReportBoxFacts";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks for box facts.
pub const BOX_FACTS_NEED_USER_TOKEN: &str = "a per-user API token is required to read box facts";

const BOX_LOGS: &str = "/fleet.v1.FleetBoxLogs/";

const REPORT_BOX_LOG: &str = "/fleet.v1.FleetBoxLogs/ReportBoxLog";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks for a box log.
pub const BOX_LOG_NEED_USER_TOKEN: &str = "a per-user API token is required to read box logs";

const BOX_BACKUPS: &str = "/fleet.v1.FleetBoxBackups/";

const BOX_BACKUP_WORKER: &str = "/fleet.v1.FleetBoxBackupWorker/";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks to back up or
/// restore a box.
pub const BOX_BACKUPS_NEED_USER_TOKEN: &str =
    "a per-user API token is required to back up or restore a box";

const BOX_SHELL: &str = "/fleet.v1.FleetBoxShell/";

const SERVE_SHELL: &str = "/fleet.v1.FleetBoxShell/ServeShell";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks to open a shell or
/// list shell targets.
pub const SHELL_NEEDS_USER_TOKEN: &str = "a per-user API token is required to use a box shell";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks to list logins.
pub const LOGINS_NEED_USER_TOKEN: &str = "a per-user API token is required to list your logins";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks for the
/// self-service box RPCs.
pub const MY_BOX_NEEDS_USER_TOKEN: &str = "a per-user API token is required to manage your box";

/// The one edit RPC that needs a signed-in user.
pub const DECIDE_EDIT: &str = "/fleet.v1.FleetEdit/DecideEdit";

/// The one Work RPC that writes a whole directory and needs a signed-in user, even as a dry-run.
pub const IMPORT_WORK: &str = "/fleet.v1.FleetWork/ImportWork";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks to import work.
pub const IMPORT_USER_TOKEN_REQUIRED: &str = "a per-user API token is required to import work";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks to decide an edit.
pub const USER_TOKEN_REQUIRED: &str = "a per-user API token is required to decide an edit";

/// The fixed `PERMISSION_DENIED` reason for every refusal of an admin RPC.
pub const ADMIN_REQUIRED: &str = "admin required";

/// The fixed `PERMISSION_DENIED` reason when a token's scope does not cover the path.
pub const OUT_OF_SCOPE: &str = "bearer token not valid for this service";

/// The fixed `UNAUTHENTICATED` reason for a missing, unknown or revoked bearer token.
pub const BEARER_INVALID: &str = "missing or invalid bearer token";

/// The five RPCs any caller may reach.
///
/// Three belong to `FleetCliLogin` (ADR-0098) and two to `FleetOwnBoxEnrol` (ADR-0106). The auth layer ignores every credential on these paths. Any other path
/// of those services is unknown and refused.
pub const ANONYMOUS_RPCS: [&str; 5] = [
    "/fleet.v1.FleetCliLogin/StartCliLogin",
    "/fleet.v1.FleetCliLogin/PollCliLogin",
    "/fleet.v1.FleetCliLogin/ExchangeCliLogin",
    "/fleet.v1.FleetOwnBoxEnrol/ExchangeOwnBoxCode",
    "/fleet.v1.FleetOwnBoxEnrol/RenewOwnBoxToken",
];

/// The one `FleetCliLogin` RPC that acts for a person.
pub const REVOKE_OWN_CLI_TOKEN: &str = "/fleet.v1.FleetCliLogin/RevokeOwnCliToken";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks to revoke a CLI
/// token.
pub const REVOKE_CLI_NEEDS_USER_TOKEN: &str =
    "a per-user API token or a session is required to revoke a cli token";

/// The three admin RPC paths. An admin-service path outside this list is denied to everyone.
pub const ADMIN_RPCS: [&str; 3] = [
    "/fleet.v1.FleetCapabilityAdmin/GrantCapability",
    "/fleet.v1.FleetCapabilityAdmin/RevokeCapability",
    "/fleet.v1.FleetCapabilityAdmin/ListCapabilities",
];

/// The three `FleetManagedBoxes` RPCs, all admin only (ADR-0088).
pub const MANAGED_BOX_ADMIN_RPCS: [&str; 3] = [
    "/fleet.v1.FleetManagedBoxes/CreateManagedBox",
    "/fleet.v1.FleetManagedBoxes/DeleteManagedBox",
    "/fleet.v1.FleetManagedBoxes/ListManagedBoxes",
];

/// The four `FleetHosts` RPCs that need an admin. The other `FleetHosts` RPCs need any User.
pub const HOST_ADMIN_RPCS: [&str; 4] = [
    "/fleet.v1.FleetHosts/RemoveHost",
    "/fleet.v1.FleetHosts/ApproveHostPrivate",
    "/fleet.v1.FleetHosts/RevokeHostPrivate",
    "/fleet.v1.FleetHosts/ListHostRequests",
];

/// The one `FleetLayers` RPC that needs an admin (ADR-0081). The other layer RPCs need a
/// per-user API token.
pub const LAYER_ADMIN_RPCS: [&str; 1] = [fleet_proto::SET_PLATFORM_LAYER_PATH];

/// The credential a gRPC path needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Requirement {
    /// Any caller, with or without a credential. The credential is ignored (ADR-0098).
    Anonymous,
    /// The box scope: the box token or a per-Box token.
    Box,
    /// Any client-scope credential; the static client token acts as the `bootstrap` user.
    Client,
    /// A client-scope credential that names a person; the static client token gets the reason.
    Person(&'static str),
    /// A browser session only.
    Session,
    /// An admin user.
    Admin,
    /// An admin-service path outside [`ADMIN_RPCS`]: denied to everyone.
    AdminUnknown,
    /// No service this server grants.
    Unknown,
}

impl Requirement {
    fn scope_refusal(self) -> Status {
        match self {
            Self::Admin | Self::AdminUnknown => Status::permission_denied(ADMIN_REQUIRED),
            _ => Status::permission_denied(OUT_OF_SCOPE),
        }
    }
}

fn requirement(path: &str) -> Requirement {
    if ANONYMOUS_RPCS.contains(&path) {
        Requirement::Anonymous
    } else if path == REVOKE_OWN_CLI_TOKEN {
        Requirement::Person(REVOKE_CLI_NEEDS_USER_TOKEN)
    } else if path.starts_with(INGEST)
        || path.starts_with(WORKER)
        || path.starts_with(ASK_WORKER)
        || path.starts_with(BOX_LIFECYCLE)
        || path.starts_with(BOX_BACKUP_WORKER)
        || path == REPORT_LOGIN
        || path == SYNC_LOGINS
        || path == REPORT_BOX_FACTS
        || path == REPORT_BOX_LOG
        || path == SERVE_SHELL
    {
        Requirement::Box
    } else if ADMIN_RPCS.contains(&path)
        || HOST_ADMIN_RPCS.contains(&path)
        || LAYER_ADMIN_RPCS.contains(&path)
        || MANAGED_BOX_ADMIN_RPCS.contains(&path)
    {
        Requirement::Admin
    } else if path.starts_with(fleet_proto::CAPABILITY_ADMIN_PATH) {
        Requirement::AdminUnknown
    } else if path.starts_with(SESSION) || SESSION_ONLY_RPCS.contains(&path) {
        Requirement::Session
    } else if path == DECIDE_EDIT {
        Requirement::Person(USER_TOKEN_REQUIRED)
    } else if path == IMPORT_WORK {
        Requirement::Person(IMPORT_USER_TOKEN_REQUIRED)
    } else if path == JOB_PINS {
        Requirement::Person(fleet_proto::ERR_JOB_PINS_NEED_USER_TOKEN)
    } else if path.starts_with(ENVIRONMENTS) {
        Requirement::Person(fleet_proto::ERR_ENV_NEEDS_USER_TOKEN)
    } else if path.starts_with(BOX_TOKENS) {
        Requirement::Person(BOX_TOKENS_NEED_USER_TOKEN)
    } else if path.starts_with(LOGINS) {
        Requirement::Person(LOGINS_NEED_USER_TOKEN)
    } else if path.starts_with(BOX_FACTS) {
        Requirement::Person(BOX_FACTS_NEED_USER_TOKEN)
    } else if path.starts_with(BOX_LOGS) {
        Requirement::Person(BOX_LOG_NEED_USER_TOKEN)
    } else if path.starts_with(BOX_BACKUPS) {
        Requirement::Person(BOX_BACKUPS_NEED_USER_TOKEN)
    } else if path.starts_with(BOX_SHELL) {
        Requirement::Person(SHELL_NEEDS_USER_TOKEN)
    } else if path.starts_with(MY_BOX) {
        Requirement::Person(MY_BOX_NEEDS_USER_TOKEN)
    } else if path.starts_with(ASKS) {
        Requirement::Person(ASKS_NEED_USER_TOKEN)
    } else if path.starts_with(OWN_BOX) {
        Requirement::Person(OWN_BOX_NEEDS_USER_TOKEN)
    } else if path.starts_with(PUSH) {
        Requirement::Person(PUSH_NEEDS_USER_TOKEN)
    } else if path.starts_with(LAYERS) {
        Requirement::Person(fleet_proto::ERR_LAYERS_NEED_USER_TOKEN)
    } else if path.starts_with(ACCOUNT) {
        Requirement::Person(ACCOUNT_NEEDS_USER)
    } else if CLIENT_SERVICES
        .iter()
        .any(|service| path.starts_with(service))
    {
        Requirement::Client
    } else {
        Requirement::Unknown
    }
}

fn admin_allowed(caller: Option<Caller>) -> bool {
    caller.is_some_and(|caller| caller.is_admin)
}

static SHARED_BOX_TOKEN_WARNING: Once = Once::new();

fn warn_shared_box_token() {
    SHARED_BOX_TOKEN_WARNING.call_once(|| {
        tracing::warn!("a request used the shared box token; issue per-box tokens (ADR-0069)");
    });
}

/// The user a request acts as, set by [`BearerAuth`] on every client-scope request when it has a
/// [`Users`] store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caller {
    /// The user's row id.
    pub user_id: i64,
    /// The user's `users.is_admin` flag, read in this request's token lookup.
    pub is_admin: bool,
}

impl Caller {
    /// Refuses a caller that is not an admin.
    ///
    /// # Errors
    ///
    /// Returns `PERMISSION_DENIED` with [`ADMIN_REQUIRED`].
    pub fn require_admin(&self) -> Result<(), Status> {
        if self.is_admin {
            Ok(())
        } else {
            Err(Status::permission_denied(ADMIN_REQUIRED))
        }
    }
}

/// The credential that authenticated a client-scope request, set by [`BearerAuth`] beside the
/// [`Caller`]. A per-Box token never yields one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Credential {
    /// The shared `FLEET_CLIENT_TOKEN`, which acts as the `bootstrap` user.
    SharedClientToken,
    /// A per-user API token, by its `api_tokens` row id.
    ApiToken {
        /// The `api_tokens` row id.
        token_id: i64,
    },
    /// A browser session.
    Session,
}

/// The fixed `PERMISSION_DENIED` reason when a per-Box token names a different Box.
pub const BOX_MISMATCH: &str = "token is not valid for this box";

/// The Box a per-Box token is bound to, set by [`BearerAuth`] when a request carries an `fbx_`
/// token (ADR-0069). It is never a [`Caller`]: no client-scope handler can read it as a user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoxCaller {
    /// The `box_tokens` row id.
    pub token_id: i64,
    /// The user the token was issued to.
    pub user_id: i64,
    /// The one Box name the token is bound to.
    pub box_name: String,
}

impl BoxCaller {
    /// Refuses a request that names a Box other than the bound one.
    ///
    /// # Errors
    ///
    /// Returns `PERMISSION_DENIED` with [`BOX_MISMATCH`], never echoing the requested name.
    pub fn require_box(&self, requested: &str) -> Result<(), Status> {
        if constant_time_eq(self.box_name.as_bytes(), requested.as_bytes()) {
            Ok(())
        } else {
            Err(Status::permission_denied(BOX_MISMATCH))
        }
    }
}

/// What [`BearerAuth::resolve`] found: a user caller, a per-Box token, or neither (a static
/// token with no user store).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The user the request acts as.
    pub caller: Option<Caller>,
    /// The Box binding of a per-Box token.
    pub box_caller: Option<BoxCaller>,
    /// The credential kind of a client-scope caller.
    pub credential: Option<Credential>,
}

/// Which token a request carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Box,
    Client,
}

/// Requires a bearer token, or on the internal listener a browser session, on every request.
///
/// The whole `authorization` value is compared with [`constant_time_eq`], so a wrong scheme, a
/// wrong token and a header with non-ASCII bytes all fail the same way. A valid token that does
/// not cover the path gets `PERMISSION_DENIED`.
#[derive(Debug, Clone)]
pub struct BearerAuth {
    box_token: Secret,
    client_token: Option<Secret>,
    users: Option<Users>,
    session_arm: bool,
    trusted_hops: usize,
    web_origin: Option<String>,
}

/// The client address of an anonymous request, set by [`BearerAuth`]. `None` when the peer is
/// unknown, which the sign-in limits treat as one shared bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientAddr(pub Option<std::net::IpAddr>);

impl BearerAuth {
    /// Builds a check for the box token and an optional client token, with no session arm.
    pub fn new(box_token: &Token, client_token: Option<&Token>) -> Self {
        let header = |token: &Token| Secret::new(format!("Bearer {}", token.expose()));
        Self {
            box_token: header(box_token),
            client_token: client_token.map(header),
            users: None,
            session_arm: false,
            trusted_hops: 0,
            web_origin: None,
        }
    }

    /// Sets how many trusted proxies sit in front of the server, as `FLEET_TRUSTED_PROXY_HOPS`
    /// does for the web login. Zero ignores `X-Forwarded-For`.
    #[must_use]
    pub const fn with_trusted_hops(mut self, hops: usize) -> Self {
        self.trusted_hops = hops;
        self
    }

    fn client_addr<B>(&self, request: &Request<B>) -> ClientAddr {
        let peer = request
            .extensions()
            .get::<TcpConnectInfo>()
            .and_then(TcpConnectInfo::remote_addr)
            .map(|addr| addr.ip());
        let forwarded: Vec<&str> = request
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect();
        let ip = crate::web::client_ip(peer, &forwarded, self.trusted_hops);
        ClientAddr((ip != crate::web::UNKNOWN).then_some(ip))
    }

    /// Builds the redactor for stored work evidence: the box token, the client token and the
    /// GitHub installation-token shape.
    pub fn redactor(&self) -> Redactor {
        let raw = |secret: &Secret| {
            let header = secret.expose();
            header.strip_prefix("Bearer ").unwrap_or(header).to_owned()
        };
        let tokens = std::iter::once(&self.box_token)
            .chain(self.client_token.as_ref())
            .map(raw);
        Redactor::new(tokens)
            .with_installation_tokens()
            .with_box_tokens()
    }

    /// Adds user resolution: API tokens authenticate as their user and the client token as
    /// the `bootstrap` user.
    #[must_use]
    pub fn with_users(mut self, users: Users) -> Self {
        self.users = Some(users);
        self
    }

    /// Sets the public origin of the web UI that `StartCliLogin` hands to the CLI. Without it
    /// the sign-in RPCs answer `UNAVAILABLE`.
    #[must_use]
    pub fn with_web_origin(mut self, origin: Option<String>) -> Self {
        self.web_origin = origin;
        self
    }

    /// The public origin of the web UI, when set.
    pub fn web_origin(&self) -> Option<&str> {
        self.web_origin.as_deref()
    }

    /// Accepts `x-fleet-session`. Only the internal listener is built with this; without it a
    /// request that carries the header is refused with [`SESSION_NOT_ON_LISTENER`].
    #[must_use]
    pub const fn with_session_arm(mut self) -> Self {
        self.session_arm = true;
        self
    }

    fn scope_of(&self, header: &[u8]) -> Option<Scope> {
        let is_box = constant_time_eq(header, self.box_token.expose().as_bytes());
        let is_client = self
            .client_token
            .as_ref()
            .is_some_and(|token| constant_time_eq(header, token.expose().as_bytes()));
        if is_box {
            Some(Scope::Box)
        } else if is_client {
            Some(Scope::Client)
        } else {
            None
        }
    }

    /// Checks a static token against [`requirement`], with no user lookup.
    ///
    /// # Errors
    ///
    /// Returns `UNAUTHENTICATED` when the header is missing or matches no static token, and
    /// `PERMISSION_DENIED` when the token does not cover `path`. No static token is an admin or
    /// a person, so admin, person and session paths are all refused.
    pub fn check(&self, path: &str, header: Option<&[u8]>) -> Result<(), Status> {
        if requirement(path) == Requirement::Anonymous {
            return Ok(());
        }
        let scope = self
            .scope_of(header.unwrap_or_default())
            .ok_or_else(|| Status::unauthenticated(BEARER_INVALID))?;
        match (requirement(path), scope) {
            (Requirement::Box, Scope::Box) | (Requirement::Client, Scope::Client) => Ok(()),
            (Requirement::Person(reason), Scope::Client) => Err(Status::permission_denied(reason)),
            (Requirement::Session, Scope::Client) => {
                Err(Status::permission_denied(SESSION_REQUIRED))
            }
            (needed, _) => Err(needed.scope_refusal()),
        }
    }

    /// Authenticates a bearer request and resolves its caller.
    ///
    /// # Errors
    ///
    /// The errors of [`BearerAuth::resolve`].
    pub async fn authenticate(
        &self,
        path: &str,
        header: Option<&[u8]>,
    ) -> Result<Option<Caller>, Status> {
        Ok(self.resolve(path, header).await?.caller)
    }

    /// Authenticates an `authorization` header and resolves its caller or Box binding.
    ///
    /// The lookup order is the static Box token, the static client token, a per-Box token (the
    /// `fbx_` prefix), then an API token with its user's admin flag. A per-Box token has the Box
    /// scope and yields a [`BoxCaller`] and no [`Caller`]. The static client token yields the
    /// `bootstrap` user when a [`Users`] store is set.
    ///
    /// # Errors
    ///
    /// Returns `UNAUTHENTICATED` with [`BEARER_INVALID`] for a missing, unknown, expired or
    /// revoked token, `PERMISSION_DENIED` when [`requirement`] refuses the credential, and
    /// `UNAVAILABLE` when the user lookup fails.
    pub async fn resolve(&self, path: &str, header: Option<&[u8]>) -> Result<Resolved, Status> {
        let header = header.unwrap_or_default();
        let needed = requirement(path);
        if needed == Requirement::Anonymous {
            return Ok(Resolved {
                caller: None,
                box_caller: None,
                credential: None,
            });
        }
        let unavailable = |_| Status::unavailable("user lookup unavailable");
        let mut box_caller = None;
        let mut credential = None;
        let (scope, caller) = match self.scope_of(header) {
            Some(Scope::Box) => {
                warn_shared_box_token();
                (Scope::Box, None)
            }
            Some(Scope::Client) => {
                credential = Some(Credential::SharedClientToken);
                (Scope::Client, None)
            }
            None if header
                .strip_prefix(b"Bearer ")
                .is_some_and(|t| t.starts_with(BOX_TOKEN_PREFIX.as_bytes())) =>
            {
                let token = header.strip_prefix(b"Bearer ").unwrap_or_default();
                if !std::str::from_utf8(token).is_ok_and(fleet_core::box_token::is_token) {
                    return Err(Status::unauthenticated(BEARER_INVALID));
                }
                if needed != Requirement::Box {
                    return Err(needed.scope_refusal());
                }
                let found = match self.users.as_ref() {
                    Some(users) => users.resolve_box_token(token).await.map_err(unavailable)?,
                    None => None,
                };
                let owner = found.ok_or_else(|| Status::unauthenticated(BEARER_INVALID))?;
                box_caller = Some(BoxCaller {
                    token_id: owner.token_id,
                    user_id: owner.user_id,
                    box_name: owner.box_name,
                });
                (Scope::Box, None)
            }
            None => {
                let found = match (self.users.as_ref(), header.strip_prefix(b"Bearer ")) {
                    (Some(users), Some(token)) => {
                        users.resolve_token(token).await.map_err(unavailable)?
                    }
                    _ => None,
                };
                let TokenOwner {
                    user_id,
                    is_admin,
                    token_id,
                } = found.ok_or_else(|| Status::unauthenticated(BEARER_INVALID))?;
                credential = Some(Credential::ApiToken { token_id });
                (Scope::Client, Some(Caller { user_id, is_admin }))
            }
        };
        match (needed, scope) {
            (Requirement::Admin, _) if admin_allowed(caller) => {}
            (Requirement::Box, Scope::Box) => {}
            (Requirement::Person(_), Scope::Client) if caller.is_some() => {}
            (Requirement::Person(reason), Scope::Client) => {
                return Err(Status::permission_denied(reason));
            }
            (Requirement::Session, Scope::Client) => {
                return Err(Status::permission_denied(SESSION_REQUIRED));
            }
            (Requirement::Client, Scope::Client) => {
                if let (None, Some(users)) = (caller, self.users.as_ref()) {
                    let user_id = users.bootstrap_user().await.map_err(unavailable)?;
                    return Ok(Resolved {
                        caller: Some(Caller {
                            user_id,
                            is_admin: false,
                        }),
                        box_caller: None,
                        credential,
                    });
                }
            }
            (needed, _) => return Err(needed.scope_refusal()),
        }
        Ok(Resolved {
            caller,
            box_caller,
            credential,
        })
    }
}

impl<S> Layer<S> for BearerAuth {
    type Service = AuthService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AuthService {
            inner,
            auth: self.clone(),
        }
    }
}

/// The service [`BearerAuth`] wraps around a router.
#[derive(Debug, Clone)]
pub struct AuthService<S> {
    inner: S,
    auth: BearerAuth,
}

type AuthFuture = Pin<Box<dyn Future<Output = Result<Response<Body>, Infallible>> + Send>>;

impl<S, B> Service<Request<B>> for AuthService<S>
where
    S: Service<Request<B>, Response = Response<Body>, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
    B: Send + 'static,
{
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = AuthFuture;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request<B>) -> Self::Future {
        let auth = self.auth.clone();
        let spare = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, spare);
        Box::pin(async move {
            if requirement(request.uri().path()) == Requirement::Anonymous {
                let addr = auth.client_addr(&request);
                request.extensions_mut().insert(addr);
            }
            let presented = Presented {
                authorization: request
                    .headers()
                    .get("authorization")
                    .map(HeaderValue::as_bytes),
                session: Metadata::of(&request, SESSION_HEADER),
                csrf: Metadata::of(&request, CSRF_HEADER),
            };
            let outcome = auth.resolve_request(request.uri().path(), &presented).await;
            match outcome {
                Ok(Authorized {
                    resolved:
                        Resolved {
                            caller,
                            box_caller,
                            credential,
                        },
                    session,
                }) => {
                    if let Some(caller) = caller {
                        request.extensions_mut().insert(caller);
                    }
                    if let Some(box_caller) = box_caller {
                        request.extensions_mut().insert(box_caller);
                    }
                    if let Some(credential) = credential {
                        request.extensions_mut().insert(credential);
                    }
                    if let Some(session) = session {
                        request.extensions_mut().insert(session);
                    }
                    inner.call(request).await
                }
                Err(status) => {
                    let peer = request
                        .extensions()
                        .get::<TcpConnectInfo>()
                        .and_then(TcpConnectInfo::remote_addr);
                    let code = status.code();
                    let credentialed =
                        presented.authorization.is_some() || presented.session != Metadata::Absent;
                    if request.uri().path() == GET_SESSION
                        && code == Code::Unauthenticated
                        && !credentialed
                    {
                        tracing::debug!(?peer, "anonymous session probe");
                    } else {
                        tracing::warn!(
                            ?peer,
                            ?code,
                            "rejected request: unauthenticated or out of scope"
                        );
                    }
                    Ok(status.into_http())
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use tonic::Code;

    use super::*;

    const SECRET: &str = "secret-0123456789abcdef0123456789";
    const PATH: &str = "/fleet.v1.FleetIngest/PushEvents";

    fn auth() -> Result<BearerAuth, String> {
        let token = Token::new(SECRET.into()).map_err(|err| err.to_string())?;
        Ok(BearerAuth::new(&token, None))
    }

    #[test]
    fn only_the_five_exact_paths_are_anonymous() {
        for path in ANONYMOUS_RPCS {
            assert_eq!(requirement(path), Requirement::Anonymous, "{path}");
        }
        for path in [
            "/fleet.v1.FleetCliLogin/",
            "/fleet.v1.FleetCliLogin/StartCliLogin/",
            "/fleet.v1.FleetCliLogin/startcliLogin",
            "/fleet.v1.FleetCliLogin/Other",
            "//fleet.v1.FleetCliLogin/StartCliLogin",
            "/fleet.v1.FleetOwnBoxEnrol/",
            "/fleet.v1.FleetOwnBoxEnrol/ExchangeOwnBoxCode/",
            "/fleet.v1.FleetOwnBoxEnrol/exchangeOwnBoxCode",
            "/fleet.v1.FleetOwnBoxEnrol/Other",
            "//fleet.v1.FleetOwnBoxEnrol/RenewOwnBoxToken",
        ] {
            assert_eq!(requirement(path), Requirement::Unknown, "{path}");
        }
        assert!(matches!(
            requirement(REVOKE_OWN_CLI_TOKEN),
            Requirement::Person(_)
        ));
        for path in [
            "/fleet.v1.FleetAskWorker/PollAsk",
            "/fleet.v1.FleetBoxLifecycle/AckCheckpoint",
        ] {
            assert_eq!(requirement(path), Requirement::Box, "{path}");
        }
        for path in [
            "/fleet.v1.FleetAsks/AnswerAsk",
            "/fleet.v1.FleetOwnBox/AddOwnBox",
            "/fleet.v1.FleetPush/Subscribe",
        ] {
            assert!(
                matches!(requirement(path), Requirement::Person(_)),
                "{path}"
            );
        }
    }

    #[test]
    fn missing_wrong_and_malformed_fail() -> Result<(), String> {
        let cases: [Option<Vec<u8>>; 7] = [
            None,
            Some(b"Bearer wrong".to_vec()),
            Some(SECRET.as_bytes().to_vec()),
            Some(format!("bearer {SECRET}").into_bytes()),
            Some(format!("Bearer {SECRET} ").into_bytes()),
            Some("Bearer s\u{e9}cret".as_bytes().to_vec()),
            Some(b"Bearer \xff\xfe".to_vec()),
        ];
        let auth = auth()?;
        for case in cases {
            let status = auth
                .check(PATH, case.as_deref())
                .err()
                .ok_or_else(|| format!("{case:?} passed"))?;
            assert_eq!(status.code(), Code::Unauthenticated, "{case:?}");
        }
        Ok(())
    }

    #[test]
    fn the_work_redactor_masks_a_box_token() -> Result<(), String> {
        let token = format!("fbx_{}", "ab".repeat(32));
        let redactor = auth()?.redactor();
        assert_eq!(
            redactor.redact_str(&format!("x {token} y")),
            format!("x {} y", fleet_core::PLACEHOLDER)
        );
        Ok(())
    }
}
