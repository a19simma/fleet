//! The CSRF guard on every mutating `/api/*` request.
//!
//! A request on `/api/*` with any method but `GET`, `HEAD` and `OPTIONS`
//! needs exactly one `Origin` header byte-equal to the configured origin,
//! exactly one `Content-Type` that parses as a media type with essence
//! `application/json` (ASCII case-insensitive, parameters allowed, no
//! surrounding whitespace, visible ASCII only), and exactly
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

/// The media type essence a mutating `/api/*` request's `Content-Type` must have.
pub const JSON_CONTENT_TYPE: &str = "application/json";

const API_PREFIX: &str = "/api/";

fn only<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    values.next().is_none().then_some(first)
}

/// True when `headers` hold exactly one `Origin`, byte-equal to `origin`.
pub(crate) fn origin_ok(headers: &HeaderMap, origin: &HeaderValue) -> bool {
    only(headers, &header::ORIGIN).is_some_and(|sent| sent.as_bytes() == origin.as_bytes())
}

fn content_type_ok(headers: &HeaderMap) -> bool {
    only(headers, &header::CONTENT_TYPE).is_some_and(|sent| is_json(sent.as_bytes()))
}

fn is_json(raw: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(raw) else {
        return false;
    };
    if !text.bytes().all(|b| b.is_ascii_graphic() || b == b' ') || text.trim_matches(' ') != text {
        return false;
    }
    text.parse::<mime::Mime>()
        .is_ok_and(|media| media.essence_str() == JSON_CONTENT_TYPE)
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

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, PageError>> + Send {
        std::future::ready(
            parts
                .extensions
                .get::<Self>()
                .cloned()
                .ok_or(PageError::Forbidden),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::origin_ok;
    use axum::http::{HeaderMap, HeaderValue, header};

    fn headers(values: &[&[u8]]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for v in values {
            if let Ok(v) = HeaderValue::from_bytes(v) {
                map.append(header::ORIGIN, v);
            }
        }
        map
    }

    #[test]
    fn origin_must_be_one_exact_value() {
        let want = HeaderValue::from_static("https://fleet.example");
        assert!(origin_ok(&headers(&[b"https://fleet.example"]), &want));
        let hostile: [&[&[u8]]; 19] = [
            &[],
            &[b""],
            &[b"null"],
            &[b"https://fleet.example/"],
            &[b"https://FLEET.example"],
            &[b"HTTPS://fleet.example"],
            &[b"https://fleet.example:443"],
            &[b"http://fleet.example"],
            &[b"https://fleet.example "],
            &[b" https://fleet.example"],
            &[b"https://fleet.example\t"],
            &[b"https://fleet.example.evil"],
            &[b"https://evil@fleet.example"],
            &[b"https://fleet\\example"],
            &[b"https://[::1]"],
            &[b"https://fleet.example\xc2\x85"],
            &[b"https://fleet.example\xe2\x80\xa8"],
            &[b"https://fleet.example", b"https://fleet.example"],
            &[b"https://evil.example", b"https://fleet.example"],
        ];
        for (n, case) in hostile.iter().enumerate() {
            assert!(!origin_ok(&headers(case), &want), "row {n}");
        }
    }
}
