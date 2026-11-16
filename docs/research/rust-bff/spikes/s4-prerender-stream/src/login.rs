//! F8 `/login`: the prerendered passkey sign-in page.
//!
//! A `GET` or `HEAD` with a session fleet-server confirms is 303 to `/jobs`.
//! Every other `GET` or `HEAD` gets the prerendered page, which loads
//! `/static/passkey.js` through the proxy. A `POST` means the browser ran no
//! JavaScript, so it is 400 with fixed text, as fleet-ui's `fail(400)`.

use axum::{
    Extension,
    extract::{Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::{
    Upstream, proxy,
    session::{self, no_store},
};

/// Where a signed-in visitor of `/login` goes.
pub const SIGNED_IN_HOME: &str = "/jobs";
/// Reply to a native `POST /login`: the passkey ceremony needs JavaScript.
pub const MESSAGE_NEEDS_JS: &str = "Passkey sign-in needs JavaScript in this browser.";

pub(crate) async fn page(
    State(upstream): State<Upstream>,
    Extension(origin): Extension<proxy::OriginHost>,
    req: Request,
) -> Response {
    if !proxy::is_valid_target(&req, &origin) {
        return proxy::bad_target();
    }
    if session::signed_in(&upstream, req.headers()).await {
        return no_store(
            (StatusCode::SEE_OTHER, [(header::LOCATION, SIGNED_IN_HOME)]).into_response(),
        );
    }
    no_store(crate::serve_shell(req.uri().clone()).await)
}

pub(crate) async fn needs_js() -> Response {
    no_store((StatusCode::BAD_REQUEST, MESSAGE_NEEDS_JS).into_response())
}
