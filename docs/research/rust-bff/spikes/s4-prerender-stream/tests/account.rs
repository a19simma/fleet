//! F17 `GET /api/account`: tokens and passkeys loaded in parallel, against the fake upstream.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::time::{Duration, Instant};

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use fake::{Fake, Reply};
use s4_prerender_stream::fleet::v1::{
    ApiTokenInfo, GetSessionReply, ListApiTokensReply, ListPasskeysReply, PasskeyInfo,
};
use s4_prerender_stream::{
    MESSAGE_FORBIDDEN, MESSAGE_INTERNAL, MESSAGE_NOT_FOUND, MESSAGE_UNAVAILABLE, StreamService,
    Upstream, WebProxy,
};
use serde_json::{Value, json};
use tonic::{Code, transport::Channel};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Error = Box<dyn std::error::Error>;

const OUTER: Duration = Duration::from_secs(30);
const CALL_TIMEOUT: Duration = Duration::from_millis(500);
const COOKIE: &str = "__Host-fleet_session=sid-abc123";
const ACCOUNT: &str = "/api/account";
const TOKENS: &str = "ListApiTokens";
const PASSKEYS: &str = "ListPasskeys";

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
}

fn idle_proxy() -> Result<WebProxy, Error> {
    let origin = url::Url::parse("https://fleet.example")?;
    let web = url::Url::parse("http://127.0.0.1:1")?;
    Ok(WebProxy::new(&origin, &web)?)
}

async fn signed_in_fake() -> Result<Fake, Error> {
    let fake = Fake::start().await?;
    fake.script(
        "GetSession",
        Reply::ok(&GetSessionReply {
            user_id: 7,
            username: "simon".to_owned(),
            is_admin: false,
            csrf: "csrf-tok".to_owned(),
        }),
    )?;
    Ok(fake)
}

async fn send_with(fake: &Fake, call_timeout: Duration) -> Result<Answer, Error> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(channel, call_timeout);
    let stream = StreamService::new(Duration::from_secs(1))?;
    let req = Request::builder()
        .uri(ACCOUNT)
        .header(header::COOKIE, COOKIE)
        .body(Body::empty())?;
    let res = tokio::time::timeout(
        OUTER,
        s4_prerender_stream::app(stream, upstream, idle_proxy()?).oneshot(req),
    )
    .await??;
    let status = res.status();
    let headers = res.headers().clone();
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await?
        .to_vec();
    Ok(Answer {
        status,
        headers,
        body,
    })
}

async fn send(fake: &Fake) -> Result<Answer, Error> {
    send_with(fake, CALL_TIMEOUT).await
}

fn count(fake: &Fake, method: &str) -> usize {
    fake.calls().iter().filter(|c| c.method == method).count()
}

fn tokens() -> ListApiTokensReply {
    ListApiTokensReply {
        tokens: vec![
            ApiTokenInfo {
                id: 3,
                label: "laptop".to_owned(),
                created_at: "2026-01-02T03:04:05Z".to_owned(),
                revoked: false,
            },
            ApiTokenInfo {
                id: 9_223_372_036_854_775_807,
                label: "old <ci>".to_owned(),
                created_at: "2025-12-01T00:00:00Z".to_owned(),
                revoked: true,
            },
        ],
    }
}

fn passkeys() -> ListPasskeysReply {
    ListPasskeysReply {
        passkeys: vec![
            PasskeyInfo {
                id: 11,
                created_at: "2026-02-01T00:00:00Z".to_owned(),
                last_used_at: Some("2026-11-01T00:00:00Z".to_owned()),
            },
            PasskeyInfo {
                id: 12,
                created_at: "2026-03-01T00:00:00Z".to_owned(),
                last_used_at: None,
            },
        ],
    }
}

async fn account_fake() -> Result<Fake, Error> {
    let fake = signed_in_fake().await?;
    fake.script(TOKENS, Reply::ok(&tokens()))?;
    fake.script(PASSKEYS, Reply::ok(&passkeys()))?;
    Ok(fake)
}

fn expected(code: Code) -> (StatusCode, Value) {
    let page = |status, error, message| (status, json!({"error": error, "message": message}));
    match code {
        Code::Unauthenticated => (
            StatusCode::UNAUTHORIZED,
            json!({"error": "unauthenticated"}),
        ),
        Code::PermissionDenied => page(StatusCode::FORBIDDEN, "forbidden", MESSAGE_FORBIDDEN),
        Code::NotFound => page(StatusCode::NOT_FOUND, "not found", MESSAGE_NOT_FOUND),
        Code::Unavailable | Code::DeadlineExceeded => page(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            MESSAGE_UNAVAILABLE,
        ),
        _ => page(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            MESSAGE_INTERNAL,
        ),
    }
}

const CODES: [Code; 8] = [
    Code::Unauthenticated,
    Code::PermissionDenied,
    Code::NotFound,
    Code::Unavailable,
    Code::DeadlineExceeded,
    Code::FailedPrecondition,
    Code::ResourceExhausted,
    Code::Internal,
];

async fn one_fails(failing: &str, healthy: &str, healthy_reply: Reply) -> TestResult {
    for code in CODES {
        let fake = signed_in_fake().await?;
        fake.script(healthy, healthy_reply.clone())?;
        fake.script(failing, Reply::Status(code))?;
        let answer = send(&fake).await?;
        let (status, body) = expected(code);
        assert_eq!(answer.status, status, "{failing} {code:?}");
        assert_eq!(answer.json()?, body, "{failing} {code:?}");
        assert_eq!(answer.cache(), Some("no-store"), "{failing} {code:?}");
        assert!(!String::from_utf8_lossy(&answer.body).contains("scripted"));
        assert_eq!(count(&fake, failing), 1, "{failing} {code:?}");
    }
    Ok(())
}

#[tokio::test]
async fn returns_tokens_and_passkeys_no_store() -> TestResult {
    let fake = account_fake().await?;
    let answer = send(&fake).await?;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.cache(), Some("no-store"));
    assert_eq!(
        answer.json()?,
        json!({
            "tokens": [
                {"id": "3", "label": "laptop", "createdAt": "2026-01-02T03:04:05Z", "revoked": false},
                {"id": "9223372036854775807", "label": "old <ci>", "createdAt": "2025-12-01T00:00:00Z", "revoked": true},
            ],
            "passkeys": [
                {"id": "11", "createdAt": "2026-02-01T00:00:00Z", "lastUsedAt": "2026-11-01T00:00:00Z"},
                {"id": "12", "createdAt": "2026-03-01T00:00:00Z", "lastUsedAt": null},
            ],
        })
    );
    let calls = fake.calls();
    for method in [TOKENS, PASSKEYS] {
        let call = calls
            .iter()
            .find(|c| c.method == method)
            .ok_or("rpc not called")?;
        assert_eq!(call.session, vec!["sid-abc123".to_owned()], "{method}");
        assert!(call.csrf.is_empty(), "{method}");
    }
    Ok(())
}

#[tokio::test]
async fn empty_lists_are_empty_arrays() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script(TOKENS, Reply::Empty)?;
    fake.script(PASSKEYS, Reply::Empty)?;
    let answer = send(&fake).await?;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json()?, json!({"tokens": [], "passkeys": []}));
    Ok(())
}

#[tokio::test]
async fn token_rows_carry_only_public_fields() -> TestResult {
    let fake = account_fake().await?;
    let answer = send(&fake).await?;
    let body = answer.json()?;
    let rows = body["tokens"].as_array().ok_or("tokens not an array")?;
    assert!(!rows.is_empty());
    for row in rows {
        let mut keys: Vec<&str> = row
            .as_object()
            .ok_or("row not an object")?
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["createdAt", "id", "label", "revoked"]);
    }
    let text = String::from_utf8_lossy(&answer.body).to_lowercase();
    for banned in ["secret", "hash", "\"token\""] {
        assert!(!text.contains(banned), "{banned}");
    }
    Ok(())
}

#[tokio::test]
async fn calls_run_concurrently() -> TestResult {
    const DELAY: Duration = Duration::from_secs(3);
    const BOTH_SEEN_BY: Duration = Duration::from_millis(1500);
    let fake = signed_in_fake().await?;
    fake.script(TOKENS, Reply::Slow(DELAY))?;
    fake.script(PASSKEYS, Reply::Slow(DELAY))?;
    let started = Instant::now();
    let request = send_with(&fake, DELAY * 3);
    let watch = async {
        while count(&fake, TOKENS) + count(&fake, PASSKEYS) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        started.elapsed()
    };
    let (answer, seen) = tokio::join!(request, tokio::time::timeout(BOTH_SEEN_BY, watch));
    let answer = answer?;
    assert!(
        seen.is_ok(),
        "both calls not recorded before either replied"
    );
    assert_eq!(answer.status, StatusCode::OK);
    assert!(started.elapsed() < DELAY * 2);
    Ok(())
}

#[tokio::test]
async fn tokens_failing_fails_the_page() -> TestResult {
    one_fails(TOKENS, PASSKEYS, Reply::ok(&passkeys())).await
}

#[tokio::test]
async fn passkeys_failing_fails_the_page() -> TestResult {
    one_fails(PASSKEYS, TOKENS, Reply::ok(&tokens())).await
}

#[tokio::test]
async fn slow_call_past_timeout_is_unavailable() -> TestResult {
    for slow in [TOKENS, PASSKEYS] {
        let fake = account_fake().await?;
        fake.script(slow, Reply::Slow(CALL_TIMEOUT * 20))?;
        let answer = send(&fake).await?;
        let (status, body) = expected(Code::Unavailable);
        assert_eq!(answer.status, status, "{slow}");
        assert_eq!(answer.json()?, body, "{slow}");
    }
    Ok(())
}

#[tokio::test]
async fn signed_out_makes_no_account_call() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", Reply::Status(Code::Unauthenticated))?;
    let answer = send(&fake).await?;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(count(&fake, TOKENS) + count(&fake, PASSKEYS), 0);
    Ok(())
}
