//! F8 `/login`: the prerendered passkey sign-in page.
//!
//! A `GET` or `HEAD` with a session fleet-server confirms is 303 to `/jobs`.
//! Every other `GET` or `HEAD` gets the prerendered page, which loads
//! `/static/passkey.js` through the proxy. A `POST` means the browser ran no
//! JavaScript, so it is 400 with fixed text, as fleet-ui's `fail(400)`.

use axum::{
    Extension,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::{Upstream, proxy, session};

/// Where a signed-in visitor of `/login` goes.
pub const SIGNED_IN_HOME: &str = "/jobs";
/// Reply to a native `POST /login`: the passkey ceremony needs JavaScript.
pub const MESSAGE_NEEDS_JS: &str = "Passkey sign-in needs JavaScript in this browser.";

const NO_STORE: HeaderValue = HeaderValue::from_static("no-store");

pub(crate) async fn page(
    State(upstream): State<Upstream>,
    Extension(origin): Extension<proxy::OriginHost>,
    req: Request,
) -> Response {
    if !proxy::is_valid_target(&req, &origin) {
        return proxy::bad_request();
    }
    if session::signed_in(&upstream, req.headers()).await {
        let mut res = (StatusCode::SEE_OTHER, [(header::LOCATION, SIGNED_IN_HOME)]).into_response();
        res.headers_mut().insert(header::CACHE_CONTROL, NO_STORE);
        return res;
    }
    let mut res = crate::serve_shell(req.uri().clone()).await;
    res.headers_mut().insert(header::CACHE_CONTROL, NO_STORE);
    res
}

pub(crate) async fn needs_js() -> Response {
    let mut res = (StatusCode::BAD_REQUEST, MESSAGE_NEEDS_JS).into_response();
    res.headers_mut().insert(header::CACHE_CONTROL, NO_STORE);
    res
}
