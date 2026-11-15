//! F15 `GET /api/jobs/{id}/timing`: shell timing breakdown and task selection, against the fake upstream.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::time::Duration;

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use fake::{Call, Fake, Reply};
use s4_prerender_stream::fleet::v1::{
    GetJobTimingReply, GetJobTimingRequest, GetSessionReply, ShellCommand, TimingSummary,
};
use s4_prerender_stream::{
    MAX_TASK_ID, MAX_TIMING_QUERY, MESSAGE_NOT_FOUND, StreamService, Upstream, WebProxy,
};
use serde_json::{Value, json};
use tonic::{Code, transport::Channel};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Error = Box<dyn std::error::Error>;

const OUTER: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_millis(500);
const COOKIE: &str = "__Host-fleet_session=sid-abc123";
const TIMING: &str = "/api/jobs/42/timing";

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

async fn send(path: &str, fake: &Fake) -> Result<Answer, Error> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(channel, CALL_TIMEOUT);
    let stream = StreamService::new(Duration::from_secs(1))?;
    let req = Request::builder()
        .uri(path)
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

fn calls_of(fake: &Fake, method: &str) -> Vec<Call> {
    fake.calls()
        .into_iter()
        .filter(|c| c.method == method)
        .collect()
}

fn command(id: &str, ended: Option<u64>, exit: Option<i32>) -> ShellCommand {
    ShellCommand {
        id: id.to_owned(),
        command: format!("run {id}"),
        background: false,
        started_ms: 10,
        ended_ms: ended,
        duration_ms: 5,
        exit_code: exit,
        log: format!("log of {id}"),
        log_truncated: false,
        ended_by: None,
    }
}

fn reply() -> GetJobTimingReply {
    let mut bg = command("bg:1", Some(90), Some(0));
    bg.background = true;
    bg.ended_by = Some("killed".to_owned());
    bg.log_truncated = true;
    GetJobTimingReply {
        summary: Some(TimingSummary {
            wall_ms: 1000,
            api_wait_ms: 400,
            tool_ms: 300,
            shell_ms: 200,
            idle_ms: 60,
            overhead_ms: 40,
        }),
        spans: Vec::new(),
        shell_commands: vec![
            command("t-1", None, None),
            command("t_2.x", Some(20), Some(2)),
            bg,
        ],
    }
}

async fn timing_fake() -> Result<Fake, Error> {
    let fake = signed_in_fake().await?;
    fake.script("GetJobTiming", Reply::ok(&reply()))?;
    Ok(fake)
}

fn timing_ids(fake: &Fake) -> Result<Vec<String>, Error> {
    calls_of(fake, "GetJobTiming")
        .iter()
        .map(|c| Ok(c.decode::<GetJobTimingRequest>()?.job_id))
        .collect()
}

#[tokio::test]
async fn timing_carries_summary_and_command_rows() -> TestResult {
    let fake = timing_fake().await?;
    let res = send(TIMING, &fake).await?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.cache(), Some("no-store"));
    assert_eq!(
        res.json()?,
        json!({
            "jobId": "42",
            "summary": {"wallMs": 1000, "apiWaitMs": 400, "toolMs": 300,
                        "shellMs": 200, "idleMs": 60, "overheadMs": 40},
            "rows": [
                {"id": "t-1", "command": "run t-1", "background": false, "startMs": 10,
                 "endMs": null, "durationMs": 5, "exit": null, "endedBy": null,
                 "status": "running"},
                {"id": "t_2.x", "command": "run t_2.x", "background": false, "startMs": 10,
                 "endMs": 20, "durationMs": 5, "exit": 2, "endedBy": null,
                 "status": "failed"},
                {"id": "bg:1", "command": "run bg:1", "background": true, "startMs": 10,
                 "endMs": 90, "durationMs": 5, "exit": 0, "endedBy": "killed",
                 "status": "done"}
            ],
            "selected": null
        })
    );
    assert_eq!(timing_ids(&fake)?, ["42"]);
    Ok(())
}

#[tokio::test]
async fn ended_without_exit_code_is_failed() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script(
        "GetJobTiming",
        Reply::ok(&GetJobTimingReply {
            shell_commands: vec![command("t", Some(20), None)],
            ..GetJobTimingReply::default()
        }),
    )?;
    let res = send(TIMING, &fake).await?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json()?["rows"][0]["status"], "failed");
    Ok(())
}

#[tokio::test]
async fn absent_summary_is_null_and_rows_empty() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJobTiming", Reply::ok(&GetJobTimingReply::default()))?;
    let res = send(TIMING, &fake).await?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(
        res.json()?,
        json!({"jobId": "42", "summary": null, "rows": [], "selected": null})
    );
    Ok(())
}

#[tokio::test]
async fn task_selects_its_command() -> TestResult {
    let cases = [
        (
            "t-1",
            json!({"id": "t-1", "log": "log of t-1", "cut": false, "live": true}),
        ),
        (
            "t_2.x",
            json!({"id": "t_2.x", "log": "log of t_2.x", "cut": false, "live": false}),
        ),
        (
            "bg:1",
            json!({"id": "bg:1", "log": "log of bg:1", "cut": true, "live": false}),
        ),
    ];
    for (task, want) in cases {
        let fake = timing_fake().await?;
        let res = send(&format!("{TIMING}?task={task}"), &fake).await?;
        assert_eq!(res.status, StatusCode::OK, "{task}");
        assert_eq!(res.json()?["selected"], want, "{task}");
        assert_eq!(
            res.json()?["rows"].as_array().map(Vec::len),
            Some(3),
            "{task}"
        );
        assert_eq!(timing_ids(&fake)?, ["42"], "{task}");
    }
    Ok(())
}

#[tokio::test]
async fn unknown_task_selects_nothing() -> TestResult {
    let fake = timing_fake().await?;
    let res = send(&format!("{TIMING}?task=t-9"), &fake).await?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json()?["selected"], Value::Null);
    assert_eq!(res.json()?["rows"].as_array().map(Vec::len), Some(3));
    assert_eq!(timing_ids(&fake)?, ["42"]);
    Ok(())
}

#[tokio::test]
async fn task_grammar_edges_reach_get_job_timing() -> TestResult {
    let longest = "a".repeat(MAX_TASK_ID);
    let every_class = "AZaz09_.:-".to_owned();
    for query in [
        String::new(),
        format!("task={longest}"),
        format!("task={every_class}"),
        "task=a&".to_owned(),
    ] {
        let fake = timing_fake().await?;
        let res = send(&format!("{TIMING}?{query}"), &fake).await?;
        assert_eq!(res.status, StatusCode::OK, "{query}");
        assert_eq!(timing_ids(&fake)?, ["42"], "{query}");
    }
    assert_eq!(MAX_TIMING_QUERY, "task=".len() + MAX_TASK_ID);
    Ok(())
}

struct Hostile {
    name: &'static str,
    query: String,
}

fn hostile(name: &'static str, query: &str) -> Hostile {
    Hostile {
        name,
        query: query.to_owned(),
    }
}

#[tokio::test]
async fn hostile_task_is_400_before_any_upstream_call() -> TestResult {
    let over = format!("task={}", "a".repeat(MAX_TASK_ID + 1));
    let over_query = format!("task=a{}", "&".repeat(MAX_TIMING_QUERY));
    let cases = [
        hostile("cr", "task=a%0Db"),
        hostile("lf", "task=a%0Ab"),
        hostile("crlf", "task=a%0D%0Ab"),
        hostile("nel", "task=a%C2%85b"),
        hostile("u+2028", "task=a%E2%80%A8b"),
        hostile("over-long id", &over),
        hostile("over-long query", &over_query),
        hostile("plus as space", "task=a+b"),
        hostile("encoded space", "task=a%20b"),
        hostile("leading space", "task=%20a"),
        hostile("tab", "task=a%09"),
        hostile("non-ascii e-acute", "task=%C3%A9"),
        hostile("fullwidth a", "task=%EF%BD%81"),
        hostile("percent-encoded legal byte", "task=t%2D1"),
        hostile("lone percent", "task=a%"),
        hostile("duplicated", "task=t-1&task=t-1"),
        hostile("duplicated different", "task=t-1&task=bg:1"),
        hostile("empty value", "task="),
        hostile("bare key", "task"),
        hostile("unknown key", "raw=1"),
        hostile("unknown key beside task", "task=t-1&raw=1"),
        hostile("case variant key", "Task=t-1"),
        hostile("slash", "task=a/b"),
        hostile("backslash", "task=a%5Cb"),
        hostile("tilde", "task=a~b"),
        hostile("comma", "task=a,b"),
        hostile("semicolon", "task=a;b"),
        hostile("at sign", "task=a@b"),
        hostile("equals in value", "task=a=b"),
        hostile("quote", "task=a'b"),
        hostile("star", "task=*"),
    ];
    for case in &cases {
        let fake = timing_fake().await?;
        let res = send(&format!("{TIMING}?{}", case.query), &fake).await?;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{}", case.name);
        assert_eq!(
            res.json()?,
            json!({"error": "bad request"}),
            "{}",
            case.name
        );
        assert_eq!(res.cache(), Some("no-store"), "{}", case.name);
        assert!(fake.calls().is_empty(), "{}", case.name);
    }
    let control = timing_fake().await?;
    let res = send(&format!("{TIMING}?task=t-1"), &control).await?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(timing_ids(&control)?, ["42"]);
    Ok(())
}

#[tokio::test]
async fn hostile_job_id_is_400_before_any_upstream_call() -> TestResult {
    for id in ["0", "042", "abc", "%31", "-1", "9223372036854775808"] {
        let fake = timing_fake().await?;
        let res = send(&format!("/api/jobs/{id}/timing"), &fake).await?;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{id}");
        assert_eq!(res.json()?, json!({"error": "bad request"}), "{id}");
        assert!(fake.calls().is_empty(), "{id}");
    }
    let control = timing_fake().await?;
    let res = send(&format!("/api/jobs/{}/timing", i64::MAX), &control).await?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(timing_ids(&control)?, [i64::MAX.to_string()]);
    Ok(())
}

#[tokio::test]
async fn not_found_maps_through_page_error() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJobTiming", Reply::Status(Code::NotFound))?;
    let res = send(TIMING, &fake).await?;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(
        res.json()?,
        json!({"error": "not found", "message": MESSAGE_NOT_FOUND})
    );
    assert_eq!(res.cache(), Some("no-store"));
    Ok(())
}

#[tokio::test]
async fn signed_out_is_401_without_timing_calls() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", Reply::Status(Code::Unauthenticated))?;
    fake.script("GetJobTiming", Reply::ok(&reply()))?;
    let res = send(TIMING, &fake).await?;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    assert!(calls_of(&fake, "GetJobTiming").is_empty());
    Ok(())
}
