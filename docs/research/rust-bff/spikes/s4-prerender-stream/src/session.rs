//! The `/api/*` session extractor and `GET /api/session`.
//!
//! Every `/api/*` handler extracts a [`Session`]: the extractor reads the
//! `__Host-fleet_session` cookie once, validates it into a [`SessionId`],
//! and resolves it with `FleetSession.GetSession`.
//! Replies on refusal are fixed JSON bodies that never echo the cookie.
//! Like fleet-ui `getSession`, Unauthenticated, `PermissionDenied` and `NotFound`
//! mean signed out (401); every other failure is 503 with the F22 body.

use axum::{
    Json, Router,
    extract::{FromRef, FromRequestParts},
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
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
    job::job,
    pages::{boxes, jobs},
    timing::timing,
};

/// Name of the browser session cookie set by fleet-server.
pub const SESSION_COOKIE: &str = "__Host-fleet_session";

const NO_STORE: HeaderValue = HeaderValue::from_static("no-store");

/// A session fleet-server confirmed for this request.
///
/// Extracting it resolves the session cookie upstream; a refusal is the
/// [`PageError::Unauthenticated`] or [`PageError::Unavailable`] reply.
#[derive(Clone, Debug)]
pub struct Session {
    id: SessionId,
    user_id: i64,
    username: String,
    is_admin: bool,
    csrf: Csrf,
}

impl Session {
    /// The signed-in user's fleet-server id.
    pub const fn user_id(&self) -> i64 {
        self.user_id
    }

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

/// 400 `{"error":"bad request"}` with `no-store`, for a refused page request.
pub(crate) fn bad_request() -> Response {
    error_json(StatusCode::BAD_REQUEST, "bad request", None)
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
/// [`PageError::Unauthenticated`].
///
/// # Errors
///
/// [`PageError::Unauthenticated`] in every case above.
pub fn session_cookie<'a>(
    values: impl IntoIterator<Item = &'a [u8]>,
) -> Result<SessionId, PageError> {
    let mut found = None;
    for value in values {
        for pair in value.split(|&b| b == b';') {
            let start = pair.iter().position(|&b| b != b' ').unwrap_or(pair.len());
            let pair = pair.get(start..).unwrap_or_default();
            let (name, raw) = pair
                .iter()
                .position(|&b| b == b'=')
                .map_or_else(|| (pair, b"=".as_slice()), |at| pair.split_at(at));
            if name != SESSION_COOKIE.as_bytes() {
                continue;
            }
            if found.is_some() {
                return Err(PageError::Unauthenticated);
            }
            found = raw.get(1..);
        }
    }
    let raw = found.ok_or(PageError::Unauthenticated)?;
    if !raw.iter().copied().all(is_cookie_octet) {
        return Err(PageError::Unauthenticated);
    }
    let raw = std::str::from_utf8(raw).map_err(|_| PageError::Unauthenticated)?;
    SessionId::new(raw).map_err(|_| PageError::Unauthenticated)
}

fn from_headers(headers: &HeaderMap) -> Result<SessionId, PageError> {
    session_cookie(
        headers
            .get_all(header::COOKIE)
            .iter()
            .map(HeaderValue::as_bytes),
    )
}

const fn refusal_for(code: Code) -> PageError {
    match code {
        Code::Unauthenticated | Code::PermissionDenied | Code::NotFound => {
            PageError::Unauthenticated
        }
        _ => PageError::Unavailable,
    }
}

async fn resolve(upstream: &Upstream, id: SessionId) -> Result<Session, PageError> {
    let mut client = FleetSessionClient::new(upstream.intercepted(Credentials::Read(id.clone())));
    let reply = tokio::time::timeout(
        upstream.call_timeout(),
        client.get_session(GetSessionRequest {}),
    )
    .await
    .map_err(|_| PageError::Unavailable)?
    .map_err(|status| refusal_for(status.code()))?
    .into_inner();
    let csrf = Csrf::new(&reply.csrf).map_err(|_| PageError::Unavailable)?;
    Ok(Session {
        id,
        user_id: reply.user_id,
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

impl<S> FromRequestParts<S> for Session
where
    S: Send + Sync,
    Upstream: FromRef<S>,
{
    type Rejection = PageError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, PageError> {
        let id = from_headers(&parts.headers)?;
        resolve(&Upstream::from_ref(state), id).await
    }
}

#[derive(Serialize)]
struct User<'a> {
    id: String,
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
            id: session.user_id().to_string(),
            name: session.username(),
            is_admin: session.is_admin(),
        },
        csrf: session.csrf().expose(),
    };
    no_store(Json(body).into_response())
}

/// Every `/api/*` route, each handler extracting a [`Session`].
///
/// `/api/jobs`, the job detail and the timing routes extract their
/// validated query before the [`Session`], so a hostile request is 400
/// before the session lookup reaches fleet-server. The account writes check
/// their input in the handler, after the session. A method no route on a
/// matched path takes resolves the session first, then answers 405, so
/// its query is never checked and a hostile query there never gets 400.
pub(crate) fn routes() -> Router<Upstream> {
    Router::new()
        .route("/api/session", get(session_json))
        .route("/api/boxes", get(boxes))
        .route("/api/account", get(account))
        .route("/api/jobs", get(jobs))
        .route("/api/jobs/", get(job))
        .route("/api/jobs/{id}", get(job))
        .route("/api/jobs/{id}/timing", get(timing))
        .route("/api/tokens", post(create_token))
        .route("/api/tokens/{id}/revoke", post(revoke_token))
        .route("/api/passkeys/{id}/delete", post(delete_passkey))
        .route("/api/device-codes", post(device_code))
        .method_not_allowed_fallback(not_allowed)
}

async fn not_allowed(_: Session) -> StatusCode {
    StatusCode::METHOD_NOT_ALLOWED
}

#[cfg(test)]
mod tests {
    use super::{PageError, SESSION_COOKIE, session_cookie};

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
            assert_eq!(got.err(), Some(PageError::Unauthenticated), "{}", case.name);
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
