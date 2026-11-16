//! F18 to F21: token, passkey and device-code writes against the fake upstream.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::time::Duration;

use axum::{
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use fake::{Fake, Reply};
use s4_prerender_stream::fleet::v1::{
    CreateApiTokenReply, CreateApiTokenRequest, CreateDeviceCodeReply, DeletePasskeyReply,
    DeletePasskeyRequest, GetSessionReply, RevokeApiTokenReply, RevokeApiTokenRequest,
};
use s4_prerender_stream::{
    CSRF_TOKEN_HEADER, JSON_CONTENT_TYPE, LogLimits, MAX_LABEL, MESSAGE_CREATE_TOKEN,
    MESSAGE_DELETE_PASSKEY, MESSAGE_DEVICE_CODE, MESSAGE_FORBIDDEN, MESSAGE_LABEL,
    MESSAGE_ONLY_PASSKEY, MESSAGE_REVOKE_TOKEN, Upstream, WebProxy,
};
use serde_json::{Value, json};
use tonic::{Code, transport::Channel};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
type Error = Box<dyn std::error::Error + Send + Sync>;

const OUTER: Duration = Duration::from_secs(30);
const CALL_TIMEOUT: Duration = Duration::from_millis(500);
const COOKIE: &str = "__Host-fleet_session=sid-abc123";
const ORIGIN: &str = "https://fleet.example:8443";
const TOKEN: &str = "csrf-tok";
const SECRET: &str = "fleet_tok_secret_value";

#[derive(Clone, Copy, Debug)]
enum Route {
    Create,
    Revoke,
    Passkey,
    Device,
}

impl Route {
    const ALL: [Self; 4] = [Self::Create, Self::Revoke, Self::Passkey, Self::Device];

    const fn method(self) -> &'static str {
        match self {
            Self::Create => "CreateApiToken",
            Self::Revoke => "RevokeApiToken",
            Self::Passkey => "DeletePasskey",
            Self::Device => "CreateDeviceCode",
        }
    }

    fn path(self) -> String {
        match self {
            Self::Create => "/api/tokens".to_owned(),
            Self::Revoke => "/api/tokens/7/revoke".to_owned(),
            Self::Passkey => "/api/passkeys/7/delete".to_owned(),
            Self::Device => "/api/device-codes".to_owned(),
        }
    }

    fn body(self) -> Vec<u8> {
        match self {
            Self::Create => br#"{"label":"laptop"}"#.to_vec(),
            _ => b"{}".to_vec(),
        }
    }

    const fn fallback(self) -> &'static str {
        match self {
            Self::Create => MESSAGE_CREATE_TOKEN,
            Self::Revoke => MESSAGE_REVOKE_TOKEN,
            Self::Passkey => MESSAGE_DELETE_PASSKEY,
            Self::Device => MESSAGE_DEVICE_CODE,
        }
    }
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }

    fn cache(&self) -> Option<&str> {
        self.headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
    }

    fn leaks(&self, needle: &str) -> bool {
        String::from_utf8_lossy(&self.body).contains(needle)
            || self
                .headers
                .values()
                .any(|v| String::from_utf8_lossy(v.as_bytes()).contains(needle))
    }
}

fn idle_proxy() -> Result<WebProxy, Error> {
    let origin = url::Url::parse(ORIGIN)?;
    let web = url::Url::parse("http://127.0.0.1:1")?;
    Ok(WebProxy::new(&origin, &web)?)
}

async fn signed_in() -> Result<Fake, Error> {
    let fake = Fake::start().await?;
    fake.script(
        "GetSession",
        Reply::ok(&GetSessionReply {
            user_id: 7,
            username: "simon".to_owned(),
            is_admin: false,
            csrf: TOKEN.to_owned(),
        }),
    )?;
    fake.script(
        "CreateApiToken",
        Reply::ok(&CreateApiTokenReply {
            id: 12,
            token: SECRET.to_owned(),
        }),
    )?;
    fake.script("RevokeApiToken", Reply::ok(&RevokeApiTokenReply {}))?;
    fake.script("DeletePasskey", Reply::ok(&DeletePasskeyReply {}))?;
    fake.script(
        "CreateDeviceCode",
        Reply::ok(&CreateDeviceCodeReply {
            code: "abc-123".to_owned(),
            expires_in_minutes: 10,
        }),
    )?;
    Ok(fake)
}

async fn post_with(
    fake: &Fake,
    path: &str,
    body: Vec<u8>,
    guarded: bool,
    cookie: bool,
) -> Result<Answer, Error> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        CALL_TIMEOUT,
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    );
    let stream = LogLimits::default();
    let mut req = Request::builder().method(Method::POST).uri(path);
    if cookie {
        req = req.header(header::COOKIE, COOKIE);
    }
    if guarded {
        req = req
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, JSON_CONTENT_TYPE)
            .header(CSRF_TOKEN_HEADER, TOKEN);
    }
    let req = req.body(Body::from(body))?;
    let app = s4_prerender_stream::app(stream, upstream, idle_proxy()?);
    let res = tokio::time::timeout(OUTER, app.oneshot(req)).await??;
    let status = res.status();
    let headers = res.headers().clone();
    let body = tokio::time::timeout(OUTER, axum::body::to_bytes(res.into_body(), usize::MAX))
        .await??
        .to_vec();
    Ok(Answer {
        status,
        headers,
        body,
    })
}

async fn post(fake: &Fake, path: &str, body: Vec<u8>) -> Result<Answer, Error> {
    post_with(fake, path, body, true, true).await
}

fn calls_to(fake: &Fake, method: &str) -> usize {
    fake.calls().iter().filter(|c| c.method == method).count()
}

fn bad(message: &str) -> Value {
    json!({"error": "bad request", "message": message})
}

fn label_body(label: &str) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(&json!({ "label": label }))
}

#[tokio::test]
async fn create_trims_the_label_and_returns_the_secret_once_with_no_store() -> TestResult {
    let fake = signed_in().await?;
    let got = post(&fake, "/api/tokens", label_body("  laptop  ")?).await?;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.cache(), Some("no-store"));
    assert_eq!(got.json()?, json!({"label": "laptop", "secret": SECRET}));
    let calls = fake.calls();
    let create = calls
        .iter()
        .find(|c| c.method == "CreateApiToken")
        .ok_or("no CreateApiToken call")?;
    assert_eq!(create.decode::<CreateApiTokenRequest>()?.label, "laptop");
    assert_eq!(create.csrf, [TOKEN]);
    assert_eq!(create.session, ["sid-abc123"]);
    Ok(())
}

#[tokio::test]
async fn create_refuses_hostile_labels_without_an_rpc() -> TestResult {
    let over_chars = "a".repeat(MAX_LABEL + 1);
    let over_wide = "\u{e9}".repeat(MAX_LABEL + 1);
    let cases: Vec<(&str, String)> = vec![
        ("empty", String::new()),
        ("spaces only", "   ".to_owned()),
        ("tabs and newlines only", "\t\r\n".to_owned()),
        ("inner cr", "lap\rtop".to_owned()),
        ("inner lf", "lap\ntop".to_owned()),
        ("inner crlf", "lap\r\ntop".to_owned()),
        ("inner tab", "lap\ttop".to_owned()),
        ("inner nul", "lap\0top".to_owned()),
        ("inner del", "lap\u{7f}top".to_owned()),
        ("inner c1", "lap\u{80}top".to_owned()),
        ("inner nel", "lap\u{85}top".to_owned()),
        ("trailing nel kept by js trim", "laptop\u{85}".to_owned()),
        ("leading nel kept by js trim", "\u{85}laptop".to_owned()),
        ("inner u2028", "lap\u{2028}top".to_owned()),
        ("inner u2029", "lap\u{2029}top".to_owned()),
        ("inner escape", "lap\u{1b}[31mtop".to_owned()),
        ("over cap ascii", over_chars),
        ("over cap two-byte", over_wide),
    ];
    for (name, label) in cases {
        let fake = signed_in().await?;
        let got = post(&fake, "/api/tokens", label_body(&label)?).await?;
        assert_eq!(got.status, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(got.json()?, bad(MESSAGE_LABEL), "{name}");
        assert_eq!(got.cache(), Some("no-store"), "{name}");
        assert_eq!(calls_to(&fake, "CreateApiToken"), 0, "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn create_accepts_labels_at_the_char_cap_and_trims_like_js() -> TestResult {
    let at_cap = "a".repeat(MAX_LABEL);
    let wide_at_cap = "\u{e9}".repeat(MAX_LABEL);
    let padded_at_cap = format!(" {at_cap} ");
    let cases: Vec<(&str, String, String)> = vec![
        ("ascii at cap", at_cap.clone(), at_cap.clone()),
        ("two-byte at cap", wide_at_cap.clone(), wide_at_cap),
        ("padded at cap", padded_at_cap, at_cap),
        (
            "non-ascii",
            "na\u{ef}ve \u{1f511}".to_owned(),
            "na\u{ef}ve \u{1f511}".to_owned(),
        ),
        (
            "inner space",
            "my laptop".to_owned(),
            "my laptop".to_owned(),
        ),
        (
            "edge u2028",
            "\u{2028}laptop\u{2029}".to_owned(),
            "laptop".to_owned(),
        ),
        (
            "edge bom",
            "\u{feff}laptop\u{feff}".to_owned(),
            "laptop".to_owned(),
        ),
        (
            "edge nbsp",
            "\u{a0}laptop\u{3000}".to_owned(),
            "laptop".to_owned(),
        ),
        (
            "edge crlf",
            "\r\nlaptop\r\n".to_owned(),
            "laptop".to_owned(),
        ),
        (
            "edge vt ff",
            "\u{b}laptop\u{c}".to_owned(),
            "laptop".to_owned(),
        ),
    ];
    for (name, label, sent) in cases {
        let fake = signed_in().await?;
        let got = post(&fake, "/api/tokens", label_body(&label)?).await?;
        assert_eq!(got.status, StatusCode::OK, "{name}");
        assert_eq!(got.json()?["label"], json!(sent), "{name}");
        let calls = fake.calls();
        let create = calls
            .iter()
            .find(|c| c.method == "CreateApiToken")
            .ok_or("no CreateApiToken call")?;
        assert_eq!(
            create.decode::<CreateApiTokenRequest>()?.label,
            sent,
            "{name}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn create_refuses_a_body_without_a_usable_label_field() -> TestResult {
    let cases: Vec<(&str, &[u8])> = vec![
        ("missing label", b"{}"),
        ("null label", br#"{"label":null}"#),
        ("number label", br#"{"label":7}"#),
        ("array label", br#"{"label":["a"]}"#),
        ("unknown field", br#"{"label":"a","admin":true}"#),
        ("duplicate label", br#"{"label":"a","label":"b"}"#),
        ("lone surrogate", br#"{"label":"\ud800"}"#),
        ("not json", b"label=laptop"),
        ("empty body", b""),
        ("array body", br#"["laptop"]"#),
        ("trailing garbage", br#"{"label":"a"} x"#),
        ("invalid utf-8", b"{\"label\":\"a\xff\"}"),
    ];
    for (name, body) in cases {
        let fake = signed_in().await?;
        let got = post(&fake, "/api/tokens", body.to_vec()).await?;
        assert_eq!(got.status, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(got.json()?, bad(MESSAGE_LABEL), "{name}");
        assert_eq!(calls_to(&fake, "CreateApiToken"), 0, "{name}");
        assert!(!got.leaks("laptop"), "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn create_refuses_an_empty_secret_from_upstream() -> TestResult {
    let fake = signed_in().await?;
    fake.script("CreateApiToken", Reply::Empty)?;
    let got = post(&fake, "/api/tokens", label_body("laptop")?).await?;
    assert_eq!(got.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        got.json()?,
        json!({"error": "internal", "message": MESSAGE_CREATE_TOKEN})
    );
    Ok(())
}

fn hostile_ids() -> Vec<(&'static str, &'static str)> {
    vec![
        ("zero", "0"),
        ("leading zero", "01"),
        ("double zero", "00"),
        ("plus", "+1"),
        ("minus", "-1"),
        ("i64 max plus one", "9223372036854775808"),
        ("u64 max", "18446744073709551615"),
        ("twenty digits", "10000000000000000000"),
        ("letter suffix", "1a"),
        ("hex", "0x1"),
        ("decimal point", "1.0"),
        ("percent digit", "%31"),
        ("encoded space", "%201"),
        ("trailing space", "1%20"),
        ("cr", "1%0D"),
        ("crlf", "1%0D%0A"),
        ("nel", "1%C2%85"),
        ("u2028", "1%E2%80%A8"),
        ("non-ascii digit", "%D9%A1"),
        ("fullwidth digit", "%EF%BC%91"),
        ("non-ascii letter", "%C3%A9"),
    ]
}

async fn assert_ids_refused(route: Route, template: &str) -> TestResult {
    for (name, id) in hostile_ids() {
        let fake = signed_in().await?;
        #[expect(
            clippy::literal_string_with_formatting_args,
            reason = "{id} is the path template slot"
        )]
        let path = template.replace("{id}", id);
        let got = post(&fake, &path, b"{}".to_vec()).await?;
        assert_eq!(got.status, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(got.json()?, bad(route.fallback()), "{name}");
        assert_eq!(got.cache(), Some("no-store"), "{name}");
        assert_eq!(calls_to(&fake, route.method()), 0, "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn revoke_refuses_hostile_ids_without_an_rpc() -> TestResult {
    assert_ids_refused(Route::Revoke, "/api/tokens/{id}/revoke").await
}

#[tokio::test]
async fn delete_passkey_refuses_hostile_ids_without_an_rpc() -> TestResult {
    assert_ids_refused(Route::Passkey, "/api/passkeys/{id}/delete").await
}

#[tokio::test]
async fn revoke_forwards_ids_up_to_i64_max() -> TestResult {
    for (raw, id) in [
        ("1", 1),
        ("9223372036854775807", i64::MAX),
        ("1000000000000000000", 1_000_000_000_000_000_000),
    ] {
        let fake = signed_in().await?;
        let got = post(&fake, &format!("/api/tokens/{raw}/revoke"), b"{}".to_vec()).await?;
        assert_eq!(got.status, StatusCode::OK, "{raw}");
        assert_eq!(got.cache(), Some("no-store"), "{raw}");
        assert_eq!(got.json()?, json!({"revoked": true}), "{raw}");
        let calls = fake.calls();
        let call = calls
            .iter()
            .find(|c| c.method == "RevokeApiToken")
            .ok_or("no RevokeApiToken call")?;
        assert_eq!(call.decode::<RevokeApiTokenRequest>()?.id, id, "{raw}");
        assert_eq!(call.csrf, [TOKEN], "{raw}");
    }
    Ok(())
}

#[tokio::test]
async fn delete_passkey_forwards_the_id() -> TestResult {
    let fake = signed_in().await?;
    let got = post(
        &fake,
        "/api/passkeys/9223372036854775807/delete",
        b"{}".to_vec(),
    )
    .await?;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.cache(), Some("no-store"));
    assert_eq!(got.json()?, json!({"deleted": true}));
    let calls = fake.calls();
    let call = calls
        .iter()
        .find(|c| c.method == "DeletePasskey")
        .ok_or("no DeletePasskey call")?;
    assert_eq!(call.decode::<DeletePasskeyRequest>()?.id, i64::MAX);
    assert_eq!(call.csrf, [TOKEN]);
    Ok(())
}

#[tokio::test]
async fn deleting_the_only_passkey_is_500_with_the_fleet_ui_message() -> TestResult {
    let fake = signed_in().await?;
    fake.script("DeletePasskey", Reply::Status(Code::FailedPrecondition))?;
    let got = post(&fake, "/api/passkeys/3/delete", b"{}".to_vec()).await?;
    assert_eq!(got.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        got.json()?,
        json!({"error": "internal", "message": MESSAGE_ONLY_PASSKEY})
    );
    assert_eq!(MESSAGE_ONLY_PASSKEY, "You cannot delete your only passkey.");
    assert_eq!(got.cache(), Some("no-store"));
    assert!(!got.leaks(fake::SCRIPTED));
    Ok(())
}

#[tokio::test]
async fn device_code_builds_the_enroll_url_from_the_configured_origin() -> TestResult {
    let cases = [
        ("abc-123", "https://fleet.example:8443/enroll/abc-123"),
        (
            "a b/c?d#e",
            "https://fleet.example:8443/enroll/a%20b%2Fc%3Fd%23e",
        ),
        ("x'(!)*~._", "https://fleet.example:8443/enroll/x'(!)*~._"),
        ("\u{e9}", "https://fleet.example:8443/enroll/%C3%A9"),
        ("..", "https://fleet.example:8443/"),
    ];
    for (code, url) in cases {
        let fake = signed_in().await?;
        fake.script(
            "CreateDeviceCode",
            Reply::ok(&CreateDeviceCodeReply {
                code: code.to_owned(),
                expires_in_minutes: 15,
            }),
        )?;
        let got = post(&fake, "/api/device-codes", b"{}".to_vec()).await?;
        assert_eq!(got.status, StatusCode::OK, "{code}");
        assert_eq!(got.cache(), Some("no-store"), "{code}");
        assert_eq!(got.json()?, json!({"url": url, "minutes": 15}), "{code}");
        let calls = fake.calls();
        let call = calls
            .iter()
            .find(|c| c.method == "CreateDeviceCode")
            .ok_or("no CreateDeviceCode call")?;
        assert_eq!(call.csrf, [TOKEN], "{code}");
    }
    Ok(())
}

fn expected(route: Route, code: Code) -> (StatusCode, Value) {
    let fallback = route.fallback();
    match code {
        Code::Unauthenticated => (
            StatusCode::UNAUTHORIZED,
            json!({"error": "unauthenticated"}),
        ),
        Code::InvalidArgument => {
            let message = match route {
                Route::Create => MESSAGE_LABEL,
                _ => fallback,
            };
            (StatusCode::BAD_REQUEST, bad(message))
        }
        Code::PermissionDenied => (
            StatusCode::FORBIDDEN,
            json!({"error": "forbidden", "message": fallback}),
        ),
        Code::NotFound => (
            StatusCode::NOT_FOUND,
            json!({"error": "not found", "message": fallback}),
        ),
        Code::Unavailable | Code::DeadlineExceeded => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "unavailable", "message": fallback}),
        ),
        Code::FailedPrecondition => {
            let message = match route {
                Route::Passkey => MESSAGE_ONLY_PASSKEY,
                _ => fallback,
            };
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "internal", "message": message}),
            )
        }
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "internal", "message": fallback}),
        ),
    }
}

#[tokio::test]
async fn every_upstream_code_maps_to_a_fixed_body_on_every_route() -> TestResult {
    for route in Route::ALL {
        for code in (0..=16).map(Code::from_i32) {
            let fake = signed_in().await?;
            fake.script(route.method(), Reply::Status(code))?;
            let got = post(&fake, &route.path(), route.body()).await?;
            let (status, body) = expected(route, code);
            assert_eq!(got.status, status, "{route:?} {code:?}");
            assert_eq!(got.json()?, body, "{route:?} {code:?}");
            assert_eq!(got.cache(), Some("no-store"), "{route:?} {code:?}");
            assert!(!got.leaks(fake::SCRIPTED), "{route:?} {code:?}");
            assert!(!got.leaks(SECRET), "{route:?} {code:?}");
            assert_eq!(calls_to(&fake, route.method()), 1, "{route:?} {code:?}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_slow_upstream_is_503_on_every_route() -> TestResult {
    for route in Route::ALL {
        let fake = signed_in().await?;
        fake.script(route.method(), Reply::Slow(Duration::from_secs(3)))?;
        let got = post(&fake, &route.path(), route.body()).await?;
        assert_eq!(got.status, StatusCode::SERVICE_UNAVAILABLE, "{route:?}");
        assert_eq!(
            got.json()?,
            json!({"error": "unavailable", "message": route.fallback()}),
            "{route:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn every_route_sits_behind_the_csrf_guard() -> TestResult {
    for route in Route::ALL {
        let fake = signed_in().await?;
        let got = post_with(&fake, &route.path(), route.body(), false, true).await?;
        assert_eq!(got.status, StatusCode::FORBIDDEN, "{route:?}");
        assert_eq!(
            got.json()?,
            json!({"error": "forbidden", "message": MESSAGE_FORBIDDEN}),
            "{route:?}"
        );
        assert_eq!(fake.calls().len(), 0, "{route:?}");
    }
    Ok(())
}

#[tokio::test]
async fn every_route_needs_a_session() -> TestResult {
    for route in Route::ALL {
        let fake = signed_in().await?;
        let got = post_with(&fake, &route.path(), route.body(), true, false).await?;
        assert_eq!(got.status, StatusCode::UNAUTHORIZED, "{route:?}");
        assert_eq!(
            got.json()?,
            json!({"error": "unauthenticated"}),
            "{route:?}"
        );
        assert_eq!(fake.calls().len(), 0, "{route:?}");
    }
    Ok(())
}

#[tokio::test]
async fn get_on_a_write_route_is_not_served() -> TestResult {
    for route in Route::ALL {
        let fake = signed_in().await?;
        let channel = Channel::from_shared(fake.uri())?.connect_lazy();
        let upstream = Upstream::new(
            channel,
            CALL_TIMEOUT,
            s4_prerender_stream::ClientToken::fixed("test-client-token")?,
        );
        let stream = LogLimits::default();
        let req = Request::builder()
            .uri(route.path())
            .header(header::COOKIE, COOKIE)
            .body(Body::empty())?;
        let app = s4_prerender_stream::app(stream, upstream, idle_proxy()?);
        let res = tokio::time::timeout(OUTER, app.oneshot(req)).await??;
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED, "{route:?}");
        assert_eq!(calls_to(&fake, route.method()), 0, "{route:?}");
    }
    Ok(())
}
