//! Path proxy to the fleet-server web router for pages s4 does not serve itself.
//!
//! Ports `ui/src/lib/server/proxy.ts` with an allowlist in place of its
//! "everything not ported" rule. Every fallback path is validated before it is
//! matched, on the request target hyper already parsed into a [`Uri`]: no
//! absolute form, path plus query within [`MAX_PROXY_PATH`] bytes, each
//! segment percent-decoded to visible ASCII without `/`, `\` or `%` and not
//! `.` or `..`, and no empty segment but the last. The match is exact and
//! case-sensitive per segment. A refused path is 400 [`BAD_REQUEST`] and
//! reaches neither the proxy nor the shell.
//!
//! The client's `X-Forwarded-For` is replaced with the peer address, never
//! appended to, as `proxy.ts` does, so fleet-server with one trusted hop
//! keys its limiter on the client this server saw.

use std::{fmt, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    body::Body,
    extract::{ConnectInfo, Request},
    http::{
        HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri,
        header::{self, ACCEPT_ENCODING, CONTENT_LENGTH, TRANSFER_ENCODING},
        uri::{Authority, PathAndQuery, Scheme},
    },
    response::{IntoResponse, Response},
};
use http_body_util::Limited;
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use percent_encoding::percent_decode_str;
use url::{Position, Url};

/// Longest request path plus query, in bytes, the server accepts on a fallback path.
pub const MAX_PROXY_PATH: usize = 4096;

/// Largest request body, in bytes, the proxy forwards.
pub const MAX_PROXY_BODY: usize = 64 * 1024;

/// Fixed body of the 400 for a refused path.
pub const BAD_REQUEST: &str = "Bad request";

/// Fixed body of the 503 the proxy answers when the web router is unreachable.
pub const UPSTREAM_DOWN: &str = "Fleet server is unreachable. Try again.";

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

const PAGE_ROOTS: [&str; 10] = [
    "work",
    "pitfalls",
    "profiles",
    "environments",
    "repos",
    "remotes",
    "credentials",
    "catalog",
    "box-tokens",
    "capabilities",
];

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
}

#[derive(Debug)]
struct Inner {
    client: Client<HttpConnector, Body>,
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
    /// [`InvalidWebUrl`] when `web` is not `http` or either URL has no host.
    pub fn new(origin: &Url, web: &Url) -> Result<Self, InvalidWebUrl> {
        if web.scheme() != "http" || web.host().is_none() || origin.host().is_none() {
            return Err(InvalidWebUrl);
        }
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
                authority,
                forwarded_host,
                forwarded_proto,
                origin: public,
            }),
        })
    }

    pub(crate) fn origin(&self) -> &HeaderValue {
        &self.inner.origin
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
        let mut out = axum::http::Request::new(Body::new(Limited::new(body, MAX_PROXY_BODY)));
        *out.method_mut() = parts.method;
        *out.uri_mut() = uri;
        *out.headers_mut() = headers;
        let Ok(res) = self.inner.client.request(out).await else {
            return text(StatusCode::SERVICE_UNAVAILABLE, UPSTREAM_DOWN);
        };
        let (mut head, incoming) = res.into_parts();
        head.headers = strip(&head.headers, &[]);
        if is_html(&head.headers) {
            head.headers
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            if !head.headers.contains_key(header::CONTENT_SECURITY_POLICY) {
                head.headers.insert(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static("frame-ancestors 'none'"),
                );
            }
        }
        Response::from_parts(head, Body::new(incoming))
    }
}

fn text(status: StatusCode, body: &'static str) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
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

const fn visible(byte: u8) -> bool {
    byte.is_ascii_graphic() && !matches!(byte, b'/' | b'\\' | b'%')
}

fn classify(uri: &Uri) -> Option<Route> {
    if uri.scheme().is_some() || uri.authority().is_some() {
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

fn proxied(segments: &[&str]) -> bool {
    match segments {
        [root, ..] if PAGE_ROOTS.contains(root) => true,
        ["passkey", ceremony, step] => CEREMONIES.contains(ceremony) && STEPS.contains(step),
        ["static", "passkey.js"] | ["logout"] => true,
        ["enroll", code] => !code.is_empty(),
        _ => false,
    }
}

pub(crate) fn is_valid_target(uri: &Uri) -> bool {
    classify(uri).is_some()
}

pub(crate) fn bad_request() -> Response {
    text(StatusCode::BAD_REQUEST, BAD_REQUEST)
}

/// Fallback for every path no route claims: validate, then proxy or serve the shell.
pub(crate) async fn dispatch(proxy: WebProxy, req: Request) -> Response {
    match classify(req.uri()) {
        None => text(StatusCode::BAD_REQUEST, BAD_REQUEST),
        Some(Route::Proxy) => proxy.forward(req).await,
        Some(Route::Shell) if req.method() == Method::GET || req.method() == Method::HEAD => {
            crate::serve(req.uri().clone()).await
        }
        Some(Route::Shell) => (
            StatusCode::METHOD_NOT_ALLOWED,
            [
                (header::ALLOW, "GET,HEAD"),
                (header::CACHE_CONTROL, "no-store"),
            ],
        )
            .into_response(),
    }
}
