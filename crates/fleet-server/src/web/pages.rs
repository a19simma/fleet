//! The Topcoat router: pages, the embedded assets and the passkey routes.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

use crate::cred::{CredentialService, Users};
use crate::environments::EnvironmentService;
use crate::store::Store;
use fleet_core::constant_time_eq;
use serde_json::{Value, json};
use tonic::transport::server::TcpConnectInfo;
use topcoat::{
    Result,
    context::{Cx, app_context},
    router::{
        Body, BodyLimit, HeaderMap, HeaderValue, IntoPath, Layer, LayerFuture, Next, OriginLayer,
        OriginPolicy, Path, PathBuf, PathSegment, Router, RouterBuilder, RouterBuilderDiscoverExt,
        content::{Form, Json},
        error::{bad_request, forbidden, internal_server_error, not_found, see_other},
        header, page,
        request::{extensions, headers, uri},
        response::{IntoResponse, Response, response_headers},
        route, to_bytes,
    },
    view::{View, ViewExt, view},
};
use webauthn_rs::prelude::{PublicKeyCredential, RegisterPublicKeyCredential};

use super::cli::NextPath;
use super::clientip::client_ip;
use super::credentials::{Backend, CredentialSlot};
use super::env::EnvSlot;
use super::hosts::HostSlot;
use super::jobs::ConsoleSlot;
use super::layout::{Nav, bare, page_header, shell};
use super::passkeys::{AuthError, SESSION_COOKIE, SESSION_TTL_SECS, SessionInfo, WebAuth};
use super::tokens::{TokenSlot, Tokens};
use crate::hosts::HostService;

/// Stylesheet compiled into the binary, since Topcoat's `asset!` writes beside the binary.
pub const STYLE_CSS: &str = include_str!("../../assets/ui.css");

/// URL path of the embedded stylesheet.
pub const STYLE_PATH: &str = "/static/style.css";

/// Script that drives the browser's `WebAuthn` calls, compiled into the binary.
pub const PASSKEY_JS: &str = include_str!("../../assets/passkey.js");

/// URL path of the embedded script.
pub const SCRIPT_PATH: &str = "/static/passkey.js";

/// Heading rendered by the home page.
pub const HOME_MARKER: &str = "fleet";

/// The largest request body a web route reads, in bytes, except a layer edit route,
/// which reads up to [`MAX_LAYER_FORM_BYTES`].
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// URL path of the related-origins list browsers fetch for `WebAuthn` (ADR-0042).
pub(super) const WELL_KNOWN_WEBAUTHN: &str = "/.well-known/webauthn";

/// `Cache-Control` of a served [`WELL_KNOWN_WEBAUTHN`] list; every other web response is
/// `no-store`.
pub(super) const WELL_KNOWN_CACHE_CONTROL: &str = "public, max-age=300";

/// The routes whose posts also trust the extra origins: the passkey ceremonies and
/// `/logout`. Every other route trusts the primary origin only.
pub const EXTRA_ORIGIN_SCOPES: [ExtraOriginScope; 2] = [
    ExtraOriginScope::Below("/passkey"),
    ExtraOriginScope::Exact("/logout"),
];

/// A route scope that trusts the extra origins.
///
/// The router-wide [`OriginPolicy`] exemption and the [`ScopedOrigins`] layer that replaces
/// it both come from one value, so an exemption cannot exist without its check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtraOriginScope {
    /// Every route below the prefix, such as `/passkey/login/start` below `/passkey`.
    Below(&'static str),
    /// The one route at the path.
    Exact(&'static str),
}

impl ExtraOriginScope {
    /// The path the router-wide policy exempts.
    fn exempt_path(self) -> PathBuf {
        match self {
            Self::Below(prefix) => {
                let mut path = prefix.into_path().into_owned();
                path += PathSegment::CatchAll("rest");
                path
            }
            Self::Exact(path) => path.into_path().into_owned(),
        }
    }

    /// Whether the router-wide policy exempts the request path `path`.
    #[must_use]
    pub fn covers(self, path: &str) -> bool {
        self.exempt_path().matches(path)
    }

    fn layer(self, check: OriginLayer) -> ScopedOrigins {
        let path = match self {
            Self::Below(path) | Self::Exact(path) => path,
        };
        ScopedOrigins {
            path: path.into_path().into_owned(),
            check,
        }
    }
}

/// Bytes a layer form reserves for every field other than the layer text, the CSRF token included.
pub const LAYER_FORM_FIELDS_BYTES: usize = 1024;

/// The largest request body a layer edit route reads, in bytes.
///
/// A form-encoded layer text of [`fleet_proto::MAX_LAYER_TEXT_BYTES`] bytes grows to at most
/// three times that size, so a cap-sized text plus [`LAYER_FORM_FIELDS_BYTES`] reaches the
/// handler, and the store refuses an over-cap text with its fixed message.
pub const MAX_LAYER_FORM_BYTES: usize =
    3 * fleet_proto::MAX_LAYER_TEXT_BYTES + LAYER_FORM_FIELDS_BYTES;

const CSRF_HEADER: &str = "x-csrf-token";
const SESSION_ID_LEN: usize = 64;

struct AuthSlot(Option<Arc<WebAuth>>);

pub(super) fn auth(cx: &Cx) -> Result<&WebAuth> {
    app_context::<AuthSlot>(cx)
        .0
        .as_deref()
        .ok_or_else(|| not_found().into())
}

pub(super) fn fail(err: impl Into<AuthError>) -> topcoat::Error {
    let err = err.into();
    match err {
        AuthError::Refused => bad_request("request refused").into(),
        AuthError::Internal => internal_server_error(err).into(),
    }
}

fn field<'a>(body: &'a Value, key: &str) -> Result<&'a str> {
    body.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| bad_request("invalid request").into())
}

fn registration(body: &Value) -> Result<RegisterPublicKeyCredential> {
    body.get("credential")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .ok_or_else(|| bad_request("invalid request").into())
}

fn assertion(body: &Value) -> Result<PublicKeyCredential> {
    body.get("credential")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .ok_or_else(|| bad_request("invalid request").into())
}

fn client(cx: &Cx, auth: &WebAuth) -> IpAddr {
    let peer = extensions(cx)
        .get::<TcpConnectInfo>()
        .and_then(TcpConnectInfo::remote_addr)
        .map(|addr| addr.ip());
    let forwarded: Vec<&str> = headers(cx)
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    client_ip(peer, &forwarded, auth.trusted_hops())
}

fn session_cookie(map: &HeaderMap) -> Option<&str> {
    let prefix = format!("{SESSION_COOKIE}=");
    map.get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|line| line.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(prefix.as_str()))
        .filter(|id| id.len() == SESSION_ID_LEN && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(super) async fn current(cx: &Cx, auth: &WebAuth) -> Result<Option<SessionInfo>> {
    match session_cookie(headers(cx)) {
        Some(id) => auth.session(id.as_bytes()).await.map_err(fail),
        None => Ok(None),
    }
}

pub(super) async fn signed_in(cx: &Cx, auth: &WebAuth) -> Result<SessionInfo> {
    current(cx, auth).await?.ok_or_else(|| forbidden().into())
}

pub(super) fn csrf_matches(expected: &SessionInfo, presented: Option<&str>) -> bool {
    presented.is_some_and(|token| constant_time_eq(expected.csrf.expose(), token.as_bytes()))
}

/// A session cookie value outside the cookie-octet grammar (RFC 6265 section 4.1.1).
#[derive(Debug, PartialEq, Eq)]
struct CookieValueError;

fn cookie_octet(byte: u8) -> bool {
    matches!(byte, 0x21 | 0x23..=0x2B | 0x2D..=0x3A | 0x3C..=0x5B | 0x5D..=0x7E)
}

fn cookie_header(value: &str, max_age: i64) -> Result<HeaderValue, CookieValueError> {
    if !value.bytes().all(cookie_octet) {
        return Err(CookieValueError);
    }
    let cookie = format!(
        "{SESSION_COOKIE}={value}; Path=/; Max-Age={max_age}; Secure; HttpOnly; SameSite=Strict"
    );
    HeaderValue::from_str(&cookie).map_err(|_| CookieValueError)
}

fn set_cookie(cx: &Cx, value: &str, max_age: i64) -> Result<()> {
    let cookie = cookie_header(value, max_age).map_err(|_| fail(AuthError::Internal))?;
    response_headers(cx).append(header::SET_COOKIE, cookie);
    Ok(())
}

#[page("/")]
async fn home() -> Result<impl View> {
    Ok(view! {
        bare(title: "fleet", mode: "home", wide: false, next: "",
            <h1 class="mb-3 text-sm font-bold"><span class="text-primary">"$"</span> " "(HOME_MARKER)</h1>
            <ul class="menu menu-sm w-full">
                <li><a href="/account">"Account"</a></li>
                <li><a href="/credentials">"Credentials"</a></li>
                <li><a href="/jobs">"Jobs"</a></li>
                <li><a href="/tokens">"Tokens"</a></li>
            </ul>
        )
    })
}

#[page("/login")]
async fn login_page(cx: &Cx) -> Result<impl View> {
    let auth = auth(cx)?;
    let next = NextPath::from_query(cx);
    if let Some(next) = &next
        && current(cx, auth).await?.is_some()
    {
        return Err(see_other(next.as_str()).into());
    }
    let has_next = next.is_some();
    let next_value = next
        .map(|path| path.as_str().to_owned())
        .unwrap_or_default();
    Ok(view! {
        bare(title: "fleet sign in", mode: "login", wide: false, next: next_value.as_str(),
            <h1 class="mb-3 text-sm font-bold"><span class="text-primary">"$"</span> " Sign in"</h1>
            if has_next {
                <p class="mb-3 text-xs">"Sign in to approve the CLI request."</p>
            }
            <form class="flex flex-col gap-3" id="passkey-form">
                <fieldset class="fieldset">
                    <label class="label" for="username">"Username"</label>
                    <input class="input input-sm w-full" id="username" name="username" autocomplete="username webauthn" required="">
                </fieldset>
                <button class="btn btn-primary btn-sm" type="submit">"Sign in"</button>
            </form>
            <p class="mt-3 text-xs" id="status" role="status"></p>
            <script src=(SCRIPT_PATH) defer=""></script>
        )
    })
}

#[page("/setup/{code}")]
async fn setup_page(cx: &Cx) -> Result<impl View> {
    auth(cx)?;
    Ok(view! {
        bare(title: "fleet setup", mode: "setup", wide: false, next: "",
            <h1 class="mb-3 text-sm font-bold"><span class="text-primary">"$"</span> " Create the admin"</h1>
            <form class="flex flex-col gap-3" id="passkey-form">
                <fieldset class="fieldset">
                    <label class="label" for="username">"Username"</label>
                    <input class="input input-sm w-full" id="username" name="username" autocomplete="username" required="">
                </fieldset>
                <button class="btn btn-primary btn-sm" type="submit">"Create a passkey"</button>
            </form>
            <p class="mt-3 text-xs" id="status" role="status"></p>
            <script src=(SCRIPT_PATH) defer=""></script>
        )
    })
}

#[page("/setup")]
async fn setup_password_page(cx: &Cx) -> Result<impl View> {
    auth(cx)?;
    Ok(view! {
        bare(title: "fleet setup", mode: "setup-password", wide: false, next: "",
            <h1 class="mb-3 text-sm font-bold"><span class="text-primary">"$"</span> " Create the admin"</h1>
            <form class="flex flex-col gap-3" id="passkey-form" autocomplete="off">
                <fieldset class="fieldset">
                    <label class="label" for="username">"Username"</label>
                    <input class="input input-sm w-full" id="username" name="username" autocomplete="username" required="">
                </fieldset>
                <fieldset class="fieldset">
                    <label class="label" for="password">"Setup password"</label>
                    <input class="input input-sm w-full" id="password" name="password" type="password" autocomplete="off" required="">
                </fieldset>
                <button class="btn btn-primary btn-sm" type="submit">"Create a passkey"</button>
            </form>
            <p class="mt-3 text-xs" id="status" role="status"></p>
            <script src=(SCRIPT_PATH) defer=""></script>
        )
    })
}

#[page("/enroll/{code}")]
async fn enroll_page(cx: &Cx) -> Result<impl View> {
    auth(cx)?;
    Ok(view! {
        bare(title: "fleet enrollment", mode: "enroll", wide: false, next: "",
            <h1 class="mb-3 text-sm font-bold"><span class="text-primary">"$"</span> " Create a passkey"</h1>
            <form class="flex flex-col gap-3" id="passkey-form">
                <button class="btn btn-primary btn-sm" type="submit">"Create a passkey"</button>
            </form>
            <p class="mt-3 text-xs" id="status" role="status"></p>
            <script src=(SCRIPT_PATH) defer=""></script>
        )
    })
}

#[page("/account")]
async fn account(cx: &Cx) -> Result<impl View> {
    let auth = auth(cx)?;
    let Some(session) = current(cx, auth).await? else {
        return Err(see_other("/login").into());
    };
    let csrf = String::from_utf8_lossy(session.csrf.expose()).into_owned();
    let name = session.username;
    let rows: Vec<PasskeyView> = auth
        .users()
        .list_passkeys(session.user_id)
        .await
        .map_err(fail)?
        .into_iter()
        .enumerate()
        .map(|(index, row)| PasskeyView {
            label: format!("Passkey {}", index + 1),
            id: row.id.to_string(),
            created: row.created,
            last_used: row.last_used.unwrap_or_else(|| "never".to_owned()),
        })
        .collect();
    Ok(view! {
        shell(title: "fleet account", active: Nav::Account, user: name.as_str(), csrf: csrf.as_str(), mode: "add",
            page_header(title: name.as_str(), action: None)
            <h2 class="mb-1 text-xs font-bold uppercase text-base-content/60">"Passkeys"</h2>
            <div class="overflow-x-auto">
                <table class="table table-zebra table-xs">
                    <thead>
                        <tr>
                            <th>"Name"</th>
                            <th>"Created"</th>
                            <th>"Last used"</th>
                            <th>"Actions"</th>
                        </tr>
                    </thead>
                    <tbody>
                        for row in rows {
                            <tr>
                                <td>(row.label)</td>
                                <td>(row.created)</td>
                                <td>(row.last_used)</td>
                                <td>
                                    <form method="post" action="/account/passkeys/delete">
                                        <input type="hidden" name="csrf" value=(csrf.as_str())>
                                        <input type="hidden" name="id" value=(row.id)>
                                        <button class="btn btn-outline btn-error btn-xs" type="submit">"Delete"</button>
                                    </form>
                                </td>
                            </tr>
                        }
                    </tbody>
                </table>
            </div>
            <div class="mt-3 flex flex-wrap items-center gap-2">
                <form id="passkey-form">
                    <button class="btn btn-secondary btn-sm" type="submit">"Create a passkey"</button>
                </form>
                <form method="post" action="/account/device-code">
                    <input type="hidden" name="csrf" value=(csrf.as_str())>
                    <button class="btn btn-outline btn-sm" type="submit">"Create a code for a new device"</button>
                </form>
            </div>
            <p class="mt-3 text-xs" id="status" role="status"></p>
            <script src=(SCRIPT_PATH) defer=""></script>
        )
    })
}

struct PasskeyView {
    label: String,
    id: String,
    created: String,
    last_used: String,
}

#[route(POST "/account/passkeys/delete")]
async fn delete_passkey(
    cx: &Cx,
    Form(form): Form<HashMap<String, String>>,
) -> Result<topcoat::router::error::SeeOther> {
    let auth = auth(cx)?;
    let session = signed_in(cx, auth).await?;
    if !csrf_matches(&session, form.get("csrf").map(String::as_str)) {
        return Err(forbidden().into());
    }
    let id = form
        .get("id")
        .and_then(|id| id.parse::<i64>().ok())
        .ok_or_else(|| fail(AuthError::Refused))?;
    auth.users()
        .delete_passkey(session.user_id, id)
        .await
        .map_err(fail)?;
    Ok(see_other("/account"))
}

#[page(POST "/account/device-code")]
async fn device_code(cx: &Cx, Form(form): Form<HashMap<String, String>>) -> Result<impl View> {
    let auth = auth(cx)?;
    let session = signed_in(cx, auth).await?;
    if !csrf_matches(&session, form.get("csrf").map(String::as_str)) {
        return Err(forbidden().into());
    }
    let Some(cookie) = session_cookie(headers(cx)) else {
        return Err(forbidden().into());
    };
    let code = auth
        .users()
        .new_device_code(session.user_id, cookie.as_bytes())
        .await
        .map_err(fail)?;
    let url = format!(
        "{}/enroll/{}",
        auth.origin(),
        String::from_utf8_lossy(code.expose())
    );
    let csrf = String::from_utf8_lossy(session.csrf.expose()).into_owned();
    Ok(view! {
        shell(title: "fleet new device", active: Nav::Account, user: session.username.as_str(), csrf: csrf.as_str(), mode: "device",
            page_header(title: "New device code", action: None)
            <p class="mb-3 text-xs">"Open this address on the new device. It works once and expires in 10 minutes."</p>
            <pre class="overflow-x-auto border border-base-300 bg-base-200 p-2 text-xs" id="enroll-url">(url.as_str())</pre>
        )
    })
}

#[route(GET "/static/style.css")]
async fn style() -> Result<([(header::HeaderName, &'static str); 1], &'static str)> {
    Ok(([(header::CONTENT_TYPE, "text/css")], STYLE_CSS))
}

#[route(GET "/static/passkey.js")]
async fn script() -> Result<([(header::HeaderName, &'static str); 1], &'static str)> {
    Ok(([(header::CONTENT_TYPE, "text/javascript")], PASSKEY_JS))
}

#[route(POST "/passkey/setup/start")]
async fn setup_start(cx: &Cx, Json(body): Json<Value>) -> Result<Json<Value>> {
    let auth = auth(cx)?;
    let username = field(&body, "username")?;
    let (ceremony, options) = if body.get("password").is_some() {
        auth.setup_password_start(field(&body, "password")?, username, client(cx, auth))
            .await
    } else {
        auth.setup_start(field(&body, "code")?, username).await
    }
    .map_err(fail)?;
    Ok(Json(json!({ "ceremony": ceremony, "options": options })))
}

#[route(POST "/passkey/setup/finish")]
async fn setup_finish(cx: &Cx, Json(body): Json<Value>) -> Result<Json<Value>> {
    let auth = auth(cx)?;
    let session = auth
        .setup_finish(
            field(&body, "ceremony")?,
            &registration(&body)?,
            client(cx, auth),
        )
        .await
        .map_err(fail)?;
    set_cookie(
        cx,
        &String::from_utf8_lossy(session.id.expose()),
        SESSION_TTL_SECS,
    )?;
    Ok(Json(json!({ "ok": true })))
}

#[route(POST "/passkey/enroll/start")]
async fn enroll_start(cx: &Cx, Json(body): Json<Value>) -> Result<Json<Value>> {
    let (ceremony, options) = auth(cx)?
        .enroll_start(field(&body, "code")?)
        .await
        .map_err(fail)?;
    Ok(Json(json!({ "ceremony": ceremony, "options": options })))
}

#[route(POST "/passkey/enroll/finish")]
async fn enroll_finish(cx: &Cx, Json(body): Json<Value>) -> Result<Json<Value>> {
    let session = auth(cx)?
        .enroll_finish(field(&body, "ceremony")?, &registration(&body)?)
        .await
        .map_err(fail)?;
    set_cookie(
        cx,
        &String::from_utf8_lossy(session.id.expose()),
        SESSION_TTL_SECS,
    )?;
    Ok(Json(json!({ "ok": true })))
}

#[route(POST "/passkey/login/start")]
async fn login_start(cx: &Cx, Json(body): Json<Value>) -> Result<Json<Value>> {
    let (ceremony, options) = auth(cx)?
        .login_start(field(&body, "username")?)
        .await
        .map_err(fail)?;
    Ok(Json(json!({ "ceremony": ceremony, "options": options })))
}

#[route(POST "/passkey/login/finish")]
async fn login_finish(cx: &Cx, Json(body): Json<Value>) -> Result<Json<Value>> {
    let session = auth(cx)?
        .login_finish(
            field(&body, "ceremony")?,
            &assertion(&body)?,
            session_cookie(headers(cx)).map(str::as_bytes),
        )
        .await
        .map_err(fail)?;
    set_cookie(
        cx,
        &String::from_utf8_lossy(session.id.expose()),
        SESSION_TTL_SECS,
    )?;
    Ok(Json(json!({ "ok": true })))
}

#[route(POST "/passkey/add/start")]
async fn add_start(cx: &Cx, Json(_body): Json<Value>) -> Result<Json<Value>> {
    let auth = auth(cx)?;
    let session = signed_in(cx, auth).await?;
    let presented = headers(cx)
        .get(CSRF_HEADER)
        .and_then(|value| value.to_str().ok());
    if !csrf_matches(&session, presented) {
        return Err(forbidden().into());
    }
    let (ceremony, options) = auth.add_start(session.user_id).await.map_err(fail)?;
    Ok(Json(json!({ "ceremony": ceremony, "options": options })))
}

#[route(POST "/passkey/add/finish")]
async fn add_finish(cx: &Cx, Json(body): Json<Value>) -> Result<Json<Value>> {
    let auth = auth(cx)?;
    let session = signed_in(cx, auth).await?;
    let presented = headers(cx)
        .get(CSRF_HEADER)
        .and_then(|value| value.to_str().ok());
    if !csrf_matches(&session, presented) {
        return Err(forbidden().into());
    }
    let Some(cookie) = session_cookie(headers(cx)) else {
        return Err(forbidden().into());
    };
    auth.add_finish(
        session.user_id,
        cookie.as_bytes(),
        field(&body, "ceremony")?,
        &registration(&body)?,
    )
    .await
    .map_err(fail)?;
    Ok(Json(json!({ "ok": true })))
}

#[route(GET "/.well-known/webauthn")]
async fn well_known_webauthn(cx: &Cx) -> Result<Json<Value>> {
    let auth = auth(cx)?;
    if auth.extra_origins().is_empty() {
        return Err(not_found().into());
    }
    Ok(Json(json!({ "origins": auth.extra_origins() })))
}

#[route(POST "/logout")]
async fn logout(
    cx: &Cx,
    Form(form): Form<HashMap<String, String>>,
) -> Result<topcoat::router::error::SeeOther> {
    let auth = auth(cx)?;
    let session = signed_in(cx, auth).await?;
    if !csrf_matches(&session, form.get("csrf").map(String::as_str)) {
        return Err(forbidden().into());
    }
    if let Some(id) = session_cookie(headers(cx)) {
        auth.users()
            .end_session(id.as_bytes())
            .await
            .map_err(fail)?;
    }
    set_cookie(cx, "", 0)?;
    Ok(see_other("/login"))
}

/// The web side of the server: a shared Topcoat router.
#[derive(Clone)]
pub struct Web {
    router: Arc<Router>,
}

/// The largest plain-text error body [`ErrorPages`] reads into the HTML page, in bytes.
const MAX_ERROR_TEXT_BYTES: usize = 4096;

/// Whether the request query holds `key` with exactly `value`.
pub(super) fn query_flag(cx: &Cx, key: &str, value: &str) -> bool {
    uri(cx).query().is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes()).any(|(k, v)| k == key && v == value)
    })
}

/// Renders every plain-text error response as an HTML page in the [`bare`] frame.
///
/// The page keeps the status and the response headers, and shows the status reason in
/// sentence case, the status code and the server's fixed message. The message loses a
/// leading copy of the reason when the end of text, a colon or whitespace follows it, and
/// is left out when nothing else remains; the stylesheet capitalises its first letter. A
/// message over [`MAX_ERROR_TEXT_BYTES`] is dropped. Redirects and non-text responses pass
/// through unchanged.
struct ErrorPages;

impl Layer for ErrorPages {
    fn path(&self) -> Option<&Path> {
        None
    }

    fn handle<'a>(&'a self, cx: &'a Cx, body: Body, next: Next<'a>) -> LayerFuture<'a> {
        Box::pin(async move {
            let response = match next.run(cx, body).await {
                Ok(response) => response,
                Err(error) => Err::<(), topcoat::Error>(error).into_response(cx)?,
            };
            error_page(cx, response).await
        })
    }
}

async fn error_page(cx: &Cx, response: Response) -> Result<Response> {
    let status = response.status();
    let plain = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/plain"));
    if !plain || !(status.is_client_error() || status.is_server_error()) {
        return Ok(response);
    }
    let (parts, body) = response.into_parts();
    let message = to_bytes(body, MAX_ERROR_TEXT_BYTES)
        .await
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    let reason = sentence(status.canonical_reason().unwrap_or("Error"));
    let message = error_detail(&reason, &message);
    let code = status.as_u16().to_string();
    let mut page = view! { cx =>
        (status)
        bare(title: "fleet error", mode: "", wide: false, next: "",
            <h1 class="mb-2 text-sm font-bold">(reason.as_str())</h1>
            <p id="error-status">(code.as_str())</p>
            if let Some(line) = message.as_ref() {
                <p id="error-message" class="mb-3 text-xs">(line.as_str())</p>
            }
            <a class="link link-accent inline-flex min-h-[24px] items-center text-xs" href="/">"Back to fleet"</a>
        )
    }
    .first()
    .await?
    .into_response(cx)?;
    for (name, value) in &parts.headers {
        if name != header::CONTENT_TYPE && name != header::CONTENT_LENGTH {
            page.headers_mut().append(name.clone(), value.clone());
        }
    }
    Ok(page)
}

fn sentence(text: &str) -> String {
    let lower = text.to_lowercase();
    let mut chars = lower.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn error_detail(reason: &str, message: &str) -> Option<String> {
    let trimmed = message.trim();
    let rest = trimmed
        .get(..reason.len())
        .filter(|head| head.eq_ignore_ascii_case(reason))
        .and_then(|_| trimmed.get(reason.len()..))
        .filter(|tail| {
            tail.is_empty() || tail.starts_with(':') || tail.starts_with(char::is_whitespace)
        })
        .map_or(trimmed, |tail| {
            tail.strip_prefix(':').unwrap_or(tail).trim()
        });
    (!rest.is_empty()).then(|| rest.to_owned())
}

/// Origin verification for one route prefix, trusting the primary and the extra origins.
///
/// Topcoat 0.11 holds one router-wide [`OriginPolicy`]; this layer runs the same
/// [`OriginLayer`] check on the routes under `path` only.
struct ScopedOrigins {
    path: PathBuf,
    check: OriginLayer,
}

impl Layer for ScopedOrigins {
    fn path(&self) -> Option<&Path> {
        Some(&self.path)
    }

    fn handle<'a>(&'a self, cx: &'a Cx, body: Body, next: Next<'a>) -> LayerFuture<'a> {
        self.check.handle(cx, body, next)
    }
}

/// Builds the router. Browser posts trust the primary origin of `auth` everywhere; the extra
/// origins of `auth` are trusted only on [`EXTRA_ORIGIN_SCOPES`], which the router-wide
/// policy exempts and a [`ScopedOrigins`] layer checks instead. Without `auth` no origin is
/// trusted.
fn builder(
    auth: Option<Arc<WebAuth>>,
    credentials: Option<Arc<Backend>>,
    console: Option<(Arc<Store>, Arc<Tokens>)>,
    environments: Option<EnvironmentService>,
    hosts: Option<Arc<HostService>>,
) -> Router {
    let primary: Vec<String> = auth.iter().map(|auth| auth.origin().to_owned()).collect();
    let extra: Vec<String> = auth
        .iter()
        .flat_map(|auth| auth.extra_origins().iter().cloned())
        .collect();
    let (store, tokens) = console.unzip();
    let scoped = EXTRA_ORIGIN_SCOPES.map(|scope| {
        let check = OriginLayer::new(
            OriginPolicy::new().trust_origins(primary.iter().chain(&extra).cloned()),
        );
        (scope.exempt_path(), scope.layer(check))
    });
    let (exempt, layers): (Vec<PathBuf>, Vec<ScopedOrigins>) = scoped.into_iter().unzip();
    layers
        .into_iter()
        .fold(
            Router::builder()
                .discover()
                .origin_policy(
                    OriginPolicy::new()
                        .trust_origins(primary)
                        .exempt_paths(exempt),
                )
                .layer(ErrorPages),
            RouterBuilder::layer,
        )
        .layer(BodyLimit::max(MAX_BODY_BYTES))
        .layer(BodyLimit::max(MAX_LAYER_FORM_BYTES).at(super::layers::PATH))
        .layer(BodyLimit::max(MAX_LAYER_FORM_BYTES).at(super::box_tokens::LAYER_PATH))
        .app_context(AuthSlot(auth))
        .app_context(CredentialSlot(credentials))
        .app_context(ConsoleSlot(store))
        .app_context(TokenSlot(tokens))
        .app_context(EnvSlot(environments))
        .app_context(HostSlot(hosts))
        .build()
}

impl Web {
    /// Builds the router with login turned off: pages render and the auth routes answer 404.
    #[must_use]
    pub fn new() -> Self {
        Self {
            router: Arc::new(builder(None, None, None, None, None)),
        }
    }

    /// Builds the router with passkey login. Browser posts trust the primary origin of `auth`
    /// on every route and its extra origins only on the passkey routes and `/logout`;
    /// `/.well-known/webauthn` lists the extra origins when there are any.
    #[must_use]
    pub fn with_auth(auth: WebAuth) -> Self {
        Self {
            router: Arc::new(builder(Some(Arc::new(auth)), None, None, None, None)),
        }
    }

    /// Builds the router with passkey login, the jobs and API token pages over `store`, and
    /// the credentials page when `credentials` is set.
    #[must_use]
    pub fn with_console(
        auth: WebAuth,
        credentials: Option<CredentialService>,
        store: Store,
    ) -> Self {
        Self::with_environments(auth, credentials, None, store)
    }

    /// Builds the router like [`Web::with_console`] and serves the environment pages from
    /// `environments` (ADR 0067). Without it those routes answer 404.
    #[must_use]
    pub fn with_environments(
        auth: WebAuth,
        credentials: Option<CredentialService>,
        environments: Option<EnvironmentService>,
        store: Store,
    ) -> Self {
        let hosts = match HostService::system(auth.pool().clone()) {
            Ok(hosts) => Some(hosts),
            Err(error) => {
                tracing::error!(%error, "git remotes page disabled");
                None
            }
        };
        Self::with_hosts(auth, credentials, environments, hosts, store)
    }

    /// Builds the router like [`Web::with_environments`] and serves the git remotes page from
    /// `hosts` (ADR 0068). Without it `/remotes` answers 404.
    #[must_use]
    pub fn with_hosts(
        auth: WebAuth,
        credentials: Option<CredentialService>,
        environments: Option<EnvironmentService>,
        hosts: Option<HostService>,
        store: Store,
    ) -> Self {
        let pool = auth.pool().clone();
        let backend = credentials.map(|service| {
            Arc::new(Backend {
                service,
                pool: pool.clone(),
            })
        });
        let tokens = Tokens {
            users: Users::new(pool),
        };
        Self {
            router: Arc::new(builder(
                Some(Arc::new(auth)),
                backend,
                Some((Arc::new(store), Arc::new(tokens))),
                environments,
                hosts.map(Arc::new),
            )),
        }
    }

    pub(super) fn router(&self) -> &Router {
        &self.router
    }
}

impl Default for Web {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reason_prefix_is_stripped_before_a_colon() {
        assert_eq!(
            error_detail("Bad request", "bad request: X"),
            Some("X".to_owned())
        );
        assert_eq!(error_detail("Bad request", "Bad request"), None);
        assert_eq!(
            error_detail("Bad request", "bad request missing csrf"),
            Some("missing csrf".to_owned())
        );
    }

    #[test]
    fn a_word_that_starts_with_the_reason_is_kept_whole() {
        assert_eq!(
            error_detail("Conflict", "conflicting edit, reload the page"),
            Some("conflicting edit, reload the page".to_owned())
        );
    }

    #[test]
    fn a_reason_followed_by_a_full_stop_is_kept_whole() {
        assert_eq!(
            error_detail("Not found", "Not found."),
            Some("Not found.".to_owned())
        );
    }

    #[test]
    fn hostile_cookie_values_are_refused() {
        for value in [
            "a\rb",
            "a\nb",
            "a\r\nSet-Cookie: x=y",
            "a\0b",
            "caf\u{e9}",
            "a\u{85}b",
            "a b",
            "a;b",
            "a,b",
            "a\"b",
            "a\\b",
            "a\tb",
            "a\x7fb",
        ] {
            assert_eq!(cookie_header(value, 1), Err(CookieValueError), "{value:?}");
        }
    }

    #[test]
    fn valid_cookie_values_are_built() {
        let hex = "0123456789abcdefABCDEF";
        let header = cookie_header(hex, 60).expect("hex value");
        assert_eq!(
            header.to_str().expect("ascii"),
            format!(
                "{SESSION_COOKIE}={hex}; Path=/; Max-Age=60; Secure; HttpOnly; SameSite=Strict"
            )
        );
        assert!(cookie_header("", 0).is_ok());
    }
}
