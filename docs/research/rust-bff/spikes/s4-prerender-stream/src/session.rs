//! The `/api/*` session middleware and `GET /api/session`.
//!
//! Every `/api/*` route reads the `__Host-fleet_session` cookie once,
//! validates it into a [`SessionId`], and resolves it with
//! `FleetSession.GetSession`. Handlers receive the result as a [`Session`].
//! Replies on refusal are fixed JSON bodies that never echo the cookie.
//! Like fleet-ui `getSession`, Unauthenticated, PermissionDenied and NotFound
//! mean signed out (401); every other failure is 503 with the F22 body.

use axum::{
    Json, Router,
    extract::{FromRequestParts, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
    middleware::{Next, from_fn, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Serialize;
use tonic::Code;

use crate::{
    Credentials, Csrf, PageError, SessionId, Upstream,
    account::account,
    account_write::{create_token, delete_passkey, device_code, revoke_token},
    fleet::v1::{GetSessionRequest, fleet_session_client::FleetSessionClient},
    job::{job, job_gate},
    pages::{boxes, filter_gate, jobs},
    timing::{timing, timing_gate},
};

/// Name of the browser session cookie set by fleet-server.
pub const SESSION_COOKIE: &str = "__Host-fleet_session";

const NO_STORE: HeaderValue = HeaderValue::from_static("no-store");

/// A session fleet-server confirmed for this request.
///
/// Built only by the `/api/*` middleware; extract it in a handler on a
/// route registered in [`routes`].
#[derive(Clone, Debug)]
pub struct Session {
    id: SessionId,
    username: String,
    is_admin: bool,
    csrf: Csrf,
}

impl Session {
    /// The signed-in user's name.
    pub fn username(&self) -> &str {
        &self.username
    }

    /// Whether the user is an admin. Admins are allowed (decision D4).
    pub const fn is_admin(&self) -> bool {
        self.is_admin
    }

    /// The session's own CSRF token as fleet-server reported it.
    pub const fn csrf(&self) -> &Csrf {
        &self.csrf
    }

    /// Credentials for a read RPC on behalf of this session.
    pub fn read(&self) -> Credentials {
        Credentials::Read(self.id.clone())
    }

    /// Credentials for a mutating RPC carrying the CSRF token the browser sent.
    pub fn mutation(&self, sent: Csrf) -> Credentials {
        Credentials::Mutation(self.id.clone(), sent)
    }
}

/// Why a request got no session. Carries no part of the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No valid session: no cookie, a malformed one, or fleet-server refused it.
    Unauthenticated,
    /// fleet-server did not answer in time, answered any other code, or sent an unusable reply.
    Unavailable,
}

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'static str>,
}

/// `status` with the JSON error body every local refusal shares, `no-store`.
///
/// The body is `{"error":error}`, plus `"message":message` when given.
pub(crate) fn error_json(
    status: StatusCode,
    error: &'static str,
    message: Option<&'static str>,
) -> Response {
    no_store((status, Json(ErrorBody { error, message })).into_response())
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthenticated => error_json(StatusCode::UNAUTHORIZED, "unauthenticated", None),
            Self::Unavailable => PageError::Unavailable.into_response(),
        }
    }
}

pub(crate) fn no_store(mut res: Response) -> Response {
    res.headers_mut().insert(header::CACHE_CONTROL, NO_STORE);
    res
}

const fn is_cookie_octet(b: u8) -> bool {
    matches!(b, 0x21 | 0x23..=0x2B | 0x2D..=0x3A | 0x3C..=0x5B | 0x5D..=0x7E)
}

/// Find exactly one valid session cookie across every `Cookie` header value.
///
/// Fails closed: a missing, duplicated, value-less or malformed session
/// cookie, or a value outside the RFC 6265 cookie-octet set, is
/// [`Refusal::Unauthenticated`].
///
/// # Errors
///
/// [`Refusal::Unauthenticated`] in every case above.
pub fn session_cookie<'a>(
    values: impl IntoIterator<Item = &'a [u8]>,
) -> Result<SessionId, Refusal> {
    let mut found = None;
    for value in values {
        for pair in value.split(|&b| b == b';') {
            let start = pair.iter().position(|&b| b != b' ').unwrap_or(pair.len());
            let pair = pair.get(start..).unwrap_or_default();
            let (name, raw) = match pair.iter().position(|&b| b == b'=') {
                Some(at) => pair.split_at(at),
                None => (pair, b"=".as_slice()),
            };
            if name != SESSION_COOKIE.as_bytes() {
                continue;
            }
            if found.is_some() {
                return Err(Refusal::Unauthenticated);
            }
            found = raw.get(1..);
        }
    }
    let raw = found.ok_or(Refusal::Unauthenticated)?;
    if !raw.iter().copied().all(is_cookie_octet) {
        return Err(Refusal::Unauthenticated);
    }
    let raw = std::str::from_utf8(raw).map_err(|_| Refusal::Unauthenticated)?;
    SessionId::new(raw).map_err(|_| Refusal::Unauthenticated)
}

fn from_headers(headers: &HeaderMap) -> Result<SessionId, Refusal> {
    session_cookie(
        headers
            .get_all(header::COOKIE)
            .iter()
            .map(HeaderValue::as_bytes),
    )
}

const fn refusal_for(code: Code) -> Refusal {
    match code {
        Code::Unauthenticated | Code::PermissionDenied | Code::NotFound => Refusal::Unauthenticated,
        _ => Refusal::Unavailable,
    }
}

async fn resolve(upstream: &Upstream, id: SessionId) -> Result<Session, Refusal> {
    let mut client =
        FleetSessionClient::with_interceptor(upstream.channel(), Credentials::Read(id.clone()));
    let reply = tokio::time::timeout(
        upstream.call_timeout(),
        client.get_session(GetSessionRequest {}),
    )
    .await
    .map_err(|_| Refusal::Unavailable)?
    .map_err(|status| refusal_for(status.code()))?
    .into_inner();
    let csrf = Csrf::new(&reply.csrf).map_err(|_| Refusal::Unavailable)?;
    Ok(Session {
        id,
        username: reply.username,
        is_admin: reply.is_admin,
        csrf,
    })
}

pub(crate) async fn signed_in(upstream: &Upstream, headers: &HeaderMap) -> bool {
    match from_headers(headers) {
        Ok(id) => resolve(upstream, id).await.is_ok(),
        Err(_) => false,
    }
}

async fn require(State(upstream): State<Upstream>, mut req: Request, next: Next) -> Response {
    let session = match from_headers(req.headers()) {
        Ok(id) => resolve(&upstream, id).await,
        Err(refusal) => Err(refusal),
    };
    match session {
        Ok(session) => {
            req.extensions_mut().insert(session);
            next.run(req).await
        }
        Err(refusal) => refusal.into_response(),
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Session {
    type Rejection = Refusal;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Refusal> {
        parts
            .extensions
            .get::<Self>()
            .cloned()
            .ok_or(Refusal::Unauthenticated)
    }
}

#[derive(Serialize)]
struct User<'a> {
    name: &'a str,
    #[serde(rename = "isAdmin")]
    is_admin: bool,
}

#[derive(Serialize)]
struct SessionBody<'a> {
    user: User<'a>,
    csrf: &'a str,
}

async fn session_json(session: Session) -> Response {
    let body = SessionBody {
        user: User {
            name: session.username(),
            is_admin: session.is_admin(),
        },
        csrf: session.csrf().expose(),
    };
    no_store(Json(body).into_response())
}

/// Every `/api/*` route, each behind the session middleware.
///
/// `/api/jobs` parses its filters in [`filter_gate`] first, so a hostile
/// query is 400 before the session lookup reaches fleet-server. The job
/// detail and timing routes check their id and query the same way. The
/// account writes check their input in the handler, after the session.
pub(crate) fn routes(upstream: Upstream) -> Router<Upstream> {
    let jobs = Router::new()
        .route("/api/jobs", get(jobs))
        .route_layer(from_fn_with_state(upstream.clone(), require))
        .route_layer(from_fn(filter_gate));
    let detail = Router::new()
        .route("/api/jobs/", get(job))
        .route("/api/jobs/{id}", get(job))
        .route_layer(from_fn_with_state(upstream.clone(), require))
        .route_layer(from_fn(job_gate));
    let breakdown = Router::new()
        .route("/api/jobs/{id}/timing", get(timing))
        .route_layer(from_fn_with_state(upstream.clone(), require))
        .route_layer(from_fn(timing_gate));
    Router::new()
        .route("/api/session", get(session_json))
        .route("/api/boxes", get(boxes))
        .route("/api/account", get(account))
        .route("/api/tokens", post(create_token))
        .route("/api/tokens/{id}/revoke", post(revoke_token))
        .route("/api/passkeys/{id}/delete", post(delete_passkey))
        .route("/api/device-codes", post(device_code))
        .route_layer(from_fn_with_state(upstream, require))
        .merge(jobs)
        .merge(detail)
        .merge(breakdown)
}

#[cfg(test)]
mod tests {
    use super::{Refusal, SESSION_COOKIE, session_cookie};

    struct Case {
        name: &'static str,
        values: Vec<Vec<u8>>,
    }

    fn cookie(value: &[u8]) -> Vec<u8> {
        [SESSION_COOKIE.as_bytes(), b"=", value].concat()
    }

    fn hostile() -> Vec<Case> {
        let case = |name, values| Case { name, values };
        vec![
            case("no header", vec![]),
            case("other cookie only", vec![b"theme=dark".to_vec()]),
            case("empty", vec![cookie(b"")]),
            case("over cap", vec![cookie(&[b'a'; 257])]),
            case("cr", vec![cookie(b"ab\rcd")]),
            case("lf", vec![cookie(b"ab\ncd")]),
            case("crlf", vec![cookie(b"ab\r\ncd")]),
            case("nul", vec![cookie(b"ab\0cd")]),
            case("nel", vec![cookie("ab\u{85}cd".as_bytes())]),
            case("u2028", vec![cookie("ab\u{2028}cd".as_bytes())]),
            case("non-ascii", vec![cookie("ab\u{e9}cd".as_bytes())]),
            case("invalid utf-8", vec![cookie(b"ab\xffcd")]),
            case("space", vec![cookie(b"ab cd")]),
            case("tab", vec![cookie(b"ab\tcd")]),
            case("trailing space", vec![cookie(b"abcd ")]),
            case("quoted", vec![cookie(b"\"abcd\"")]),
            case("comma", vec![cookie(b"ab,cd")]),
            case("backslash", vec![cookie(b"ab\\cd")]),
            case("missing value", vec![SESSION_COOKIE.as_bytes().to_vec()]),
            case(
                "duplicate in one header",
                vec![[cookie(b"one"), b"; ".to_vec(), cookie(b"two")].concat()],
            ),
            case(
                "duplicate across headers",
                vec![cookie(b"one"), cookie(b"two")],
            ),
            case("duplicate identical", vec![cookie(b"one"), cookie(b"one")]),
            case(
                "lowercase name",
                vec![b"__host-fleet_session=abcd".to_vec()],
            ),
            case("name suffix", vec![b"__Host-fleet_session_x=abcd".to_vec()]),
            case(
                "name with space",
                vec![b"__Host-fleet_session =abcd".to_vec()],
            ),
        ]
    }

    #[test]
    fn hostile_values_are_refused() {
        for case in hostile() {
            let got = session_cookie(case.values.iter().map(Vec::as_slice));
            assert_eq!(got.err(), Some(Refusal::Unauthenticated), "{}", case.name);
        }
    }

    #[test]
    fn legal_values_are_accepted() {
        let at_cap = cookie(&[b'~'; 256]);
        let cases: Vec<Vec<Vec<u8>>> = vec![
            vec![cookie(b"abcd")],
            vec![at_cap],
            vec![[b"a=1; ".as_slice(), &cookie(b"x"), b"; b=2"].concat()],
            vec![b"a=1".to_vec(), cookie(b"x")],
            vec![[b"a=1;".as_slice(), &cookie(b"x")].concat()],
            vec![cookie(b"Zx9-_.~+/=!#")],
        ];
        for values in cases {
            assert!(session_cookie(values.iter().map(Vec::as_slice)).is_ok());
        }
    }
}
