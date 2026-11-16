//! Fake fleet-server for the Playwright e2e suite.
//!
//! Run as `fake-fleet --port 0`. It serves the scripted `fleet.v1` fake from
//! `tests/fake/mod.rs`, a fake of the web router (port 7070 in production)
//! and a JSON control API, each on its own ephemeral `127.0.0.1` port, then
//! prints one line `{"grpc":<port>,"web":<port>,"control":<port>}` to stdout.
//! It exits when stdin closes, so a crashed test runner leaves no orphan.
//!
//! Control API, JSON bodies:
//! - `POST /script` `{"method","reply"}` scripts a sticky reply, `POST /queue`
//!   `{"method","replies":[..]}` queues one-shot replies. A reply is
//!   `{"ok":{..}}`, `{"empty":true}`, `{"status":<grpc code>}`, `{"slowMs":n}`
//!   or `{"lateMs":n,"status":<grpc code>}`.
//! - Every `*Ms` field is an integer from 0 to 600000 and every code is a
//!   non-Ok gRPC code. A field out of range, a `lateMs` without `status`, or
//!   two reply kinds in one object answer 400 `bad script`.
//! - `POST /stream` `{"steps":[..]}` scripts `StreamShellLog`; a step is
//!   `{"chunk":{"commandId","seq","text","status"}}`, `{"silenceMs":n}`,
//!   `{"end":true}` or `{"error":<grpc code>}`.
//! - `GET /calls` lists recorded RPCs as `{"method","client","session","csrf"}`.
//! - `GET /web` lists requests the web fake saw as `{"method","target","headers"}`.

#[path = "../tests/fake/mod.rs"]
#[expect(dead_code, reason = "the example drives a subset of the shared fake")]
mod fake;

use std::{
    net::{Ipv4Addr, SocketAddr},
    process::ExitCode,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use fake::{Fake, Reply, Step};
use s4_prerender_stream::fleet::v1::{
    ApiTokenInfo, BoxPageRow, CreateApiTokenReply, CreateDeviceCodeReply, GetJobTimingReply,
    GetSessionReply, Job, JobPageRow, ListApiTokensReply, ListBoxesPageReply, ListJobsPageReply,
    ListPasskeysReply, PasskeyInfo, ReadTranscriptReply, ShellCommand, StreamShellLogChunk,
    TimingSummary, TranscriptChunk,
};
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, net::TcpListener};
use tonic::Code;

const USAGE: &str = "usage: fake-fleet --port 0";
const BAD_SCRIPT: &str = "bad script";
const MAX_CONTROL_BODY: usize = 1 << 20;
const MAX_SCRIPT_MS: u64 = 600_000;
const PASSKEY_JS: &str = "document.documentElement.dataset.passkeyJs = 'loaded';\n";

#[derive(Clone)]
struct Control {
    fake: Arc<Fake>,
    web: Arc<Mutex<Vec<Value>>>,
}

#[derive(Debug, PartialEq, Eq)]
struct Bad;

impl IntoResponse for Bad {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, BAD_SCRIPT).into_response()
    }
}

fn text(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn opt_text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn num(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or_default()
}

fn opt_num(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}

fn millis(v: &Value, key: &str) -> Result<Option<Duration>, Bad> {
    v.get(key)
        .map(|ms| {
            ms.as_u64()
                .filter(|ms| *ms <= MAX_SCRIPT_MS)
                .map(Duration::from_millis)
                .ok_or(Bad)
        })
        .transpose()
}

fn int(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or_default()
}

fn small(v: &Value, key: &str) -> i32 {
    i32::try_from(int(v, key)).unwrap_or_default()
}

fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or_default()
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

#[expect(clippy::too_many_lines, reason = "one arm per scripted method")]
fn ok_reply(method: &str, v: &Value) -> Result<Reply, Bad> {
    let reply = match method {
        "GetSession" => Reply::ok(&GetSessionReply {
            user_id: int(v, "userId"),
            username: text(v, "username"),
            is_admin: flag(v, "isAdmin"),
            csrf: text(v, "csrf"),
        }),
        "ListBoxesPage" => Reply::ok(&ListBoxesPageReply {
            as_of_ms: num(v, "asOfMs"),
            rows: list(v, "rows")
                .iter()
                .map(|r| BoxPageRow {
                    name: text(r, "name"),
                    state: small(r, "state"),
                    fleetd_version: text(r, "version"),
                    heartbeat_age_s: opt_num(r, "heartbeatAgeS"),
                    busy: flag(r, "busy"),
                    running_job_id: opt_text(r, "runningJobId"),
                })
                .collect(),
        }),
        "ListJobsPage" => Reply::ok(&ListJobsPageReply {
            jobs: list(v, "jobs")
                .iter()
                .map(|r| JobPageRow {
                    job_id: text(r, "jobId"),
                    state: small(r, "state"),
                    r#box: text(r, "box"),
                    repo: text(r, "repo"),
                    created_ms: num(r, "createdMs"),
                    finished_ms: opt_num(r, "finishedMs"),
                    duration_s: opt_num(r, "durationS"),
                })
                .collect(),
        }),
        "GetJob" => Reply::ok(&Job {
            job_id: text(v, "jobId"),
            state: small(v, "state"),
            repo: text(v, "repo"),
            base_ref: text(v, "baseRef"),
            prompt: text(v, "prompt"),
            phase: text(v, "phase"),
            progress: text(v, "progress"),
            branch: opt_text(v, "branch"),
            pr_url: opt_text(v, "prUrl"),
            error: opt_text(v, "error"),
            created_at_ms: num(v, "createdAtMs"),
            ..Job::default()
        }),
        "ReadTranscript" => Reply::ok(&ReadTranscriptReply {
            chunks: list(v, "chunks")
                .iter()
                .map(|c| TranscriptChunk {
                    seq: num(c, "seq"),
                    ts_ms: num(c, "tsMs"),
                    text: text(c, "text"),
                    truncated: flag(c, "truncated"),
                })
                .collect(),
            done: flag(v, "done"),
        }),
        "GetJobTiming" => Reply::ok(&GetJobTimingReply {
            summary: v.get("summary").map(|s| TimingSummary {
                wall_ms: num(s, "wallMs"),
                api_wait_ms: num(s, "apiWaitMs"),
                tool_ms: num(s, "toolMs"),
                shell_ms: num(s, "shellMs"),
                idle_ms: num(s, "idleMs"),
                overhead_ms: num(s, "overheadMs"),
            }),
            spans: Vec::new(),
            shell_commands: list(v, "commands")
                .iter()
                .map(|c| ShellCommand {
                    id: text(c, "id"),
                    command: text(c, "command"),
                    background: flag(c, "background"),
                    started_ms: num(c, "startedMs"),
                    ended_ms: opt_num(c, "endedMs"),
                    duration_ms: num(c, "durationMs"),
                    exit_code: c
                        .get("exitCode")
                        .and_then(Value::as_i64)
                        .and_then(|n| i32::try_from(n).ok()),
                    log: text(c, "log"),
                    log_truncated: flag(c, "logTruncated"),
                    ended_by: opt_text(c, "endedBy"),
                })
                .collect(),
        }),
        "ListApiTokens" => Reply::ok(&ListApiTokensReply {
            tokens: list(v, "tokens")
                .iter()
                .map(|t| ApiTokenInfo {
                    id: int(t, "id"),
                    label: text(t, "label"),
                    created_at: text(t, "createdAt"),
                    revoked: flag(t, "revoked"),
                })
                .collect(),
        }),
        "ListPasskeys" => Reply::ok(&ListPasskeysReply {
            passkeys: list(v, "passkeys")
                .iter()
                .map(|p| PasskeyInfo {
                    id: int(p, "id"),
                    created_at: text(p, "createdAt"),
                    last_used_at: opt_text(p, "lastUsedAt"),
                })
                .collect(),
        }),
        "CreateApiToken" => Reply::ok(&CreateApiTokenReply {
            id: int(v, "id"),
            token: text(v, "token"),
        }),
        "CreateDeviceCode" => Reply::ok(&CreateDeviceCodeReply {
            code: text(v, "code"),
            expires_in_minutes: u32::try_from(num(v, "minutes")).unwrap_or_default(),
        }),
        _ => return Err(Bad),
    };
    Ok(reply)
}

fn code(v: &Value) -> Result<Code, Bad> {
    let n = v.as_i64().and_then(|n| i32::try_from(n).ok()).ok_or(Bad)?;
    match Code::from_i32(n) {
        Code::Ok => Err(Bad),
        c if c as i32 == n => Ok(c),
        _ => Err(Bad),
    }
}

fn reply(method: &str, v: &Value) -> Result<Reply, Bad> {
    if let Some(ok) = v.get("ok") {
        return ok_reply(method, ok);
    }
    if flag(v, "empty") {
        return Ok(Reply::Empty);
    }
    let status = v.get("status").map(code).transpose()?;
    match (status, millis(v, "lateMs")?, millis(v, "slowMs")?) {
        (Some(c), None, None) => Ok(Reply::Status(c)),
        (Some(c), Some(wait), None) => Ok(Reply::Late(wait, c)),
        (None, None, Some(wait)) => Ok(Reply::Slow(wait)),
        _ => Err(Bad),
    }
}

fn step(v: &Value) -> Result<Step, Bad> {
    if let Some(c) = v.get("chunk") {
        return Ok(Step::Chunk(StreamShellLogChunk {
            command_id: text(c, "commandId"),
            seq: u32::try_from(num(c, "seq")).map_err(|_| Bad)?,
            bytes: text(c, "text").into_bytes(),
            status: small(c, "status"),
        }));
    }
    if let Some(wait) = millis(v, "silenceMs")? {
        return Ok(Step::Silence(wait));
    }
    if flag(v, "end") {
        return Ok(Step::End);
    }
    if let Some(c) = v.get("error") {
        return Ok(Step::Error(code(c)?));
    }
    Err(Bad)
}

async fn script(State(c): State<Control>, Json(body): Json<Value>) -> Result<StatusCode, Bad> {
    let method = text(&body, "method");
    let r = reply(&method, body.get("reply").ok_or(Bad)?)?;
    c.fake.script(&method, r).map_err(|_| Bad)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn queue(State(c): State<Control>, Json(body): Json<Value>) -> Result<StatusCode, Bad> {
    let method = text(&body, "method");
    let replies = list(&body, "replies")
        .iter()
        .map(|r| reply(&method, r))
        .collect::<Result<Vec<_>, _>>()?;
    c.fake.script_queue(&method, replies).map_err(|_| Bad)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn stream(State(c): State<Control>, Json(body): Json<Value>) -> Result<StatusCode, Bad> {
    let steps = list(&body, "steps")
        .iter()
        .map(step)
        .collect::<Result<Vec<_>, _>>()?;
    c.fake.script_stream(steps);
    Ok(StatusCode::NO_CONTENT)
}

async fn calls(State(c): State<Control>) -> Json<Value> {
    Json(Value::Array(
        c.fake
            .calls()
            .into_iter()
            .map(|call| {
                json!({
                    "method": call.method,
                    "client": call.client,
                    "session": call.session,
                    "csrf": call.csrf,
                })
            })
            .collect(),
    ))
}

async fn web_seen(State(c): State<Control>) -> Json<Value> {
    Json(Value::Array(
        c.web.lock().unwrap_or_else(PoisonError::into_inner).clone(),
    ))
}

async fn web(State(seen): State<Arc<Mutex<Vec<Value>>>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let _ = axum::body::to_bytes(body, MAX_CONTROL_BODY).await;
    let headers: Vec<Value> = parts
        .headers
        .iter()
        .map(|(n, v)| json!([n.as_str(), String::from_utf8_lossy(v.as_bytes())]))
        .collect();
    let target = parts
        .uri
        .path_and_query()
        .map(ToString::to_string)
        .unwrap_or_default();
    seen.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(json!({"method": parts.method.as_str(), "target": target, "headers": headers}));
    let path = parts.uri.path();
    if path == "/static/passkey.js" {
        return (
            [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
            PASSKEY_JS,
        )
            .into_response();
    }
    if path == "/logout" {
        return (
            StatusCode::SEE_OTHER,
            [
                (header::LOCATION, "/login"),
                (
                    header::SET_COOKIE,
                    "__Host-fleet_session=; Path=/; Max-Age=0; Secure; HttpOnly; SameSite=Lax",
                ),
            ],
        )
            .into_response();
    }
    if path.starts_with("/passkey/") {
        return (
            [
                (header::CONTENT_TYPE, "application/json"),
                (
                    header::SET_COOKIE,
                    "fake_ceremony=1; Path=/; Secure; HttpOnly; SameSite=Lax",
                ),
            ],
            "{\"ok\":true}",
        )
            .into_response();
    }
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        "<!doctype html><title>Topcoat</title><h1 id=\"topcoat\">Topcoat page</h1>",
    )
        .into_response()
}

async fn bind() -> std::io::Result<(TcpListener, u16)> {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

fn parse(args: &[String]) -> Result<(), &'static str> {
    match args {
        [flag, port] if flag == "--port" && port == "0" => Ok(()),
        _ => Err(USAGE),
    }
}

fn control_router(fake: Arc<Fake>, web: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new()
        .route("/script", post(script))
        .route("/queue", post(queue))
        .route("/stream", post(stream))
        .route("/calls", get(calls))
        .route("/web", get(web_seen))
        .with_state(Control { fake, web })
}

#[expect(
    clippy::print_stdout,
    reason = "the e2e harness reads the ports from stdout"
)]
async fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let fake = Arc::new(Fake::start().await?);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (web_listener, web_port) = bind().await?;
    let web_app = Router::new().fallback(web).with_state(Arc::clone(&seen));
    let (control_listener, control_port) = bind().await?;
    let control = control_router(Arc::clone(&fake), seen);
    let web_task = tokio::spawn(async move { axum::serve(web_listener, web_app).await });
    let control_task = tokio::spawn(async move { axum::serve(control_listener, control).await });
    println!(
        "{}",
        json!({"grpc": fake.addr().port(), "web": web_port, "control": control_port})
    );
    let mut stdin = tokio::io::stdin();
    let mut sink = [0_u8; 256];
    while stdin.read(&mut sink).await? > 0 {}
    web_task.abort();
    control_task.abort();
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(usage) = parse(&args) {
        eprintln!("{usage}");
        return ExitCode::FAILURE;
    }
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use axum::{body::Body, http::StatusCode};
    use s4_prerender_stream::fleet::v1::{
        GetSessionRequest, fleet_session_client::FleetSessionClient,
    };
    use serde_json::{Value, json};
    use tonic::Code;
    use tower::ServiceExt;

    use super::{BAD_SCRIPT, Bad, Fake, MAX_SCRIPT_MS, Reply, Step, control_router, reply, step};

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    const DEADLINE_EXCEEDED: i32 = 4;
    const NOT_FOUND: i32 = 5;

    fn hostile_millis() -> Vec<(&'static str, Value)> {
        vec![
            ("negative", json!(-1)),
            ("over max", json!(MAX_SCRIPT_MS + 1)),
            ("ten times max", json!(MAX_SCRIPT_MS * 10)),
            ("huge", json!(u64::MAX)),
            ("huge float", json!(1e30)),
            ("float", json!(1.5)),
            ("non-numeric", json!("250")),
            ("empty", json!("")),
            ("null", Value::Null),
            ("bool", json!(true)),
        ]
    }

    fn hostile_codes() -> Vec<(&'static str, Value)> {
        vec![
            ("ok code", json!(0)),
            ("negative", json!(-1)),
            ("over max", json!(17)),
            ("huge", json!(u64::MAX)),
            ("float", json!(4.5)),
            ("non-numeric", json!("4")),
            ("empty", json!("")),
            ("null", Value::Null),
        ]
    }

    #[test]
    fn late_ms_and_status_script_a_late_reply() {
        assert_eq!(
            reply(
                "GetJob",
                &json!({"lateMs": 250, "status": DEADLINE_EXCEEDED})
            ),
            Ok(Reply::Late(
                Duration::from_millis(250),
                Code::DeadlineExceeded
            ))
        );
        assert_eq!(
            reply("GetJob", &json!({"lateMs": 0, "status": 14})),
            Ok(Reply::Late(Duration::ZERO, Code::Unavailable))
        );
        assert_eq!(
            reply(
                "GetJob",
                &json!({"lateMs": MAX_SCRIPT_MS, "status": NOT_FOUND})
            ),
            Ok(Reply::Late(
                Duration::from_millis(MAX_SCRIPT_MS),
                Code::NotFound
            ))
        );
    }

    #[test]
    fn late_ms_without_status_is_refused() {
        assert_eq!(reply("GetJob", &json!({"lateMs": 250})), Err(Bad));
    }

    #[test]
    fn late_ms_out_of_range_is_refused() {
        for (name, ms) in hostile_millis() {
            let got = reply(
                "GetJob",
                &json!({"lateMs": ms, "status": DEADLINE_EXCEEDED}),
            );
            assert_eq!(got, Err(Bad), "{name}");
        }
    }

    #[test]
    fn late_status_out_of_range_is_refused() {
        for (name, code) in hostile_codes() {
            let got = reply("GetJob", &json!({"lateMs": 250, "status": code}));
            assert_eq!(got, Err(Bad), "{name}");
        }
    }

    #[test]
    fn status_alone_scripts_a_status() {
        assert_eq!(
            reply("GetJob", &json!({"status": NOT_FOUND})),
            Ok(Reply::Status(Code::NotFound))
        );
    }

    #[test]
    fn status_out_of_range_is_refused() {
        for (name, code) in hostile_codes() {
            assert_eq!(
                reply("GetJob", &json!({"status": code})),
                Err(Bad),
                "{name}"
            );
        }
    }

    #[test]
    fn slow_ms_in_range_scripts_a_slow_reply() {
        assert_eq!(
            reply("GetJob", &json!({"slowMs": 250})),
            Ok(Reply::Slow(Duration::from_millis(250)))
        );
        assert_eq!(
            reply("GetJob", &json!({"slowMs": MAX_SCRIPT_MS})),
            Ok(Reply::Slow(Duration::from_millis(MAX_SCRIPT_MS)))
        );
    }

    #[test]
    fn slow_ms_out_of_range_is_refused() {
        for (name, ms) in hostile_millis() {
            assert_eq!(reply("GetJob", &json!({"slowMs": ms})), Err(Bad), "{name}");
        }
    }

    #[test]
    fn mixed_reply_kinds_are_refused() {
        for body in [
            json!({"slowMs": 250, "status": NOT_FOUND}),
            json!({"slowMs": 250, "lateMs": 250, "status": NOT_FOUND}),
            json!({"slowMs": 250, "lateMs": 250}),
        ] {
            assert_eq!(reply("GetJob", &body), Err(Bad), "{body}");
        }
    }

    #[test]
    fn silence_ms_in_range_scripts_silence() {
        assert_eq!(
            step(&json!({"silenceMs": MAX_SCRIPT_MS})),
            Ok(Step::Silence(Duration::from_millis(MAX_SCRIPT_MS)))
        );
    }

    #[test]
    fn silence_ms_out_of_range_is_refused() {
        for (name, ms) in hostile_millis() {
            assert_eq!(step(&json!({"silenceMs": ms})), Err(Bad), "{name}");
        }
    }

    #[test]
    fn error_step_code_out_of_range_is_refused() {
        assert_eq!(
            step(&json!({"error": NOT_FOUND})),
            Ok(Step::Error(Code::NotFound))
        );
        for (name, code) in hostile_codes() {
            assert_eq!(step(&json!({"error": code})), Err(Bad), "{name}");
        }
    }

    async fn post_script(
        fake: &Arc<Fake>,
        body: &Value,
    ) -> Result<(StatusCode, String), Box<dyn std::error::Error + Send + Sync>> {
        let req = axum::http::Request::post("/script")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))?;
        let res = control_router(Arc::clone(fake), Arc::default())
            .oneshot(req)
            .await?;
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1024).await?;
        Ok((status, String::from_utf8(bytes.to_vec())?))
    }

    #[tokio::test]
    async fn refused_script_is_400_and_keeps_the_scripted_reply() -> TestResult {
        let fake = Arc::new(Fake::start().await?);
        let control = json!({"method": "GetSession", "reply": {"status": NOT_FOUND}});
        assert_eq!(
            post_script(&fake, &control).await?.0,
            StatusCode::NO_CONTENT
        );
        for body in [
            json!({"reply": {"lateMs": 250, "status": DEADLINE_EXCEEDED}}),
            json!({"method": "GetSession"}),
            json!({"method": "GetSession", "reply": {"lateMs": 250}}),
            json!({"method": "GetSession", "reply": {"lateMs": -1, "status": DEADLINE_EXCEEDED}}),
            json!({"method": "GetSession", "reply": {"lateMs": MAX_SCRIPT_MS * 10, "status": DEADLINE_EXCEEDED}}),
            json!({"method": "GetSession", "reply": {"lateMs": "250", "status": DEADLINE_EXCEEDED}}),
        ] {
            let got = post_script(&fake, &body).await?;
            assert_eq!(
                got,
                (StatusCode::BAD_REQUEST, BAD_SCRIPT.to_owned()),
                "{body}"
            );
        }
        let mut client = FleetSessionClient::connect(fake.uri()).await?;
        let kept = client.get_session(GetSessionRequest {}).await;
        assert_eq!(kept.err().map(|s| s.code()), Some(Code::NotFound));
        Ok(())
    }
}
