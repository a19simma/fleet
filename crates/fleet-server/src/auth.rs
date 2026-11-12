//! Bearer token check, applied once as a tower layer around the whole gRPC router.
//!
//! Two static tokens plus per-user API tokens, scoped by gRPC path. The box token covers
//! `FleetIngest` and `FleetWorker`. The client scope covers `FleetQuery`, `FleetJobs`,
//! `FleetJudge`, `FleetProfiles`, `FleetBatches`, `FleetCredentials`, `FleetRepos`,
//! `FleetCatalog`, `FleetWork`, `FleetRetro`, `FleetEdit`, `FleetEnvironments`, `FleetHosts` and
//! `FleetBoxTokens`. Any other path is denied. `FleetBoxTokens` refuses the shared client token
//! with [`BOX_TOKENS_NEED_USER_TOKEN`]. A per-Box `fbx_` token reaches only the box scope and
//! rides the request as a [`BoxCaller`] (ADR-0069).
//! `FleetEdit.DecideEdit` is the one client-scope path the shared client token cannot reach: it
//! passes only for a per-user API token, because the client token acts as the bootstrap user and
//! names no person (ADR-0066). `FleetCatalog` passes the scope, then its handler requires an admin user.
//! `FleetRepos` passes the scope, then its handler requires a user caller: the box token never
//! reaches it. `FleetEnvironments` is stricter: the shared client token is refused on every method
//! with [`fleet_proto::ERR_ENV_NEEDS_USER_TOKEN`], because Environments belong to a person (ADR-0067).
//! `FleetWork` and `FleetRetro` are the same: its handlers scope every read and write to the caller.
//!
//! The two admin services, `FleetCatalogAdmin` and `FleetCapabilityAdmin`, sit outside both
//! static scopes. A request reaches one of their five RPCs only with a per-user API token whose
//! user has `users.is_admin` set. The box token, `FLEET_CLIENT_TOKEN` (the `bootstrap` user,
//! never admin) and a non-admin API token get `PERMISSION_DENIED` with the fixed reason
//! [`ADMIN_REQUIRED`], and so does any admin-service path that names none of the five RPCs. A
//! bad or revoked token is `UNAUTHENTICATED` before the path is looked at.
//!
//! With a [`Users`] store the layer resolves the caller: one joined query maps an API token to
//! its user and that user's admin flag, read on every request with no cache, so a demotion bites
//! on the next call. `FLEET_CLIENT_TOKEN` maps to the `bootstrap` user and the box token carries
//! no user. The result rides the request as a [`Caller`] extension, and an admin handler
//! re-checks it with [`Caller::require_admin`]; a request with no [`Caller`] is denied there.
//!
//! A browser session is the third credential (ADR-0072). The web UI server forwards the session
//! cookie value in `x-fleet-session` and, on every non-read RPC, the session's CSRF token in
//! `x-fleet-csrf`. [`BearerAuth::resolve_request`] joins `web_sessions` and `users` with the idle
//! and absolute expiry on every request and yields the same [`Caller`] an API token does, with
//! `is_admin` read in that lookup. A session reaches the client scope, `FleetSession`,
//! `FleetBoxes`, `FleetAccount` and, for an admin, the admin RPCs. It never reaches
//! `FleetIngest` or `FleetWorker` and is never a [`BoxCaller`]. A request that carries both a
//! session and `authorization` is refused. Neither header value is logged or echoed: every
//! refusal carries a fixed reason.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use std::sync::Once;

use fleet_core::{BOX_TOKEN_PREFIX, Redactor, constant_time_eq};
use tonic::Status;
use tonic::body::Body;
use tonic::codegen::http::{HeaderValue, Request, Response};
use tonic::transport::server::TcpConnectInfo;
use tower::{Layer, Service};

use crate::config::{Secret, Token};
use crate::cred::Users;
use crate::cred::users::TokenOwner;

const INGEST: &str = "/fleet.v1.FleetIngest/";
const WORKER: &str = "/fleet.v1.FleetWorker/";
const QUERY: &str = "/fleet.v1.FleetQuery/";
const JOBS: &str = "/fleet.v1.FleetJobs/";
const JUDGE: &str = "/fleet.v1.FleetJudge/";
const PROFILES: &str = "/fleet.v1.FleetProfiles/";
const BATCHES: &str = "/fleet.v1.FleetBatches/";
const CREDENTIALS: &str = "/fleet.v1.FleetCredentials/";
const REPOS: &str = "/fleet.v1.FleetRepos/";
const CATALOG: &str = "/fleet.v1.FleetCatalog/";
const WORK: &str = "/fleet.v1.FleetWork/";
const RETRO: &str = "/fleet.v1.FleetRetro/";
const EDIT: &str = "/fleet.v1.FleetEdit/";
const ENVIRONMENTS: &str = "/fleet.v1.FleetEnvironments/";
const HOSTS: &str = "/fleet.v1.FleetHosts/";
const BOX_TOKENS: &str = "/fleet.v1.FleetBoxTokens/";
const SESSION: &str = "/fleet.v1.FleetSession/";
const BOXES: &str = "/fleet.v1.FleetBoxes/";
const ACCOUNT: &str = "/fleet.v1.FleetAccount/";

/// The one account RPC that needs a browser session: its code enrols a new passkey.
pub const CREATE_DEVICE_CODE: &str = "/fleet.v1.FleetAccount/CreateDeviceCode";

/// The gRPC metadata key that carries the session cookie value.
pub const SESSION_HEADER: &str = "x-fleet-session";

/// The gRPC metadata key that carries the session's CSRF token.
pub const CSRF_HEADER: &str = "x-fleet-csrf";

/// Length in bytes of a session cookie value: 32 random bytes as lowercase hex.
pub const SESSION_VALUE_LEN: usize = 64;

/// The fixed `UNAUTHENTICATED` reason for a missing, malformed, unknown, idle, expired or
/// revoked session.
pub const SESSION_INVALID: &str = "missing or invalid session";

/// The fixed `UNAUTHENTICATED` reason when a request carries a session and `authorization`.
pub const SESSION_AND_BEARER: &str = "send a session or a bearer token, not both";

/// The fixed `PERMISSION_DENIED` reason when a session asks for a service it never reaches.
pub const SESSION_NOT_FOR_SERVICE: &str = "a session is not valid for this service";

/// The fixed `PERMISSION_DENIED` reason when a bearer token asks for a session-only RPC.
pub const SESSION_REQUIRED: &str = "a browser session is required";

/// The fixed `PERMISSION_DENIED` reason when a non-read RPC carries no CSRF token.
pub const CSRF_REQUIRED: &str = "csrf token required";

/// The fixed `PERMISSION_DENIED` reason when the CSRF token does not match the session's.
pub const CSRF_INVALID: &str = "csrf token invalid";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks for the account
/// service.
pub const ACCOUNT_NEEDS_USER: &str = "a per-user API token or a session is required";

/// The method-name prefixes of read RPCs. Any other method is a write and needs a CSRF token on
/// the session arm.
pub const READ_PREFIXES: [&str; 5] = ["Get", "List", "Read", "Stream", "Export"];

/// Whether a gRPC path names a read RPC by its method name. Fails closed: a path with no
/// method segment is a write.
#[must_use]
pub fn is_read(path: &str) -> bool {
    path.rsplit_once('/').is_some_and(|(service, method)| {
        !service.is_empty() && READ_PREFIXES.iter().any(|p| method.starts_with(p))
    })
}

fn is_session_value(value: &[u8]) -> bool {
    value.len() == SESSION_VALUE_LEN
        && value
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// One metadata key as it arrived: absent, present once, or present more than once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metadata<'a> {
    /// The key was not sent.
    Absent,
    /// The key was sent once with this value.
    One(&'a [u8]),
    /// The key was sent more than once; no value is trusted.
    Repeated,
}

impl<'a> Metadata<'a> {
    fn of<B>(request: &'a Request<B>, key: &str) -> Self {
        let mut values = request.headers().get_all(key).iter();
        match (values.next(), values.next()) {
            (None, _) => Self::Absent,
            (Some(value), None) => Self::One(value.as_bytes()),
            (Some(_), Some(_)) => Self::Repeated,
        }
    }

    const fn is_absent(self) -> bool {
        matches!(self, Self::Absent)
    }
}

/// The credentials a request presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Presented<'a> {
    /// The `authorization` header value.
    pub authorization: Option<&'a [u8]>,
    /// The [`SESSION_HEADER`] metadata.
    pub session: Metadata<'a>,
    /// The [`CSRF_HEADER`] metadata.
    pub csrf: Metadata<'a>,
}

/// The browser session a request authenticated with, set by [`BearerAuth`] next to its
/// [`Caller`]. Its values never appear in `Debug` output.
#[derive(Clone)]
pub struct BrowserSession {
    cookie: Secret,
    username: String,
    csrf: Secret,
}

impl BrowserSession {
    /// The session cookie value, for ending this session or proving it is live.
    #[must_use]
    pub fn cookie(&self) -> &[u8] {
        self.cookie.expose().as_bytes()
    }

    /// The signed-in user's name.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// The session's CSRF token.
    #[must_use]
    pub fn csrf(&self) -> &[u8] {
        self.csrf.expose().as_bytes()
    }
}

impl std::fmt::Debug for BrowserSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserSession")
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// What [`BearerAuth::resolve_request`] found.
#[derive(Debug, Clone)]
pub struct Authorized {
    /// The caller and Box binding, as [`BearerAuth::resolve`] yields them.
    pub resolved: Resolved,
    /// The browser session, when the request used one.
    pub session: Option<BrowserSession>,
}

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks to manage
/// per-Box tokens.
pub const BOX_TOKENS_NEED_USER_TOKEN: &str =
    "a per-user API token is required to manage box tokens";

/// The one edit RPC that needs a signed-in user.
pub const DECIDE_EDIT: &str = "/fleet.v1.FleetEdit/DecideEdit";

/// The one Work RPC that writes a whole directory and needs a signed-in user, even as a dry-run.
pub const IMPORT_WORK: &str = "/fleet.v1.FleetWork/ImportWork";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks to import work.
pub const IMPORT_USER_TOKEN_REQUIRED: &str = "a per-user API token is required to import work";

/// The fixed `PERMISSION_DENIED` reason when a token that names no person asks to decide an edit.
pub const USER_TOKEN_REQUIRED: &str = "a per-user API token is required to decide an edit";
const CATALOG_ADMIN: &str = "/fleet.v1.FleetCatalogAdmin/";

/// The fixed `PERMISSION_DENIED` reason for every refusal of an admin RPC.
pub const ADMIN_REQUIRED: &str = "admin required";

/// The five admin RPC paths. An admin-service path outside this list is denied to everyone.
pub const ADMIN_RPCS: [&str; 5] = [
    "/fleet.v1.FleetCatalogAdmin/UpsertCatalogItem",
    "/fleet.v1.FleetCatalogAdmin/SetCatalogItemEnabled",
    "/fleet.v1.FleetCapabilityAdmin/GrantCapability",
    "/fleet.v1.FleetCapabilityAdmin/RevokeCapability",
    "/fleet.v1.FleetCapabilityAdmin/ListCapabilities",
];

/// The four `FleetHosts` RPCs that need an admin. The other `FleetHosts` RPCs need any User.
pub const HOST_ADMIN_RPCS: [&str; 4] = [
    "/fleet.v1.FleetHosts/RemoveHost",
    "/fleet.v1.FleetHosts/ApproveHostPrivate",
    "/fleet.v1.FleetHosts/RevokeHostPrivate",
    "/fleet.v1.FleetHosts/ListHostRequests",
];

fn is_admin_path(path: &str) -> bool {
    path.starts_with(CATALOG_ADMIN)
        || path.starts_with(fleet_proto::CAPABILITY_ADMIN_PATH)
        || HOST_ADMIN_RPCS.contains(&path)
}

fn out_of_scope(path: &str) -> Status {
    if is_admin_path(path) {
        Status::permission_denied(ADMIN_REQUIRED)
    } else {
        Status::permission_denied("bearer token not valid for this service")
    }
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
}

/// Which token a request carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Box,
    Client,
}

/// Requires `authorization: Bearer <token>` on every request, whatever the gRPC path.
///
/// The whole header value is compared with [`constant_time_eq`], so a wrong scheme, a
/// wrong token and a header with non-ASCII bytes all fail the same way. A valid token
/// that does not cover the path gets `PERMISSION_DENIED`. Without a client token,
/// `FleetJobs`, `FleetProfiles` and `FleetBatches` are closed to everyone.
#[derive(Debug, Clone)]
pub struct BearerAuth {
    box_token: Secret,
    client_token: Option<Secret>,
    users: Option<Users>,
}

impl BearerAuth {
    /// Builds a check for the box token and an optional client token.
    pub fn new(box_token: &Token, client_token: Option<&Token>) -> Self {
        let header = |token: &Token| Secret::new(format!("Bearer {}", token.expose()));
        Self {
            box_token: header(box_token),
            client_token: client_token.map(header),
            users: None,
        }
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

    /// Allow-lists paths per scope: the box token takes `FleetIngest` and `FleetWorker`,
    /// the client token takes `FleetQuery`, `FleetJobs`, `FleetJudge`, `FleetProfiles`,
    /// `FleetBatches`, `FleetCredentials`, `FleetRepos`, `FleetCatalog`, `FleetWork`,
    /// `FleetRetro`, `FleetEdit` and `FleetEnvironments`. Every other path is denied.
    fn allows(scope: Scope, path: &str) -> bool {
        match scope {
            Scope::Box => path.starts_with(INGEST) || path.starts_with(WORKER),
            Scope::Client => {
                path.starts_with(QUERY)
                    || path.starts_with(JOBS)
                    || path.starts_with(JUDGE)
                    || path.starts_with(PROFILES)
                    || path.starts_with(BATCHES)
                    || path.starts_with(CREDENTIALS)
                    || path.starts_with(REPOS)
                    || path.starts_with(CATALOG)
                    || path.starts_with(WORK)
                    || path.starts_with(RETRO)
                    || path.starts_with(EDIT)
                    || path.starts_with(ENVIRONMENTS)
                    || path.starts_with(HOSTS)
                    || path.starts_with(BOX_TOKENS)
                    || path.starts_with(BOXES)
                    || path.starts_with(ACCOUNT)
                    || path.starts_with(SESSION)
            }
        }
    }

    /// Checks the token first, then the path scope.
    ///
    /// # Errors
    ///
    /// Returns `UNAUTHENTICATED` when the header is missing or matches no token, and
    /// `PERMISSION_DENIED` when it matches a token whose scope excludes `path`. Without a user
    /// store no token is an admin, so every admin path is denied with [`ADMIN_REQUIRED`].
    pub fn check(&self, path: &str, header: Option<&[u8]>) -> Result<(), Status> {
        let scope = self
            .scope_of(header.unwrap_or_default())
            .ok_or_else(|| Status::unauthenticated("missing or invalid bearer token"))?;
        if is_admin_path(path) {
            return Err(Status::permission_denied(ADMIN_REQUIRED));
        }
        if path == DECIDE_EDIT && Self::allows(scope, path) {
            Err(Status::permission_denied(USER_TOKEN_REQUIRED))
        } else if path == IMPORT_WORK && Self::allows(scope, path) {
            Err(Status::permission_denied(IMPORT_USER_TOKEN_REQUIRED))
        } else if path.starts_with(ENVIRONMENTS) && Self::allows(scope, path) {
            Err(Status::permission_denied(
                fleet_proto::ERR_ENV_NEEDS_USER_TOKEN,
            ))
        } else if path.starts_with(BOX_TOKENS) && Self::allows(scope, path) {
            Err(Status::permission_denied(BOX_TOKENS_NEED_USER_TOKEN))
        } else if (path.starts_with(SESSION) || path == CREATE_DEVICE_CODE)
            && Self::allows(scope, path)
        {
            Err(Status::permission_denied(SESSION_REQUIRED))
        } else if path.starts_with(ACCOUNT) && Self::allows(scope, path) {
            Err(Status::permission_denied(ACCOUNT_NEEDS_USER))
        } else if Self::allows(scope, path) {
            Ok(())
        } else {
            Err(Status::permission_denied(
                "bearer token not valid for this service",
            ))
        }
    }
}

impl BearerAuth {
    /// Authenticates a request and resolves its caller.
    ///
    /// A value that matches neither static token is looked up as an API token when a
    /// [`Users`] store is set, together with its user's admin flag. The caller is `None` for the
    /// box token and when no store is set. An admin RPC path passes only for an API token whose
    /// user is an admin.
    ///
    /// # Errors
    ///
    /// Returns `UNAUTHENTICATED` for a missing, unknown or revoked token, `PERMISSION_DENIED`
    /// when the scope excludes `path` (with [`ADMIN_REQUIRED`] on an admin path), and
    /// `UNAVAILABLE` when the user lookup fails.
    pub async fn authenticate(
        &self,
        path: &str,
        header: Option<&[u8]>,
    ) -> Result<Option<Caller>, Status> {
        Ok(self.resolve(path, header).await?.caller)
    }

    /// Like [`BearerAuth::authenticate`], and also resolves a per-Box token.
    ///
    /// The lookup order is the static Box token, the static client token, a per-Box token (the
    /// `fbx_` prefix), then an API token. A per-Box token has the Box scope and yields a
    /// [`BoxCaller`] and no [`Caller`].
    ///
    /// # Errors
    ///
    /// The same as [`BearerAuth::authenticate`]; an unknown, expired or revoked per-Box token is
    /// `UNAUTHENTICATED` with the text of any bad token.
    pub async fn resolve(&self, path: &str, header: Option<&[u8]>) -> Result<Resolved, Status> {
        let header = header.unwrap_or_default();
        let unavailable = |_| Status::unavailable("user lookup unavailable");
        let mut box_caller = None;
        let (scope, caller) = match self.scope_of(header) {
            Some(Scope::Box) => {
                warn_shared_box_token();
                (Scope::Box, None)
            }
            Some(Scope::Client) => (Scope::Client, None),
            None if header
                .strip_prefix(b"Bearer ")
                .is_some_and(|t| t.starts_with(BOX_TOKEN_PREFIX.as_bytes())) =>
            {
                let token = header.strip_prefix(b"Bearer ").unwrap_or_default();
                if !std::str::from_utf8(token).is_ok_and(fleet_core::box_token::is_token) {
                    return Err(Status::unauthenticated("missing or invalid bearer token"));
                }
                if !Self::allows(Scope::Box, path) {
                    return Err(out_of_scope(path));
                }
                let found = match self.users.as_ref() {
                    Some(users) => users.resolve_box_token(token).await.map_err(unavailable)?,
                    None => None,
                };
                let owner = found
                    .ok_or_else(|| Status::unauthenticated("missing or invalid bearer token"))?;
                box_caller = Some(BoxCaller {
                    token_id: owner.token_id,
                    user_id: owner.user_id,
                    box_name: owner.box_name,
                });
                (Scope::Box, None)
            }
            None => {
                let users = self.users.as_ref();
                let token = header.strip_prefix(b"Bearer ");
                let found = match (users, token) {
                    (Some(users), Some(token)) => {
                        users.resolve_token(token).await.map_err(unavailable)?
                    }
                    _ => None,
                };
                let TokenOwner { user_id, is_admin } = found
                    .ok_or_else(|| Status::unauthenticated("missing or invalid bearer token"))?;
                (Scope::Client, Some(Caller { user_id, is_admin }))
            }
        };
        if is_admin_path(path) {
            return match caller {
                Some(caller)
                    if caller.is_admin
                        && (ADMIN_RPCS.contains(&path) || HOST_ADMIN_RPCS.contains(&path)) =>
                {
                    Ok(Resolved {
                        caller: Some(caller),
                        box_caller,
                    })
                }
                _ => Err(Status::permission_denied(ADMIN_REQUIRED)),
            };
        }
        if !Self::allows(scope, path) {
            return Err(out_of_scope(path));
        }
        if path == DECIDE_EDIT && caller.is_none() {
            return Err(Status::permission_denied(USER_TOKEN_REQUIRED));
        }
        if path == IMPORT_WORK && caller.is_none() {
            return Err(Status::permission_denied(IMPORT_USER_TOKEN_REQUIRED));
        }
        if path.starts_with(ENVIRONMENTS) && caller.is_none() {
            return Err(Status::permission_denied(
                fleet_proto::ERR_ENV_NEEDS_USER_TOKEN,
            ));
        }
        if path.starts_with(BOX_TOKENS) && caller.is_none() {
            return Err(Status::permission_denied(BOX_TOKENS_NEED_USER_TOKEN));
        }
        if path.starts_with(SESSION) || path == CREATE_DEVICE_CODE {
            return Err(Status::permission_denied(SESSION_REQUIRED));
        }
        if path.starts_with(ACCOUNT) && caller.is_none() {
            return Err(Status::permission_denied(ACCOUNT_NEEDS_USER));
        }
        if let (Scope::Client, None, Some(users)) = (scope, caller, self.users.as_ref()) {
            let user_id = users.bootstrap_user().await.map_err(unavailable)?;
            return Ok(Resolved {
                caller: Some(Caller {
                    user_id,
                    is_admin: false,
                }),
                box_caller: None,
            });
        }
        Ok(Resolved { caller, box_caller })
    }
}

impl BearerAuth {
    /// Authenticates a request by whichever credential it presented: a browser session or an
    /// `authorization` header.
    ///
    /// A request with both is refused with [`SESSION_AND_BEARER`]. Without a session this is
    /// [`BearerAuth::resolve`].
    ///
    /// # Errors
    ///
    /// The errors of [`BearerAuth::resolve`]; for a session, `UNAUTHENTICATED` with
    /// [`SESSION_INVALID`], and `PERMISSION_DENIED` with [`SESSION_NOT_FOR_SERVICE`],
    /// [`ADMIN_REQUIRED`], [`CSRF_REQUIRED`] or [`CSRF_INVALID`].
    pub async fn resolve_request(
        &self,
        path: &str,
        presented: &Presented<'_>,
    ) -> Result<Authorized, Status> {
        match (presented.authorization, presented.session) {
            (Some(_), session) if !session.is_absent() => {
                Err(Status::unauthenticated(SESSION_AND_BEARER))
            }
            (_, Metadata::Absent) => Ok(Authorized {
                resolved: self.resolve(path, presented.authorization).await?,
                session: None,
            }),
            (_, Metadata::Repeated) => Err(Status::unauthenticated(SESSION_INVALID)),
            (_, Metadata::One(cookie)) => self.session_arm(path, cookie, presented.csrf).await,
        }
    }

    async fn session_arm(
        &self,
        path: &str,
        cookie: &[u8],
        csrf: Metadata<'_>,
    ) -> Result<Authorized, Status> {
        let reachable =
            Self::allows(Scope::Client, path) || path.starts_with(SESSION) || is_admin_path(path);
        if !reachable {
            return Err(Status::permission_denied(SESSION_NOT_FOR_SERVICE));
        }
        let users = self
            .users
            .as_ref()
            .filter(|_| is_session_value(cookie))
            .ok_or_else(|| Status::unauthenticated(SESSION_INVALID))?;
        let owner = users
            .resolve_session(cookie)
            .await
            .map_err(|_| Status::unavailable("user lookup unavailable"))?
            .ok_or_else(|| Status::unauthenticated(SESSION_INVALID))?;
        let caller = Caller {
            user_id: owner.user_id,
            is_admin: owner.is_admin,
        };
        if is_admin_path(path)
            && !(caller.is_admin && (ADMIN_RPCS.contains(&path) || HOST_ADMIN_RPCS.contains(&path)))
        {
            return Err(Status::permission_denied(ADMIN_REQUIRED));
        }
        if !is_read(path) {
            match csrf {
                Metadata::Absent => return Err(Status::permission_denied(CSRF_REQUIRED)),
                Metadata::Repeated => return Err(Status::permission_denied(CSRF_INVALID)),
                Metadata::One(token) if !constant_time_eq(token, owner.csrf.expose()) => {
                    return Err(Status::permission_denied(CSRF_INVALID));
                }
                Metadata::One(_) => {}
            }
        }
        let cookie = std::str::from_utf8(cookie)
            .map_err(|_| Status::unauthenticated(SESSION_INVALID))?
            .to_owned();
        let csrf = String::from_utf8(owner.csrf.expose().to_vec())
            .map_err(|_| Status::unauthenticated(SESSION_INVALID))?;
        Ok(Authorized {
            resolved: Resolved {
                caller: Some(caller),
                box_caller: None,
            },
            session: Some(BrowserSession {
                cookie: Secret::new(cookie),
                username: owner.username,
                csrf: Secret::new(csrf),
            }),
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
                    resolved: Resolved { caller, box_caller },
                    session,
                }) => {
                    if let Some(caller) = caller {
                        request.extensions_mut().insert(caller);
                    }
                    if let Some(box_caller) = box_caller {
                        request.extensions_mut().insert(box_caller);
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
                    tracing::warn!(
                        ?peer,
                        ?code,
                        "rejected request: unauthenticated or out of scope"
                    );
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
    fn right_token_passes() -> Result<(), String> {
        let header = format!("Bearer {SECRET}");
        auth()?
            .check(PATH, Some(header.as_bytes()))
            .map_err(|status| status.to_string())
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

    #[test]
    fn work_path_is_client_scope_only() -> Result<(), String> {
        const CLIENT: &str = "client-0123456789abcdef0123456789";
        const WORK_PATH: &str = "/fleet.v1.FleetWork/AddWorkItem";
        let box_token = Token::new(SECRET.into()).map_err(|err| err.to_string())?;
        let client = Token::new(CLIENT.into()).map_err(|err| err.to_string())?;
        let auth = BearerAuth::new(&box_token, Some(&client));
        let client_header = format!("Bearer {CLIENT}");
        auth.check(WORK_PATH, Some(client_header.as_bytes()))
            .map_err(|status| status.to_string())?;
        let box_header = format!("Bearer {SECRET}");
        let status = auth
            .check(WORK_PATH, Some(box_header.as_bytes()))
            .err()
            .ok_or("box token reached FleetWork")?;
        assert_eq!(status.code(), Code::PermissionDenied);
        Ok(())
    }

    #[test]
    fn import_work_refuses_a_static_token_even_though_the_scope_allows_it() -> Result<(), String> {
        const CLIENT: &str = "client-0123456789abcdef0123456789";
        let box_token = Token::new(SECRET.into()).map_err(|err| err.to_string())?;
        let client = Token::new(CLIENT.into()).map_err(|err| err.to_string())?;
        let auth = BearerAuth::new(&box_token, Some(&client));
        let header = format!("Bearer {CLIENT}");
        let status = auth
            .check(IMPORT_WORK, Some(header.as_bytes()))
            .err()
            .ok_or("static client token reached ImportWork")?;
        assert_eq!(status.code(), Code::PermissionDenied);
        assert_eq!(status.message(), IMPORT_USER_TOKEN_REQUIRED);
        auth.check("/fleet.v1.FleetWork/ExportWork", Some(header.as_bytes()))
            .map_err(|status| status.to_string())?;
        let box_header = format!("Bearer {SECRET}");
        let status = auth
            .check(IMPORT_WORK, Some(box_header.as_bytes()))
            .err()
            .ok_or("box token reached ImportWork")?;
        assert_ne!(status.message(), IMPORT_USER_TOKEN_REQUIRED);
        Ok(())
    }

    #[tokio::test]
    async fn import_work_authenticate_refuses_a_static_token() -> Result<(), String> {
        const CLIENT: &str = "client-0123456789abcdef0123456789";
        let box_token = Token::new(SECRET.into()).map_err(|err| err.to_string())?;
        let client = Token::new(CLIENT.into()).map_err(|err| err.to_string())?;
        let auth = BearerAuth::new(&box_token, Some(&client));
        let header = format!("Bearer {CLIENT}");
        let status = auth
            .authenticate(IMPORT_WORK, Some(header.as_bytes()))
            .await
            .err()
            .ok_or("static client token reached ImportWork")?;
        assert_eq!(status.message(), IMPORT_USER_TOKEN_REQUIRED);
        auth.authenticate("/fleet.v1.FleetWork/ExportWork", Some(header.as_bytes()))
            .await
            .map_err(|status| status.to_string())?;
        Ok(())
    }
}
