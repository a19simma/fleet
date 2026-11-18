//! Path proxy to the fleet-server web router for pages s4 does not serve itself.
//!
//! Ports `ui/src/lib/server/proxy.ts` with an allowlist in place of its
//! "everything not ported" rule. Every fallback path is validated before it is
//! matched, on the request target hyper already parsed into a [`Uri`]: path
//! plus query within [`MAX_PROXY_PATH`] bytes, each segment percent-decoded
//! to visible ASCII without `/`, `\` or `%` and not `.` or `..`, and no empty
//! segment but the last. The match is exact and case-sensitive per segment.
//! An HTTP/1 request in absolute form is refused. An HTTP/2 request, which
//! hyper always gives a scheme and usually an authority, passes when its
//! scheme is `http` or `https` and its authority is absent or names the
//! public origin: the host equal ignoring ASCII case, no userinfo, and the
//! port equal to the origin's, a missing port read as the origin scheme's
//! default. A refused request is 400 [`BAD_REQUEST`] and reaches neither the
//! proxy nor the shell.
//!
//! A proxied request with `Transfer-Encoding` is 411, one with a
//! `Content-Length` over [`MAX_PROXY_BODY`] is 413, and a malformed
//! `Content-Length` is 400, all before any upstream request. Every body,
//! with a `Content-Length` or without one as HTTP/2 allows, is then read
//! into memory before the upstream request starts: past [`MAX_PROXY_BODY`]
//! bytes it is 413, not read whole within [`BODY_READ_TIMEOUT`] it is 408
//! [`MESSAGE_BODY_TIMEOUT`], and a failed read is 400. So a slow upload
//! never eats into the head deadline. The web router gets
//! [`RESPONSE_HEAD_TIMEOUT`] to send its response head; past it, or when
//! the connection fails, the reply is 503 [`UPSTREAM_DOWN`]. The body then
//! streams through, and ends in an error once [`RESPONSE_IDLE_TIMEOUT`]
//! passes with no frame; it has no total deadline. The live log `Follow`
//! stream is served by s4 itself, not proxied, so its 30 s heartbeat does
//! not bear on this value. HTML replies are `no-store` and gain
//! `frame-ancestors 'none'` when the router sent no CSP; other replies keep
//! the router's `Cache-Control`. Every local reply is `no-store`.
//!
//! The page roots and every path under them, `/layers/platform` exactly,
//! `/users/<id>/capabilities`, the passkey ceremonies, `/static/passkey.js`,
//! `/static/style.css`, `/logout`, `/enroll/<code>` and `/edits/decide`, the
//! edit decision form on a proxied work page, are proxied with any method.
//! `/tokens/create`, `/tokens/revoke`, `/static/tasklog.js` and
//! `/jobs/<id>/shell/<cmd>/log` are not: only fleet-server's `/tokens` and
//! timing pages use them, and s4 serves both itself.
//!
//! A `303` to bare `/login` in reply to a `GET` or `HEAD` of a page or
//! `/enroll/<code>` becomes `/login?next=<target>`, the validated path plus
//! query percent-encoded as `encodeURIComponent` does, so the SPA sign-in
//! returns there after its own `safeNext` check. A target over
//! [`MAX_NEXT_LENGTH`] bytes keeps bare `/login`. Every other redirect passes
//! through unchanged.
//!
//! The client's `X-Forwarded-For` is replaced with the peer address, never
//! appended to, as `proxy.ts` does, so fleet-server with one trusted hop
//! keys its limiter on the client this server saw.

use std::{fmt, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    body::Body,
    extract::{ConnectInfo, Request},
    http::{
        HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, Version,
        header::{self, ACCEPT_ENCODING, CONTENT_LENGTH, TRANSFER_ENCODING},
        uri::{Authority, PathAndQuery, Scheme},
    },
    response::{IntoResponse, Response},
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use url::{Position, Url};

use crate::{
    NO_STORE,
    body_cap::{BODY_READ_TIMEOUT, MESSAGE_BODY_TIMEOUT, ReadError, read_capped},
    record_id::RecordId,
};

/// Longest request path plus query, in bytes, the server accepts on a fallback path.
pub const MAX_PROXY_PATH: usize = 4096;

/// Longest original target, in bytes, carried as `next` on a proxied redirect to `/login`.
///
/// Equals `MAX_NEXT_LENGTH` in `web/src/lib/next.ts`; a longer target redirects to bare `/login`.
pub const MAX_NEXT_LENGTH: usize = 2048;

/// Largest request body, in bytes, the proxy forwards.
pub const MAX_PROXY_BODY: usize = 64 * 1024;

/// Fixed body of the 400 for a refused path.
pub const BAD_REQUEST: &str = "Bad request";

/// Fixed body of the 503 the proxy answers when the web router is unreachable.
pub const UPSTREAM_DOWN: &str = "Fleet server is unreachable. Try again.";

/// Longest wait for the web router's response head before the proxy answers 503 [`UPSTREAM_DOWN`].
pub const RESPONSE_HEAD_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest gap between two frames of a proxied response body before the proxy ends it.
///
/// Replace it with [`WebProxy::with_idle_timeout`].
pub const RESPONSE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
];

const CLIENT_FORWARDING: [&str; 5] = [
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "forwarded",
    "x-real-ip",
];

const PAGE_ROOTS: [&str; 9] = [
    "work",
    "pitfalls",
    "profiles",
    "environments",
    "repos",
    "remotes",
    "credentials",
    "box-tokens",
    "submit",
];

const USER_PAGES: [&str; 1] = ["capabilities"];

const NEXT_KEEP: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

const CEREMONIES: [&str; 3] = ["login", "setup", "enroll"];
const STEPS: [&str; 2] = ["start", "finish"];

/// The web router URL cannot be proxied to.
#[derive(Debug, PartialEq, Eq)]
pub struct InvalidWebUrl;

impl fmt::Display for InvalidWebUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the web router URL needs an http scheme and a host")
    }
}

impl std::error::Error for InvalidWebUrl {}

/// Forwards allowlisted paths to fleet-server's web router.
#[derive(Clone, Debug)]
pub struct WebProxy {
    inner: Arc<Inner>,
    head_timeout: Duration,
    idle_timeout: Duration,
    body_read_timeout: Duration,
}

/// Host and port of the public origin, the one authority an HTTP/2 request may name.
#[derive(Clone, Debug)]
pub(crate) struct OriginHost {
    host: String,
    port: u16,
    default_port: u16,
}

impl OriginHost {
    fn new(origin: &Url) -> Option<Self> {
        let default_port = match origin.scheme() {
            "http" => 80,
            "https" => 443,
            _ => return None,
        };
        Some(Self {
            host: origin.host_str()?.to_ascii_lowercase(),
            port: origin.port_or_known_default()?,
            default_port,
        })
    }

    fn admits(&self, authority: &Authority) -> bool {
        !authority.as_str().contains('@')
            && authority.host().eq_ignore_ascii_case(&self.host)
            && authority.port_u16().unwrap_or(self.default_port) == self.port
    }
}

#[derive(Debug)]
struct Inner {
    client: Client<HttpConnector, Body>,
    origin_host: OriginHost,
    authority: Authority,
    forwarded_host: HeaderValue,
    forwarded_proto: HeaderValue,
    origin: HeaderValue,
}

#[derive(Debug, PartialEq, Eq)]
enum Route {
    Proxy,
    Shell,
}

impl WebProxy {
    /// Proxy to the `http` origin of `web`, telling it the public `origin`.
    ///
    /// Only the scheme, host and port of `web` are used, as `proxy.ts` uses
    /// `upstream.origin`.
    ///
    /// # Errors
    ///
    /// [`InvalidWebUrl`] when `web` is not `http`, `origin` is not `http` or
    /// `https`, or either URL has no host.
    pub fn new(origin: &Url, web: &Url) -> Result<Self, InvalidWebUrl> {
        if web.scheme() != "http" || web.host().is_none() {
            return Err(InvalidWebUrl);
        }
        let origin_host = OriginHost::new(origin).ok_or(InvalidWebUrl)?;
        let authority = Authority::try_from(&web[Position::BeforeHost..Position::AfterPort])
            .map_err(|_| InvalidWebUrl)?;
        let forwarded_host =
            HeaderValue::from_str(&origin[Position::BeforeHost..Position::AfterPort])
                .map_err(|_| InvalidWebUrl)?;
        let forwarded_proto = HeaderValue::from_str(origin.scheme()).map_err(|_| InvalidWebUrl)?;
        let public = HeaderValue::from_str(&origin.origin().ascii_serialization())
            .map_err(|_| InvalidWebUrl)?;
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(CONNECT_TIMEOUT));
        let client = Client::builder(TokioExecutor::new()).build(connector);
        Ok(Self {
            inner: Arc::new(Inner {
                client,
                origin_host,
                authority,
                forwarded_host,
                forwarded_proto,
                origin: public,
            }),
            head_timeout: RESPONSE_HEAD_TIMEOUT,
            idle_timeout: RESPONSE_IDLE_TIMEOUT,
            body_read_timeout: BODY_READ_TIMEOUT,
        })
    }

    /// Replace [`RESPONSE_HEAD_TIMEOUT`] with `timeout`, a test seam.
    #[must_use]
    pub const fn with_head_timeout(mut self, timeout: Duration) -> Self {
        self.head_timeout = timeout;
        self
    }

    /// Replace [`RESPONSE_IDLE_TIMEOUT`] with `timeout`, a test seam.
    #[must_use]
    pub const fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// Replace [`BODY_READ_TIMEOUT`] with `timeout` on every route, a test seam.
    #[must_use]
    pub const fn with_body_read_timeout(mut self, timeout: Duration) -> Self {
        self.body_read_timeout = timeout;
        self
    }

    pub(crate) const fn body_read_timeout(&self) -> Duration {
        self.body_read_timeout
    }

    pub(crate) fn origin(&self) -> &HeaderValue {
        &self.inner.origin
    }

    pub(crate) fn origin_host(&self) -> &OriginHost {
        &self.inner.origin_host
    }

    async fn forward(&self, req: Request) -> Response {
        let Some(peer) = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0.ip())
        else {
            return text(StatusCode::INTERNAL_SERVER_ERROR, "Internal error");
        };
        let (parts, body) = req.into_parts();
        let login = login_redirect(&parts.method, &parts.uri);
        if parts.headers.contains_key(TRANSFER_ENCODING) {
            return text(StatusCode::LENGTH_REQUIRED, "Length required");
        }
        if let Some(length) = parts.headers.get(CONTENT_LENGTH) {
            match length.to_str().ok().and_then(|v| v.parse::<usize>().ok()) {
                Some(n) if n <= MAX_PROXY_BODY => {}
                Some(_) => return text(StatusCode::PAYLOAD_TOO_LARGE, "Payload too large"),
                None => return text(StatusCode::BAD_REQUEST, BAD_REQUEST),
            }
        }
        let body = match read_capped(body, MAX_PROXY_BODY, self.body_read_timeout).await {
            Ok(bytes) => Body::from(bytes),
            Err(ReadError::TooLarge) => {
                return text(StatusCode::PAYLOAD_TOO_LARGE, "Payload too large");
            }
            Err(ReadError::TimedOut) => {
                return text(StatusCode::REQUEST_TIMEOUT, MESSAGE_BODY_TIMEOUT);
            }
            Err(ReadError::Failed) => return text(StatusCode::BAD_REQUEST, BAD_REQUEST),
        };
        let path = parts
            .uri
            .path_and_query()
            .cloned()
            .unwrap_or_else(|| PathAndQuery::from_static("/"));
        let Ok(uri) = Uri::builder()
            .scheme(Scheme::HTTP)
            .authority(self.inner.authority.clone())
            .path_and_query(path)
            .build()
        else {
            return text(StatusCode::BAD_REQUEST, BAD_REQUEST);
        };
        let mut headers = strip(&parts.headers, &CLIENT_FORWARDING);
        join_cookies(&mut headers);
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        if let Ok(peer) = HeaderValue::from_str(&peer.to_string()) {
            headers.insert(HeaderName::from_static("x-forwarded-for"), peer);
        }
        headers.insert(
            HeaderName::from_static("x-forwarded-host"),
            self.inner.forwarded_host.clone(),
        );
        headers.insert(
            HeaderName::from_static("x-forwarded-proto"),
            self.inner.forwarded_proto.clone(),
        );
        let mut out = axum::http::Request::new(body);
        *out.method_mut() = parts.method;
        *out.uri_mut() = uri;
        *out.headers_mut() = headers;
        let Ok(Ok(res)) =
            tokio::time::timeout(self.head_timeout, self.inner.client.request(out)).await
        else {
            return text(StatusCode::SERVICE_UNAVAILABLE, UPSTREAM_DOWN);
        };
        let (mut head, incoming) = res.into_parts();
        head.headers = strip(&head.headers, &[]);
        if head.status == StatusCode::SEE_OTHER
            && head
                .headers
                .get(header::LOCATION)
                .map(HeaderValue::as_bytes)
                == Some(b"/login")
            && let Some(login) = login
        {
            head.headers.insert(header::LOCATION, login);
        }
        if is_html(&head.headers) {
            head.headers
                .insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
            if !head.headers.contains_key(header::CONTENT_SECURITY_POLICY) {
                head.headers.insert(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static("frame-ancestors 'none'"),
                );
            }
        }
        Response::from_parts(head, idle_bounded(Body::new(incoming), self.idle_timeout))
    }
}

/// The proxied response body went [`RESPONSE_IDLE_TIMEOUT`] with no frame.
#[derive(Debug)]
struct IdleTimeout;

impl fmt::Display for IdleTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("proxied response body idle past its deadline")
    }
}

impl std::error::Error for IdleTimeout {}

/// `body` as a stream that yields one error and ends once `idle` passes with no frame.
///
/// `into_data_stream` yields data frames only, so response trailers are
/// dropped. The web router sends none.
fn idle_bounded(body: Body, idle: Duration) -> Body {
    let frames = body.into_data_stream();
    Body::from_stream(futures::stream::unfold(
        Some(frames),
        move |state| async move {
            let mut frames = state?;
            match tokio::time::timeout(idle, futures::StreamExt::next(&mut frames)).await {
                Ok(Some(item)) => Some((item, Some(frames))),
                Ok(None) => None,
                Err(_) => Some((Err(axum::Error::new(IdleTimeout)), None)),
            }
        },
    ))
}

fn text(status: StatusCode, body: &'static str) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, NO_STORE),
        ],
        body,
    )
        .into_response()
}

fn is_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("text/html"))
}

fn strip(source: &HeaderMap, drop: &[&str]) -> HeaderMap {
    let named: Vec<String> = source
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mut out = HeaderMap::new();
    for (name, value) in source {
        let n = name.as_str();
        if HOP_BY_HOP.contains(&n) || drop.contains(&n) || named.iter().any(|x| x == n) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// Joins every `Cookie` field into one, separated by `; `.
///
/// An HTTP/2 client may send each cookie as its own field (RFC 9113
/// section 8.2.3); the HTTP/1 upstream expects one `Cookie` line.
fn join_cookies(headers: &mut HeaderMap) {
    let mut values = headers.get_all(header::COOKIE).iter();
    let Some(first) = values.next() else {
        return;
    };
    let mut joined = first.as_bytes().to_vec();
    let mut many = false;
    for value in values {
        joined.extend_from_slice(b"; ");
        joined.extend_from_slice(value.as_bytes());
        many = true;
    }
    if !many {
        return;
    }
    if let Ok(value) = HeaderValue::from_bytes(&joined) {
        headers.insert(header::COOKIE, value);
    }
}

const fn visible(byte: u8) -> bool {
    byte.is_ascii_graphic() && !matches!(byte, b'/' | b'\\' | b'%')
}

fn target_form_ok(version: Version, uri: &Uri, origin: &OriginHost) -> bool {
    if version == Version::HTTP_2 {
        return uri
            .scheme()
            .is_none_or(|s| *s == Scheme::HTTP || *s == Scheme::HTTPS)
            && uri.authority().is_none_or(|a| origin.admits(a));
    }
    uri.scheme().is_none() && uri.authority().is_none()
}

fn classify(version: Version, uri: &Uri, origin: &OriginHost) -> Option<Route> {
    if !target_form_ok(version, uri, origin) {
        return None;
    }
    let target = uri.path_and_query().map_or("/", PathAndQuery::as_str);
    if target.len() > MAX_PROXY_PATH {
        return None;
    }
    let segments: Vec<&str> = uri.path().strip_prefix('/')?.split('/').collect();
    let last = segments.len() - 1;
    for (at, segment) in segments.iter().enumerate() {
        if segment.is_empty() {
            if at == last {
                continue;
            }
            return None;
        }
        let decoded: Vec<u8> = percent_decode_str(segment).collect();
        if !decoded.iter().all(|b| visible(*b)) || decoded == b"." || decoded == b".." {
            return None;
        }
    }
    Some(if proxied(&segments) {
        Route::Proxy
    } else {
        Route::Shell
    })
}

fn login_redirect(method: &Method, uri: &Uri) -> Option<HeaderValue> {
    if method != Method::GET && method != Method::HEAD {
        return None;
    }
    let target = uri.path_and_query().map_or("/", PathAndQuery::as_str);
    if target.len() > MAX_NEXT_LENGTH {
        return None;
    }
    let segments: Vec<&str> = uri.path().strip_prefix('/')?.split('/').collect();
    if !page(&segments) && segments.first() != Some(&"enroll") {
        return None;
    }
    let location = format!("/login?next={}", utf8_percent_encode(target, NEXT_KEEP));
    HeaderValue::from_str(&location).ok()
}

fn page(segments: &[&str]) -> bool {
    match segments {
        [root, ..] if PAGE_ROOTS.contains(root) => true,
        ["layers", "platform"] => true,
        ["users", id, user_page] => RecordId::parse(id).is_some() && USER_PAGES.contains(user_page),
        _ => false,
    }
}

fn proxied(segments: &[&str]) -> bool {
    match segments {
        _ if page(segments) => true,
        ["passkey", ceremony, step] => CEREMONIES.contains(ceremony) && STEPS.contains(step),
        ["static", "passkey.js" | "style.css"] | ["logout"] | ["edits", "decide"] => true,
        ["enroll", code] => !code.is_empty(),
        _ => false,
    }
}

pub(crate) fn is_valid_target(req: &Request, origin: &OriginHost) -> bool {
    classify(req.version(), req.uri(), origin).is_some()
}

/// 400 [`BAD_REQUEST`] as plain text, for a refused request target.
pub(crate) fn bad_target() -> Response {
    text(StatusCode::BAD_REQUEST, BAD_REQUEST)
}

/// Fallback for every path no route claims: validate, then proxy or serve the shell.
pub(crate) async fn dispatch(proxy: WebProxy, req: Request) -> Response {
    match classify(req.version(), req.uri(), proxy.origin_host()) {
        None => bad_target(),
        Some(Route::Proxy) => proxy.forward(req).await,
        Some(Route::Shell) if req.method() == Method::GET || req.method() == Method::HEAD => {
            crate::serve_shell(req.uri().clone()).await
        }
        Some(Route::Shell) => (
            StatusCode::METHOD_NOT_ALLOWED,
            [
                (header::ALLOW, "GET,HEAD"),
                (header::CACHE_CONTROL, NO_STORE),
            ],
        )
            .into_response(),
    }
}
