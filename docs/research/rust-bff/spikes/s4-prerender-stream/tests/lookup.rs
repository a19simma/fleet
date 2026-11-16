//! Lookup order, cache headers, CSP header and retired routes of the embedded shell.

use axum::{
    body::Body,
    http::{Request, Response, StatusCode, header},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use s4_prerender_stream::{LogLimits, Resolution, Upstream, csp_for, resolve};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

#[expect(clippy::expect_used, reason = "fixture helper outside a #[test] fn")]
fn idle_proxy() -> s4_prerender_stream::WebProxy {
    let origin = url::Url::parse("https://fleet.example").expect("origin");
    let web = url::Url::parse("http://127.0.0.1:1").expect("web");
    s4_prerender_stream::WebProxy::new(&origin, &web).expect("proxy")
}

#[expect(clippy::expect_used, reason = "fixture helper outside a #[test] fn")]
async fn get(path: &str) -> Response<Body> {
    let req = Request::builder()
        .uri(path)
        .body(Body::empty())
        .expect("valid request");
    let stream = LogLimits::default();
    let upstream = Upstream::lazy(
        "http://127.0.0.1:1",
        s4_prerender_stream::ClientToken::fixed("test-client-token").expect("valid token"),
    )
    .expect("valid uri");
    s4_prerender_stream::app(stream, upstream, idle_proxy())
        .oneshot(req)
        .await
        .expect("infallible")
}

#[expect(clippy::expect_used, reason = "fixture helper outside a #[test] fn")]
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

#[expect(clippy::expect_used, reason = "fixture helper outside a #[test] fn")]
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
    assert_eq!(found, Resolution::Shell);
}

#[test]
fn resolve_missing_with_extension_is_not_found() {
    let found = resolve("a/b.js", set(&["200.html"]));
    assert_eq!(found, Resolution::NotFound);
}

#[test]
fn resolve_dot_in_directory_name_still_falls_back() {
    let found = resolve("v1.2/page", set(&["200.html"]));
    assert_eq!(found, Resolution::Shell);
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
    assert!(text(res).await.contains("<title>Fleet</title>"));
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
async fn unknown_route_is_404_with_the_shell_and_its_headers() {
    let shell = get("/jobs/42").await;
    assert_eq!(shell.status(), StatusCode::OK);
    let want_csp = header_of(&shell, header::CONTENT_SECURITY_POLICY).to_owned();
    let want_type = header_of(&shell, header::CONTENT_TYPE).to_owned();
    let want_body = text(shell).await;
    assert!(want_csp.contains("frame-ancestors 'none'"), "{want_csp}");
    for path in [
        "/no/such/route",
        "/settings",
        "/Jobs",
        "/jobs/0",
        "/jobs/01",
        "/jobs/abc",
        "/jobs/%34%32",
        "/jobs/9223372036854775808",
        "/jobs/42/other",
        "/jobs/42/timing/x",
        "/login/x",
    ] {
        let res = get(path).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path}");
        assert_eq!(header_of(&res, header::CACHE_CONTROL), "no-cache", "{path}");
        assert_eq!(header_of(&res, header::CONTENT_TYPE), want_type, "{path}");
        assert_eq!(
            header_of(&res, header::CONTENT_SECURITY_POLICY),
            want_csp,
            "{path}"
        );
        assert_eq!(text(res).await, want_body, "{path}");
    }
}

#[tokio::test]
async fn known_spa_routes_answer_200() {
    for path in [
        "/account",
        "/boxes",
        "/jobs",
        "/jobs/",
        "/jobs/42",
        "/jobs/42?x=1",
        "/jobs/9223372036854775807",
        "/jobs/42/timing",
        "/jobs/42/timing?task=t1",
        "/account?tab=1/x",
    ] {
        assert_eq!(get(path).await.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn unknown_route_404_keeps_nosniff() {
    let res = get("/no/such/route").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(header_of(&res, header::X_CONTENT_TYPE_OPTIONS), "nosniff");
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
        assert!(csp.contains("script-src 'self' 'sha256-"), "{path}: {csp}");
        assert!(csp.contains("default-src 'self'"), "{path}: {csp}");
        assert!(csp.contains("connect-src 'self'"), "{path}: {csp}");
        assert_eq!(
            named(&csp, "frame-ancestors"),
            ["frame-ancestors 'none'"],
            "{path}: {csp}"
        );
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
    assert_eq!(get("/jobs").await.status(), StatusCode::OK);
}

#[tokio::test]
async fn unknown_api_path_is_404_not_fallback() {
    let res = get("/api/other").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

const META_HTML: &str =
    "<meta http-equiv=\"content-security-policy\" content=\"default-src 'self'; x\">";

fn directives(policy: &str) -> Vec<String> {
    policy
        .split(';')
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .collect()
}

#[test]
fn csp_for_extracts_meta_policy() {
    assert!(csp_for(META_HTML).starts_with("default-src 'self'; x; "));
}

#[test]
fn csp_for_without_meta_is_locked_down() {
    assert!(csp_for("<html></html>").starts_with("default-src 'self'; "));
}

#[test]
fn csp_for_unterminated_meta_is_locked_down() {
    let html = "<meta http-equiv=\"content-security-policy\" content=\"default-src";
    let csp = csp_for(html);
    assert!(csp.starts_with("default-src 'self'; "), "{csp}");
    assert!(!csp.contains("default-src;"), "{csp}");
}

#[test]
fn csp_for_adds_object_src_none() {
    assert!(directives(&csp_for(META_HTML)).contains(&"object-src 'none'".to_owned()));
}

#[test]
fn csp_for_adds_base_uri_none() {
    assert!(directives(&csp_for(META_HTML)).contains(&"base-uri 'none'".to_owned()));
}

#[test]
fn csp_for_adds_form_action_self() {
    assert!(directives(&csp_for(META_HTML)).contains(&"form-action 'self'".to_owned()));
}

#[test]
fn csp_for_adds_img_src_self() {
    assert!(directives(&csp_for(META_HTML)).contains(&"img-src 'self'".to_owned()));
}

#[test]
fn csp_for_adds_frame_ancestors_none() {
    assert!(directives(&csp_for(META_HTML)).contains(&"frame-ancestors 'none'".to_owned()));
}

fn named(policy: &str, name: &str) -> Vec<String> {
    directives(policy)
        .into_iter()
        .filter(|d| {
            d.split_ascii_whitespace()
                .next()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
        .collect()
}

#[test]
fn csp_for_overrides_meta_frame_ancestors() {
    let html = "<meta http-equiv=\"content-security-policy\" content=\"default-src 'self'; FRAME-ANCESTORS *\">";
    let csp = csp_for(html);
    assert_eq!(
        named(&csp, "frame-ancestors"),
        ["frame-ancestors 'none'"],
        "{csp}"
    );
}

#[test]
fn csp_for_strips_meta_report_uri() {
    let html = "<meta http-equiv=\"content-security-policy\" content=\"default-src 'self'; Report-Uri /r\">";
    let csp = csp_for(html);
    assert!(named(&csp, "report-uri").is_empty(), "{csp}");
    assert!(csp.starts_with("default-src 'self'; "), "{csp}");
}

#[test]
fn csp_for_strips_meta_sandbox() {
    let html = "<meta http-equiv=\"content-security-policy\" content=\"SANDBOX allow-scripts; default-src 'self'\">";
    let csp = csp_for(html);
    assert!(named(&csp, "sandbox").is_empty(), "{csp}");
    assert!(csp.contains("default-src 'self'"), "{csp}");
}

#[test]
fn csp_for_keeps_meta_directive_without_duplicate() {
    let html = "<meta http-equiv=\"content-security-policy\" content=\"default-src 'self'; IMG-SRC 'self' data:\">";
    let csp = csp_for(html);
    let img: Vec<String> = directives(&csp)
        .into_iter()
        .filter(|d| d.to_ascii_lowercase().starts_with("img-src"))
        .collect();
    assert_eq!(img, ["IMG-SRC 'self' data:"], "{csp}");
}

#[test]
fn csp_for_keeps_announcer_hash_only_in_style_src_attr() {
    let html = format!(
        "<meta http-equiv=\"content-security-policy\" content=\"default-src 'self'; {ANNOUNCER_STYLE_DIRECTIVE}\">"
    );
    let csp = csp_for(&html);
    let attr: Vec<String> = directives(&csp)
        .into_iter()
        .filter(|d| d.starts_with("style-src-attr"))
        .collect();
    assert_eq!(attr, [ANNOUNCER_STYLE_DIRECTIVE], "{csp}");
    assert!(!csp.contains("unsafe-inline"), "{csp}");
}

#[tokio::test]
async fn non_html_has_no_csp_header() {
    let res = get(&first_immutable().await).await;
    assert!(res.headers().get(header::CONTENT_SECURITY_POLICY).is_none());
}
