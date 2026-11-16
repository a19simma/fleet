//! Header behaviour of the embedded SPA router.

use axum::{
    body::Body,
    http::{Request, Response, StatusCode, header},
};
use tower::ServiceExt;

async fn get(path: &str, etag: Option<&str>) -> Response<Body> {
    let mut req = Request::builder().uri(path);
    if let Some(e) = etag {
        req = req.header(header::IF_NONE_MATCH, e);
    }
    let req = req.body(Body::empty()).expect("valid request");
    s1_embed::app().oneshot(req).await.expect("infallible")
}

fn header_of<'a>(res: &'a Response<Body>, name: header::HeaderName) -> &'a str {
    res.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

async fn first_asset() -> String {
    let res = get("/", None).await;
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    let html = String::from_utf8(bytes.to_vec()).expect("utf8");
    let start = html.find("/assets/").expect("asset link");
    let rest = &html[start..];
    let end = rest.find('"').expect("quote");
    rest[..end].to_owned()
}

#[tokio::test]
async fn index_is_no_cache() {
    let res = get("/", None).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(header_of(&res, header::CACHE_CONTROL), "no-cache");
}

#[tokio::test]
async fn unknown_route_falls_back_to_index() {
    let res = get("/about", None).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(header_of(&res, header::CACHE_CONTROL), "no-cache");
    assert!(header_of(&res, header::CONTENT_TYPE).starts_with("text/html"));
}

#[tokio::test]
async fn hashed_asset_is_immutable() {
    let res = get(&first_asset().await, None).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        header_of(&res, header::CACHE_CONTROL),
        "public, max-age=31536000, immutable"
    );
}

#[tokio::test]
async fn matching_etag_returns_304() {
    let path = first_asset().await;
    let first = get(&path, None).await;
    let etag = header_of(&first, header::ETAG).to_owned();
    assert!(!etag.is_empty());
    let second = get(&path, Some(&etag)).await;
    assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
    let stale = get(&path, Some("\"nope\"")).await;
    assert_eq!(stale.status(), StatusCode::OK);
}

#[tokio::test]
async fn missing_asset_is_404() {
    let res = get("/assets/missing-abc.js", None).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let res = get("/nope.png", None).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}
