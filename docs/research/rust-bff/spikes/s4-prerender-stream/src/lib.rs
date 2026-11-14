//! Embedded prerendered SvelteKit shell served by axum.

use axum::{
    Json, Router,
    http::{HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::get,
};
use rust_embed::Embed;

mod stream;
mod ws;

pub use stream::{
    InvalidHeartbeat, MAX_DURATION, MAX_HEARTBEAT, MIN_HEARTBEAT, StreamService,
    effective_duration, effective_heartbeat,
};
pub use ws::{InvalidPolicy, WsPolicy};

/// Generated Connect and message types for `s4.v1`.
pub mod proto {
    connectrpc::include_generated!();
}

const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const NO_CACHE: &str = "no-cache";
const IMMUTABLE_PREFIX: &str = "_app/immutable/";
const API_PREFIX: &str = "api/";
const INDEX: &str = "index.html";
const FALLBACK: &str = "200.html";
const FRAME_ANCESTORS: &str = "frame-ancestors 'none'";
const META_MARKER: &str = "http-equiv=\"content-security-policy\" content=\"";
const DEFAULT_POLICY: &str = "default-src 'self'";

/// Files built by SvelteKit, embedded at compile time.
#[derive(Embed)]
#[folder = "web/build/"]
struct Build;

/// Where a request path resolves.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolution {
    /// Serve this embedded file.
    File(String),
    /// Nothing matches.
    NotFound,
}

fn has_extension(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_some_and(|name| name.contains('.'))
}

/// Resolve `path` against the files `exists` reports.
///
/// Order: exact path, `<path>.html`, `<path>/index.html`, then the SPA
/// fallback for extension-less paths. A missing file with an extension is
/// [`Resolution::NotFound`].
pub fn resolve(path: &str, exists: impl Fn(&str) -> bool) -> Resolution {
    let path = path.trim_start_matches('/');
    let trimmed = path.trim_end_matches('/');
    let candidates = if trimmed.is_empty() {
        vec![INDEX.to_owned()]
    } else if path.ends_with('/') {
        vec![format!("{trimmed}/{INDEX}")]
    } else {
        vec![
            trimmed.to_owned(),
            format!("{trimmed}.html"),
            format!("{trimmed}/{INDEX}"),
        ]
    };
    if let Some(found) = candidates.into_iter().find(|c| exists(c)) {
        return Resolution::File(found);
    }
    if !has_extension(trimmed) && exists(FALLBACK) {
        return Resolution::File(FALLBACK.to_owned());
    }
    Resolution::NotFound
}

/// Build the response policy from the CSP `<meta>` tag of a prerendered page.
///
/// The `<meta>` policy cannot carry `frame-ancestors`, so the header adds it.
/// A page without the tag gets a locked-down default.
pub fn csp_for(html: &str) -> String {
    let policy = html.find(META_MARKER).and_then(|at| {
        let rest = &html[at + META_MARKER.len()..];
        rest.find('"').map(|end| &rest[..end])
    });
    format!("{}; {FRAME_ANCESTORS}", policy.unwrap_or(DEFAULT_POLICY))
}

async fn me() -> Response {
    let mut res = Json(serde_json::json!({ "name": "Ada" })).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

async fn serve(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with(API_PREFIX) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Resolution::File(name) = resolve(path, |p| Build::get(p).is_some()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(file) = Build::get(&name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let cache = if name.starts_with(IMMUTABLE_PREFIX) {
        IMMUTABLE
    } else {
        NO_CACHE
    };
    let csp = name
        .ends_with(".html")
        .then(|| csp_for(&String::from_utf8_lossy(&file.data)));
    let mime = file.metadata.mimetype().to_owned();
    let mut res = Response::new(axum::body::Body::from(file.data.into_owned()));
    let headers = res.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    if let Ok(v) = HeaderValue::from_str(&mime) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    if let Some(Ok(v)) = csp.as_deref().map(HeaderValue::from_str) {
        headers.insert(header::CONTENT_SECURITY_POLICY, v);
    }
    res
}

/// Build the router around a stream service.
pub fn app(stream: StreamService, ws: WsPolicy) -> Router {
    let connect = connectrpc::Router::new()
        .add_service(std::sync::Arc::new(stream))
        .into_axum_service();
    Router::new()
        .route("/api/me", get(me))
        .route_service("/s4.v1.StreamService/{method}", connect)
        .merge(ws::router(ws))
        .fallback(get(serve))
}
