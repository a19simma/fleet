//! The CSRF guard on every mutating `/api/*` request.
//!
//! A request on `/api/*` with any method but `GET`, `HEAD` and `OPTIONS`
//! needs exactly one `Origin` header byte-equal to the configured origin,
//! exactly one `Content-Type` byte-equal to `application/json`, and exactly
//! one `x-csrf-token` that validates as a [`Csrf`]. A failure is 403 with
//! the fixed [`PageError::Forbidden`] body before the session lookup and
//! before routing. The guard is a second check: handlers forward the token
//! as `x-fleet-csrf` and fleet-server compares it with the session's own.

use axum::{
    extract::{FromRequestParts, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::{Csrf, PageError};

/// Request header the SPA sends its CSRF token in.
pub const CSRF_TOKEN_HEADER: &str = "x-csrf-token";

/// The one `Content-Type` value a mutating `/api/*` request may carry.
pub const JSON_CONTENT_TYPE: &str = "application/json";

const API_PREFIX: &str = "/api/";

fn only<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

fn origin_ok(headers: &HeaderMap, origin: &HeaderValue) -> bool {
    only(headers, &header::ORIGIN).is_some_and(|sent| sent.as_bytes() == origin.as_bytes())
}

fn content_type_ok(headers: &HeaderMap) -> bool {
    only(headers, &header::CONTENT_TYPE)
        .is_some_and(|sent| sent.as_bytes() == JSON_CONTENT_TYPE.as_bytes())
}

fn token(headers: &HeaderMap) -> Option<Csrf> {
    let sent = only(headers, &HeaderName::from_static(CSRF_TOKEN_HEADER))?;
    Csrf::new(sent.to_str().ok()?).ok()
}

fn is_safe(method: &Method) -> bool {
    [Method::GET, Method::HEAD, Method::OPTIONS].contains(method)
}

pub(crate) async fn guard(
    State(origin): State<HeaderValue>,
    mut req: Request,
    next: Next,
) -> Response {
    if !req.uri().path().starts_with(API_PREFIX) || is_safe(req.method()) {
        return next.run(req).await;
    }
    if !origin_ok(req.headers(), &origin) {
        return PageError::Forbidden.into_response();
    }
    if !content_type_ok(req.headers()) {
        return PageError::Forbidden.into_response();
    }
    let Some(sent) = token(req.headers()) else {
        return PageError::Forbidden.into_response();
    };
    req.extensions_mut().insert(sent);
    next.run(req).await
}

impl<S: Send + Sync> FromRequestParts<S> for Csrf {
    type Rejection = PageError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, PageError> {
        parts
            .extensions
            .get::<Self>()
            .cloned()
            .ok_or(PageError::Forbidden)
    }
}
