//! Bearer token check, applied once as a tower layer around the whole gRPC router.
//!
//! Two static tokens plus per-user API tokens, scoped by gRPC path. The box token covers
//! `FleetIngest` and `FleetWorker`. The client scope covers `FleetQuery`, `FleetJobs`,
//! `FleetJudge`, `FleetProfiles`, `FleetBatches`, `FleetCredentials`, `FleetRepos`,
//! `FleetWork`, `FleetRetro`, `FleetEdit`, `FleetEnvironments`, `FleetHosts` and
//! `FleetBoxTokens`. Any other path is denied. `FleetBoxTokens` refuses the shared client token
//! with [`BOX_TOKENS_NEED_USER_TOKEN`]. A per-Box `fbx_` token reaches only the box scope and
//! rides the request as a [`BoxCaller`] (ADR-0069).
//! `FleetEdit.DecideEdit` is the one client-scope path the shared client token cannot reach: it
//! passes only for a per-user API token, because the client token acts as the bootstrap user and
//! names no person (ADR-0066).
//! `FleetRepos` passes the scope, then its handler requires a user caller: the box token never
//! reaches it. `FleetEnvironments` is stricter: the shared client token is refused on every method
//! with [`fleet_proto::ERR_ENV_NEEDS_USER_TOKEN`], because Environments belong to a person (ADR-0067).
//! `FleetWork` and `FleetRetro` are the same: its handlers scope every read and write to the caller.
//!
//! The admin service `FleetCapabilityAdmin` sits outside both static scopes. A request reaches
//! one of its three RPCs only with a per-user API token whose
//! user has `users.is_admin` set. The box token, `FLEET_CLIENT_TOKEN` (the `bootstrap` user,
//! never admin) and a non-admin API token get `PERMISSION_DENIED` with the fixed reason
//! [`ADMIN_REQUIRED`], and so does any admin-service path that names none of the three RPCs. A
//! bad or revoked token is `UNAUTHENTICATED` before the path is looked at.
//!
//! With a [`Users`] store the layer resolves the caller: one joined query maps an API token to
//! its user and that user's admin flag, read on every request with no cache, so a demotion bites
//! on the next call. `FLEET_CLIENT_TOKEN` maps to the `bootstrap` user and the box token carries
//! no user. The result rides the request as a [`Caller`] extension, and an admin handler
//! re-checks it with [`Caller::require_admin`]; a request with no [`Caller`] is denied there.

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
const WORK: &str = "/fleet.v1.FleetWork/";
const RETRO: &str = "/fleet.v1.FleetRetro/";
const EDIT: &str = "/fleet.v1.FleetEdit/";
const ENVIRONMENTS: &str = "/fleet.v1.FleetEnvironments/";
const HOSTS: &str = "/fleet.v1.FleetHosts/";
const BOX_TOKENS: &str = "/fleet.v1.FleetBoxTokens/";
const LAYERS: &str = fleet_proto::LAYERS_PATH;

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

/// The fixed `PERMISSION_DENIED` reason for every refusal of an admin RPC.
pub const ADMIN_REQUIRED: &str = "admin required";

/// The three admin RPC paths. An admin-service path outside this list is denied to everyone.
pub const ADMIN_RPCS: [&str; 3] = [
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

/// The one `FleetLayers` RPC that needs an admin (ADR-0081). The other layer RPCs need a
/// per-user API token.
pub const LAYER_ADMIN_RPCS: [&str; 1] = [fleet_proto::SET_PLATFORM_LAYER_PATH];

fn is_admin_path(path: &str) -> bool {
    path.starts_with(fleet_proto::CAPABILITY_ADMIN_PATH)
        || HOST_ADMIN_RPCS.contains(&path)
        || LAYER_ADMIN_RPCS.contains(&path)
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
    /// `FleetBatches`, `FleetCredentials`, `FleetRepos`, `FleetWork`, `FleetRetro`,
    /// `FleetEdit`, `FleetEnvironments`, `FleetHosts` and `FleetBoxTokens`. Every other path is denied.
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
                    || path.starts_with(WORK)
                    || path.starts_with(RETRO)
                    || path.starts_with(EDIT)
                    || path.starts_with(ENVIRONMENTS)
                    || path.starts_with(HOSTS)
                    || path.starts_with(BOX_TOKENS)
                    || path.starts_with(LAYERS)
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
        } else if path.starts_with(LAYERS) && Self::allows(scope, path) {
            Err(Status::permission_denied(
                fleet_proto::ERR_LAYERS_NEED_USER_TOKEN,
            ))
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
                        && (ADMIN_RPCS.contains(&path)
                            || HOST_ADMIN_RPCS.contains(&path)
                            || LAYER_ADMIN_RPCS.contains(&path)) =>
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
        if path.starts_with(LAYERS) && caller.is_none() {
            return Err(Status::permission_denied(
                fleet_proto::ERR_LAYERS_NEED_USER_TOKEN,
            ));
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
            let header = request
                .headers()
                .get("authorization")
                .map(HeaderValue::as_bytes);
            match auth.resolve(request.uri().path(), header).await {
                Ok(Resolved { caller, box_caller }) => {
                    if let Some(caller) = caller {
                        request.extensions_mut().insert(caller);
                    }
                    if let Some(box_caller) = box_caller {
                        request.extensions_mut().insert(box_caller);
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
