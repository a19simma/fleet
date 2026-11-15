//! `X-Content-Type-Options` and `Strict-Transport-Security` on every reply.
//!
//! The outermost layer, so it covers embedded files, JSON, local errors and
//! proxied replies alike. `nosniff` is set on every reply, replacing any
//! value an inner handler or the upstream sent. HSTS [`HSTS`] is set,
//! replacing any upstream value, only when the public origin is `https`;
//! under an `http` origin any upstream HSTS is removed, since browsers
//! ignore it over plain HTTP and this server alone decides the policy.

use axum::{
    extract::{Request, State},
    http::{HeaderValue, header},
    middleware::Next,
    response::Response,
};

/// `Strict-Transport-Security` value sent when the public origin is `https`.
pub const HSTS: &str = "max-age=31536000";

pub(crate) async fn apply(State(https): State<bool>, req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if https {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static(HSTS),
        );
    } else {
        headers.remove(header::STRICT_TRANSPORT_SECURITY);
    }
    res
}
