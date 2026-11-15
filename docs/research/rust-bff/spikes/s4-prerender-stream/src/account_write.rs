//! F18 to F21: token, passkey and device-code writes from the account page.
//!
//! Copies the fleet-ui account form actions. Each route sits behind the CSRF
//! guard and the session middleware, forwards the guarded token with
//! [`Session::mutation`], and answers JSON with `Cache-Control: no-store`.
//! A refused input is 400 with a fixed message before any write RPC. An
//! upstream failure maps through [`PageError::from_code`] with the route's
//! fixed message, except that `InvalidArgument` is 400 as in fleet-ui and
//! `FailedPrecondition` on a passkey delete carries
//! [`MESSAGE_ONLY_PASSKEY`] at 500 (decision 3 = A). No reply echoes client
//! input or upstream status text.

use axum::{
    Extension, Json,
    body::Bytes,
    extract::State,
    http::{HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use tonic::Code;
use url::Url;

use crate::{
    Csrf, PageError, Refusal, Session, Upstream,
    fleet::v1::{
        CreateApiTokenRequest, CreateDeviceCodeRequest, DeletePasskeyRequest,
        RevokeApiTokenRequest, fleet_account_client::FleetAccountClient,
    },
    session::no_store,
};

/// Longest token label in characters, equal to fleet-server `web::tokens::MAX_LABEL_CHARS`.
pub const MAX_LABEL: usize = 64;
/// Message for a missing, empty, over-long or non-plain label (fleet-ui `LABEL_BAD`).
pub const MESSAGE_LABEL: &str = "Label is too long or empty";
/// Message when fleet-server refuses to delete the last passkey.
pub const MESSAGE_ONLY_PASSKEY: &str = "You cannot delete your only passkey.";
/// Message for any other failed token create.
pub const MESSAGE_CREATE_TOKEN: &str = "Could not create the token";
/// Message for a refused id or any failed token revoke.
pub const MESSAGE_REVOKE_TOKEN: &str = "Could not revoke the token";
/// Message for a refused id or any other failed passkey delete.
pub const MESSAGE_DELETE_PASSKEY: &str = "Could not delete the passkey";
/// Message for any failed device code request.
pub const MESSAGE_DEVICE_CODE: &str = "Could not create a device code";

const ENROLL_PATH: &str = "/enroll/";
const MAX_ID_DIGITS: usize = 19;

/// The public origin the device-code URL is built on.
#[derive(Clone, Debug)]
pub(crate) struct PublicOrigin(pub(crate) HeaderValue);

#[derive(Clone, Copy)]
struct Form {
    fallback: &'static str,
    invalid: &'static str,
    precondition: &'static str,
}

const CREATE: Form = Form {
    fallback: MESSAGE_CREATE_TOKEN,
    invalid: MESSAGE_LABEL,
    precondition: MESSAGE_CREATE_TOKEN,
};
const REVOKE: Form = Form {
    fallback: MESSAGE_REVOKE_TOKEN,
    invalid: MESSAGE_REVOKE_TOKEN,
    precondition: MESSAGE_REVOKE_TOKEN,
};
const PASSKEY: Form = Form {
    fallback: MESSAGE_DELETE_PASSKEY,
    invalid: MESSAGE_DELETE_PASSKEY,
    precondition: MESSAGE_ONLY_PASSKEY,
};
const DEVICE: Form = Form {
    fallback: MESSAGE_DEVICE_CODE,
    invalid: MESSAGE_DEVICE_CODE,
    precondition: MESSAGE_DEVICE_CODE,
};

#[derive(Serialize)]
struct ErrorBody {
    error: &'static str,
    message: &'static str,
}

fn failure(status: StatusCode, error: &'static str, message: &'static str) -> Response {
    no_store((status, Json(ErrorBody { error, message })).into_response())
}

fn bad_request(message: &'static str) -> Response {
    failure(StatusCode::BAD_REQUEST, "bad request", message)
}

fn internal(form: Form) -> Response {
    failure(StatusCode::INTERNAL_SERVER_ERROR, "internal", form.fallback)
}

fn upstream_failure(form: Form, code: Option<Code>) -> Response {
    let Some(code) = code else {
        return failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            form.fallback,
        );
    };
    let message = match code {
        Code::InvalidArgument => return bad_request(form.invalid),
        Code::FailedPrecondition => form.precondition,
        _ => form.fallback,
    };
    let page = PageError::from_code(code);
    let error = match page {
        PageError::Unauthenticated => return Refusal::Unauthenticated.into_response(),
        PageError::Forbidden => "forbidden",
        PageError::NotFound => "not found",
        PageError::Unavailable => "unavailable",
        PageError::Internal => "internal",
    };
    failure(page.status(), error, message)
}

async fn run<T>(
    limit: std::time::Duration,
    fut: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> Result<T, Option<Code>> {
    tokio::time::timeout(limit, fut)
        .await
        .map_err(|_| None)?
        .map(tonic::Response::into_inner)
        .map_err(|status| Some(status.code()))
}

fn is_js_whitespace(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

const fn is_plain(c: char) -> bool {
    !matches!(c, '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}')
}

fn label(raw: &str) -> Option<&str> {
    let label = raw.trim_matches(is_js_whitespace);
    let ok = !label.is_empty() && label.chars().count() <= MAX_LABEL && label.chars().all(is_plain);
    ok.then_some(label)
}

fn record_id(raw: &str) -> Option<i64> {
    let bytes = raw.as_bytes();
    let first = *bytes.first()?;
    let ok = (b'1'..=b'9').contains(&first)
        && bytes.len() <= MAX_ID_DIGITS
        && bytes.iter().all(u8::is_ascii_digit);
    ok.then(|| raw.parse().ok()).flatten()
}

fn segment<'a>(uri: &'a Uri, prefix: &str, suffix: &str) -> Option<&'a str> {
    uri.path().strip_prefix(prefix)?.strip_suffix(suffix)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    label: String,
}

fn create_body(body: &[u8]) -> Option<CreateBody> {
    let first = body
        .iter()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'))?;
    if *first != b'{' {
        return None;
    }
    serde_json::from_slice(body).ok()
}

#[derive(Serialize)]
struct Created<'a> {
    label: &'a str,
    secret: &'a str,
}

pub(crate) async fn create_token(
    session: Session,
    sent: Csrf,
    State(upstream): State<Upstream>,
    body: Bytes,
) -> Response {
    let Some(parsed) = create_body(&body) else {
        return bad_request(MESSAGE_LABEL);
    };
    let Some(label) = label(&parsed.label) else {
        return bad_request(MESSAGE_LABEL);
    };
    let mut client =
        FleetAccountClient::with_interceptor(upstream.channel(), session.mutation(sent));
    let request = CreateApiTokenRequest {
        label: label.to_owned(),
    };
    let reply = match run(upstream.call_timeout(), client.create_api_token(request)).await {
        Ok(reply) => reply,
        Err(code) => return upstream_failure(CREATE, code),
    };
    if reply.token.is_empty() {
        return internal(CREATE);
    }
    no_store(
        Json(Created {
            label,
            secret: &reply.token,
        })
        .into_response(),
    )
}

#[derive(Serialize)]
struct Revoked {
    revoked: bool,
}

pub(crate) async fn revoke_token(
    session: Session,
    sent: Csrf,
    State(upstream): State<Upstream>,
    uri: Uri,
) -> Response {
    let Some(id) = segment(&uri, "/api/tokens/", "/revoke").and_then(record_id) else {
        return bad_request(MESSAGE_REVOKE_TOKEN);
    };
    let mut client =
        FleetAccountClient::with_interceptor(upstream.channel(), session.mutation(sent));
    let request = RevokeApiTokenRequest { id };
    match run(upstream.call_timeout(), client.revoke_api_token(request)).await {
        Ok(_) => no_store(Json(Revoked { revoked: true }).into_response()),
        Err(code) => upstream_failure(REVOKE, code),
    }
}

#[derive(Serialize)]
struct Deleted {
    deleted: bool,
}

pub(crate) async fn delete_passkey(
    session: Session,
    sent: Csrf,
    State(upstream): State<Upstream>,
    uri: Uri,
) -> Response {
    let Some(id) = segment(&uri, "/api/passkeys/", "/delete").and_then(record_id) else {
        return bad_request(MESSAGE_DELETE_PASSKEY);
    };
    let mut client =
        FleetAccountClient::with_interceptor(upstream.channel(), session.mutation(sent));
    let request = DeletePasskeyRequest { id };
    match run(upstream.call_timeout(), client.delete_passkey(request)).await {
        Ok(_) => no_store(Json(Deleted { deleted: true }).into_response()),
        Err(code) => upstream_failure(PASSKEY, code),
    }
}

#[derive(Serialize)]
struct Device {
    url: String,
    minutes: u32,
}

const fn is_uri_component(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
        )
}

fn encode_uri_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if is_uri_component(b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn enroll_url(origin: &HeaderValue, code: &str) -> Option<String> {
    let base = Url::parse(origin.to_str().ok()?).ok()?;
    let path = format!("{ENROLL_PATH}{}", encode_uri_component(code));
    Some(base.join(&path).ok()?.into())
}

pub(crate) async fn device_code(
    session: Session,
    sent: Csrf,
    State(upstream): State<Upstream>,
    Extension(PublicOrigin(origin)): Extension<PublicOrigin>,
) -> Response {
    let mut client =
        FleetAccountClient::with_interceptor(upstream.channel(), session.mutation(sent));
    let reply = match run(
        upstream.call_timeout(),
        client.create_device_code(CreateDeviceCodeRequest {}),
    )
    .await
    {
        Ok(reply) => reply,
        Err(code) => return upstream_failure(DEVICE, code),
    };
    let Some(url) = enroll_url(&origin, &reply.code) else {
        return internal(DEVICE);
    };
    no_store(
        Json(Device {
            url,
            minutes: reply.expires_in_minutes,
        })
        .into_response(),
    )
}

#[cfg(test)]
mod tests {
    use super::{MAX_LABEL, encode_uri_component, is_js_whitespace, label, record_id};

    #[test]
    fn record_id_follows_the_fleet_ui_rule() {
        assert_eq!(record_id("1"), Some(1));
        assert_eq!(record_id("9223372036854775807"), Some(i64::MAX));
        for raw in [
            "",
            "0",
            "01",
            "+1",
            "-1",
            " 1",
            "1 ",
            "9223372036854775808",
            "99999999999999999999",
            "1\r",
            "1\u{85}",
            "\u{661}",
        ] {
            assert_eq!(record_id(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn label_counts_chars_not_bytes() {
        let wide = "\u{e9}".repeat(MAX_LABEL);
        assert_eq!(label(&wide), Some(wide.as_str()));
        assert_eq!(label(&"\u{e9}".repeat(MAX_LABEL + 1)), None);
    }

    #[test]
    fn js_whitespace_matches_ecma_262() {
        let js: Vec<char> = [
            0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x20, 0xa0, 0x1680, 0x2000, 0x2001, 0x2002, 0x2003,
            0x2004, 0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200a, 0x2028, 0x2029, 0x202f, 0x205f,
            0x3000, 0xfeff,
        ]
        .into_iter()
        .filter_map(char::from_u32)
        .collect();
        let ours: Vec<char> = ('\0'..=char::MAX)
            .filter(|&c| is_js_whitespace(c))
            .collect();
        assert_eq!(ours, js);
    }

    #[test]
    fn encode_uri_component_matches_js() {
        assert_eq!(encode_uri_component("aZ09-_.!~*'()"), "aZ09-_.!~*'()");
        assert_eq!(encode_uri_component(" /?#%&="), "%20%2F%3F%23%25%26%3D");
        assert_eq!(encode_uri_component("\u{e9}"), "%C3%A9");
    }
}
