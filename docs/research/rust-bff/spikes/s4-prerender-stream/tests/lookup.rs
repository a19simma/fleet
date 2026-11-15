//! Lookup order, cache headers, CSP header and retired routes of the embedded shell.

use axum::{
    body::Body,
    http::{Request, Response, StatusCode, header},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use s4_prerender_stream::{Resolution, StreamService, Upstream, csp_for, resolve};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tower::ServiceExt;

fn idle_proxy() -> s4_prerender_stream::WebProxy {
    let origin = url::Url::parse("https://fleet.example").expect("origin");
    let web = url::Url::parse("http://127.0.0.1:1").expect("web");
    s4_prerender_stream::WebProxy::new(&origin, &web).expect("proxy")
}

async fn get(path: &str) -> Response<Body> {
    let req = Request::builder()
        .uri(path)
        .body(Body::empty())
        .expect("valid request");
    let stream = StreamService::new(Duration::from_secs(1)).expect("interval");
    let upstream = Upstream::lazy("http://127.0.0.1:1").expect("valid uri");
    s4_prerender_stream::app(stream, upstream, idle_proxy())
        .oneshot(req)
        .await
        .expect("infallible")
}

async fn text(res: Response<Body>) -> String {
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    String::from_utf8(bytes.to_vec()).expect("utf8")
}

fn header_of(res: &Response<Body>, name: header::HeaderName) -> &str {
    res.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

fn set(names: &'static [&'static str]) -> impl Fn(&str) -> bool {
    move |p| names.contains(&p)
}

async fn first_immutable() -> String {
    let html = text(get("/index.html").await).await;
    let start = html.find("_app/immutable/").expect("immutable link");
    let rest = &html[start..];
    let end = rest.find('"').expect("quote");
    format!("/{}", &rest[..end])
}

#[test]
fn resolve_prefers_exact_over_html() {
    let found = resolve("a", set(&["a", "a.html", "a/index.html"]));
    assert_eq!(found, Resolution::File("a".to_owned()));
}

#[test]
fn resolve_prefers_html_over_index() {
    let found = resolve("a", set(&["a.html", "a/index.html"]));
    assert_eq!(found, Resolution::File("a.html".to_owned()));
}

#[test]
fn resolve_uses_directory_index() {
    let found = resolve("a", set(&["a/index.html", "200.html"]));
    assert_eq!(found, Resolution::File("a/index.html".to_owned()));
}

#[test]
fn resolve_trailing_slash_uses_directory_index() {
    let found = resolve("a/", set(&["a/index.html", "200.html"]));
    assert_eq!(found, Resolution::File("a/index.html".to_owned()));
}

#[test]
fn resolve_ignores_leading_slash() {
    let found = resolve("/a", set(&["a.html"]));
    assert_eq!(found, Resolution::File("a.html".to_owned()));
}

#[test]
fn resolve_trailing_slash_skips_exact_and_html() {
    let found = resolve("a/", set(&["a", "a.html", "a/index.html"]));
    assert_eq!(found, Resolution::File("a/index.html".to_owned()));
}

#[test]
fn resolve_empty_path_is_index() {
    let found = resolve("", set(&["index.html"]));
    assert_eq!(found, Resolution::File("index.html".to_owned()));
}

#[test]
fn resolve_extensionless_falls_back() {
    let found = resolve("a/b", set(&["200.html"]));
    assert_eq!(found, Resolution::File("200.html".to_owned()));
}

#[test]
fn resolve_missing_with_extension_is_not_found() {
    let found = resolve("a/b.js", set(&["200.html"]));
    assert_eq!(found, Resolution::NotFound);
}

#[test]
fn resolve_dot_in_directory_name_still_falls_back() {
    let found = resolve("v1.2/page", set(&["200.html"]));
    assert_eq!(found, Resolution::File("200.html".to_owned()));
}

#[test]
fn resolve_without_fallback_file_is_not_found() {
    let found = resolve("a", set(&[]));
    assert_eq!(found, Resolution::NotFound);
}

#[tokio::test]
async fn index_serves_no_cache() {
    let res = get("/index.html").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(header_of(&res, header::CACHE_CONTROL), "no-cache");
    assert!(header_of(&res, header::CONTENT_TYPE).starts_with("text/html"));
    assert!(text(res).await.contains("Prerendered home"));
}

#[tokio::test]
async fn extensionless_path_serves_html_file() {
    let res = get("/200").await;
    assert_eq!(res.status(), StatusCode::OK);
    let via_html = text(get("/200.html").await).await;
    assert_eq!(text(res).await, via_html);
    assert_ne!(via_html, text(get("/index.html").await).await);
}

#[tokio::test]
async fn html_extension_path_serves_file() {
    let res = get("/index.html").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(header_of(&res, header::CACHE_CONTROL), "no-cache");
    assert!(header_of(&res, header::CONTENT_TYPE).starts_with("text/html"));
}

#[tokio::test]
async fn unknown_route_serves_spa_fallback() {
    let res = get("/no/such/route").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(header_of(&res, header::CACHE_CONTROL), "no-cache");
    let fallback = text(get("/200.html").await).await;
    assert_eq!(text(res).await, fallback);
}

#[tokio::test]
async fn missing_file_with_extension_is_404() {
    assert_eq!(get("/missing.png").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get("/x/missing.js").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get("/missing.html").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn missing_immutable_asset_is_404() {
    let res = get("/_app/immutable/chunks/missing.js").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn immutable_asset_is_cached_forever() {
    let res = get(&first_immutable().await).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        header_of(&res, header::CACHE_CONTROL),
        "public, max-age=31536000, immutable"
    );
    assert!(header_of(&res, header::CONTENT_TYPE).contains("javascript"));
}

#[tokio::test]
async fn non_immutable_app_file_is_no_cache() {
    let res = get("/_app/version.json").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(header_of(&res, header::CACHE_CONTROL), "no-cache");
}

#[tokio::test]
async fn html_csp_header_mirrors_meta_and_forbids_framing() {
    for path in ["/index.html", "/200", "/unknown"] {
        let res = get(path).await;
        let csp = header_of(&res, header::CONTENT_SECURITY_POLICY).to_owned();
        let body = text(res).await;
        let marker = "content-security-policy\" content=\"";
        let start = body.find(marker).expect("meta csp") + marker.len();
        let meta = &body[start..start + body[start..].find('"').expect("quote")];
        assert!(csp.starts_with(meta), "{path}: {csp} vs {meta}");
        assert!(csp.contains("frame-ancestors 'none'"), "{path}: {csp}");
        assert!(csp.contains("script-src 'self' 'sha256-"), "{path}: {csp}");
        assert!(csp.contains("default-src 'self'"), "{path}: {csp}");
        assert!(csp.contains("connect-src 'self'"), "{path}: {csp}");
    }
}

const ANNOUNCER_STYLE_DIRECTIVE: &str =
    "style-src-attr 'unsafe-hashes' 'sha256-S8qMpvofolR8Mpjy4kQvEm7m1q8clzU4dfDH0AmvZjo='";

#[tokio::test]
async fn html_csp_permits_announcer_style_hash_without_unsafe_inline() {
    for path in ["/index.html", "/200", "/unknown"] {
        let res = get(path).await;
        let csp = header_of(&res, header::CONTENT_SECURITY_POLICY).to_owned();
        assert!(csp.contains(ANNOUNCER_STYLE_DIRECTIVE), "{path}: {csp}");
        assert!(!csp.contains("unsafe-inline"), "{path}: {csp}");
    }
}

#[tokio::test]
async fn csp_hash_matches_inline_script() {
    for path in ["/index.html", "/200", "/unknown"] {
        let res = get(path).await;
        let csp = header_of(&res, header::CONTENT_SECURITY_POLICY).to_owned();
        let body = text(res).await;
        let open = body.find("<script>").expect("script") + "<script>".len();
        let close = body.find("</script>").expect("close");
        let digest = Sha256::digest(&body.as_bytes()[open..close]);
        let token = format!("'sha256-{}'", STANDARD.encode(digest));
        assert!(csp.contains(&token), "{path}: {token} not in {csp}");
    }
}

#[tokio::test]
async fn removed_routes_are_404() {
    for path in ["/ws", "/api/me", "/me", "/stream", "/me/", "/stream/"] {
        assert_eq!(get(path).await.status(), StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(get("/no/such/route").await.status(), StatusCode::OK);
}

#[tokio::test]
async fn unknown_api_path_is_404_not_fallback() {
    let res = get("/api/other").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[test]
fn csp_for_extracts_meta_policy() {
    let html = "<meta http-equiv=\"content-security-policy\" content=\"default-src 'self'; x\">";
    assert_eq!(
        csp_for(html),
        "default-src 'self'; x; frame-ancestors 'none'"
    );
}

#[test]
fn csp_for_without_meta_is_locked_down() {
    assert_eq!(
        csp_for("<html></html>"),
        "default-src 'self'; frame-ancestors 'none'"
    );
}

#[test]
fn csp_for_unterminated_meta_is_locked_down() {
    let html = "<meta http-equiv=\"content-security-policy\" content=\"default-src";
    assert_eq!(csp_for(html), "default-src 'self'; frame-ancestors 'none'");
}

#[tokio::test]
async fn non_html_has_no_csp_header() {
    let res = get(&first_immutable().await).await;
    assert!(res.headers().get(header::CONTENT_SECURITY_POLICY).is_none());
}
