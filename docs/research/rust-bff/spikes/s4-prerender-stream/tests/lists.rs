//! F12 `GET /api/boxes`, F13 `GET /api/jobs` and the F22 error mapping against the fake upstream.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use fake::{Call, Fake, Reply};
use s4_prerender_stream::fleet::v1::{
    BoxPageRow, BoxPageState, GetSessionReply, JobPageRow, JobState, ListBoxesPageReply,
    ListJobsPageReply, ListJobsPageRequest,
};
use s4_prerender_stream::{
    JOBS_CAP, LogLimits, MAX_FILTER_TEXT, MAX_JOBS_QUERY, Upstream, WebProxy,
};
use serde_json::{Value, json};
use tonic::{Code, transport::Channel};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
type Error = Box<dyn std::error::Error + Send + Sync>;

const OUTER: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_millis(500);
const COOKIE: &str = "__Host-fleet_session=sid-abc123";
const DAY_MS: i64 = 86_400_000;
const BAD: &str = "bad request";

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

async fn send(path: &str, cookie: Option<&str>, fake: &Fake) -> Result<Answer, Error> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        CALL_TIMEOUT,
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    );
    let stream = LogLimits::default();
    let mut req = Request::builder().uri(path);
    if let Some(cookie) = cookie {
        req = req.header(header::COOKIE, cookie);
    }
    let res = tokio::time::timeout(
        OUTER,
        s4_prerender_stream::app(stream, upstream, idle_proxy()?).oneshot(req.body(Body::empty())?),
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

fn page_calls(fake: &Fake, method: &str) -> Vec<Call> {
    fake.calls()
        .into_iter()
        .filter(|c| c.method == method)
        .collect()
}

fn box_row(name: &str, state: BoxPageState, busy: bool) -> BoxPageRow {
    BoxPageRow {
        name: name.to_owned(),
        state: state.into(),
        fleetd_version: String::new(),
        heartbeat_age_s: None,
        busy,
        running_job_id: None,
    }
}

fn now_ms() -> Result<i64, Error> {
    Ok(i64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

#[tokio::test]
async fn boxes_sort_by_rank_then_name_and_count_needs_me() -> TestResult {
    let fake = signed_in_fake().await?;
    let mut unknown = box_row("u-unknown", BoxPageState::Live, false);
    unknown.state = 99;
    let mut live = box_row("b-live", BoxPageState::Live, true);
    live.fleetd_version = "1.2.3".to_owned();
    live.heartbeat_age_s = Some(4);
    live.running_job_id = Some("job-9".to_owned());
    fake.script(
        "ListBoxesPage",
        Reply::ok(&ListBoxesPageReply {
            as_of_ms: 1_700_000_000_123,
            rows: vec![
                box_row("z-stale", BoxPageState::Stale, true),
                box_row("a-idle", BoxPageState::Live, false),
                live,
                box_row("m-lost", BoxPageState::Lost, false),
                box_row("c-never", BoxPageState::Never, false),
                box_row("a-unspecified", BoxPageState::Unspecified, false),
                unknown,
                box_row("a-running", BoxPageState::Live, true),
            ],
        }),
    )?;
    let res = send("/api/boxes", Some(COOKIE), &fake).await?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.cache(), Some("no-store"));
    let row = |name: &str, status: &str, never: bool, busy: bool| {
        json!({"name": name, "status": status, "never": never, "version": "",
               "heartbeatAgeS": null, "busy": busy, "jobId": null})
    };
    assert_eq!(
        res.json()?,
        json!({
            "asOfMs": 1_700_000_000_123_u64,
            "needsMe": 3,
            "rows": [
                row("a-unspecified", "needs-me", false, false),
                row("c-never", "needs-me", true, false),
                row("u-unknown", "needs-me", false, false),
                row("m-lost", "lost", false, false),
                row("a-running", "running", false, true),
                {"name": "b-live", "status": "running", "never": false, "version": "1.2.3",
                 "heartbeatAgeS": 4, "busy": true, "jobId": "job-9"},
                row("a-idle", "done", false, false),
                row("z-stale", "inactive", false, true),
            ]
        })
    );
    let calls = page_calls(&fake, "ListBoxesPage");
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls.first().map(|c| c.session.clone()),
        Some(vec!["sid-abc123".to_owned()])
    );
    assert_eq!(calls.first().map(|c| c.csrf.len()), Some(0));
    Ok(())
}

#[tokio::test]
async fn boxes_empty_reply_renders_empty_rows() -> TestResult {
    let fake = signed_in_fake().await?;
    let res = send("/api/boxes", Some(COOKIE), &fake).await?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json()?, json!({"asOfMs": 0, "needsMe": 0, "rows": []}));
    Ok(())
}

#[tokio::test]
async fn lists_without_session_are_401_and_never_list() -> TestResult {
    for path in ["/api/boxes", "/api/jobs"] {
        let fake = signed_in_fake().await?;
        let res = send(path, None, &fake).await?;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{path}");
        assert!(fake.calls().is_empty(), "{path}");
    }
    Ok(())
}

fn job(id: &str, state: JobState) -> JobPageRow {
    JobPageRow {
        job_id: id.to_owned(),
        state: state.into(),
        r#box: "box-a".to_owned(),
        repo: "org/repo".to_owned(),
        created_ms: 1_000,
        finished_ms: None,
        duration_s: None,
    }
}

#[tokio::test]
async fn jobs_map_every_state_and_keep_upstream_order() -> TestResult {
    let fake = signed_in_fake().await?;
    let mut timed = job("j-done", JobState::Succeeded);
    timed.duration_s = Some(42);
    let mut odd = job("j-odd", JobState::Running);
    odd.state = 77;
    fake.script(
        "ListJobsPage",
        Reply::ok(&ListJobsPageReply {
            jobs: vec![
                job("j-run", JobState::Running),
                job("j-queue", JobState::Queued),
                job("j-fail", JobState::Failed),
                job("j-lost", JobState::Lost),
                timed,
                job("j-cancel", JobState::Cancelled),
                job("j-unspec", JobState::Unspecified),
                odd,
            ],
        }),
    )?;
    let before = now_ms()?;
    let res = send("/api/jobs", Some(COOKIE), &fake).await?;
    let after = now_ms()?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.cache(), Some("no-store"));
    let body = res.json()?;
    let now = body.get("nowMs").and_then(Value::as_i64).ok_or("nowMs")?;
    assert!((before..=after).contains(&now));
    let row = |id: &str, status: &str, duration: Value| {
        json!({"id": id, "status": status, "box": "box-a", "repo": "org/repo",
               "createdMs": 1000, "durationS": duration})
    };
    assert_eq!(
        body,
        json!({
            "filters": {"status": "all", "box": "", "repo": "", "since": "any", "archived": false},
            "filtered": false,
            "capped": false,
            "nowMs": now,
            "rows": [
                row("j-run", "running", Value::Null),
                row("j-queue", "queued", Value::Null),
                row("j-fail", "failed", Value::Null),
                row("j-lost", "lost", Value::Null),
                row("j-done", "done", json!(42)),
                row("j-cancel", "inactive", Value::Null),
                row("j-unspec", "inactive", Value::Null),
                row("j-odd", "inactive", Value::Null),
            ]
        })
    );
    Ok(())
}

#[tokio::test]
async fn jobs_empty_reply_renders_empty_rows() -> TestResult {
    let fake = signed_in_fake().await?;
    let res = send("/api/jobs", Some(COOKIE), &fake).await?;
    assert_eq!(res.status, StatusCode::OK);
    let body = res.json()?;
    assert_eq!(body.get("rows"), Some(&json!([])));
    assert_eq!(body.get("capped"), Some(&json!(false)));
    let calls = page_calls(&fake, "ListJobsPage");
    let req = calls
        .first()
        .ok_or("no call")?
        .decode::<ListJobsPageRequest>()?;
    assert_eq!(req, ListJobsPageRequest::default());
    Ok(())
}

#[tokio::test]
async fn jobs_cap_at_one_hundred_rows() -> TestResult {
    for (sent, kept, capped) in [
        (JOBS_CAP - 1, JOBS_CAP - 1, false),
        (JOBS_CAP, JOBS_CAP, true),
        (JOBS_CAP + 1, JOBS_CAP, true),
    ] {
        let fake = signed_in_fake().await?;
        let jobs = (0..sent)
            .map(|i| job(&format!("j{i}"), JobState::Queued))
            .collect();
        fake.script("ListJobsPage", Reply::ok(&ListJobsPageReply { jobs }))?;
        let body = send("/api/jobs", Some(COOKIE), &fake).await?.json()?;
        let rows = body.get("rows").and_then(Value::as_array).ok_or("rows")?;
        assert_eq!(rows.len(), kept, "{sent}");
        assert_eq!(body.get("capped"), Some(&json!(capped)), "{sent}");
    }
    Ok(())
}

async fn jobs_request(query: &str) -> Result<(Value, ListJobsPageRequest, i64, i64), Error> {
    let fake = signed_in_fake().await?;
    let before = now_ms()?;
    let res = send(&format!("/api/jobs?{query}"), Some(COOKIE), &fake).await?;
    let after = now_ms()?;
    assert_eq!(res.status, StatusCode::OK, "{query}");
    let calls = page_calls(&fake, "ListJobsPage");
    assert_eq!(calls.len(), 1, "{query}");
    let req = calls
        .first()
        .ok_or("no call")?
        .decode::<ListJobsPageRequest>()?;
    Ok((res.json()?, req, before, after))
}

#[tokio::test]
async fn every_status_filter_maps_to_its_job_state() -> TestResult {
    let cases = [
        ("all", None),
        ("running", Some(JobState::Running)),
        ("queued", Some(JobState::Queued)),
        ("failed", Some(JobState::Failed)),
        ("lost", Some(JobState::Lost)),
        ("done", Some(JobState::Succeeded)),
        ("inactive", Some(JobState::Cancelled)),
    ];
    for (value, state) in cases {
        let (body, req, _, _) = jobs_request(&format!("status={value}")).await?;
        assert_eq!(req.state, state.map(i32::from), "{value}");
        assert_eq!(
            body.pointer("/filters/status"),
            Some(&json!(value)),
            "{value}"
        );
        assert_eq!(
            body.get("filtered"),
            Some(&json!(value != "all")),
            "{value}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn every_since_filter_measures_back_from_now() -> TestResult {
    let cases = [
        ("any", None),
        ("24h", Some(DAY_MS)),
        ("7d", Some(7 * DAY_MS)),
        ("30d", Some(30 * DAY_MS)),
    ];
    for (value, window) in cases {
        let (body, req, before, after) = jobs_request(&format!("since={value}")).await?;
        match window {
            None => assert_eq!(req.since_ms, None, "{value}"),
            Some(w) => {
                let got = req.since_ms.ok_or("since_ms")?;
                assert!((before - w..=after - w).contains(&got), "{value}");
            }
        }
        assert_eq!(body.pointer("/filters/since"), Some(&json!(value)));
        assert_eq!(body.get("filtered"), Some(&json!(value != "any")));
    }
    Ok(())
}

#[tokio::test]
async fn archived_filter_takes_zero_or_one_and_is_not_a_filter() -> TestResult {
    for (query, archived) in [("", false), ("archived=0", false), ("archived=1", true)] {
        let (body, req, _, _) = jobs_request(query).await?;
        assert_eq!(req.archived, archived, "{query}");
        assert_eq!(body.pointer("/filters/archived"), Some(&json!(archived)));
        assert_eq!(body.get("filtered"), Some(&json!(false)), "{query}");
    }
    Ok(())
}

#[tokio::test]
async fn text_filters_pass_plain_values_and_skip_empty_ones() -> TestResult {
    let at_cap = "r".repeat(MAX_FILTER_TEXT);
    for field in ["box", "repo"] {
        let cases = [
            (format!("{field}=org%2Fname"), Some("org/name")),
            (format!("{field}=my+box"), Some("my box")),
            (format!("{field}=Mixed-Case_1.x"), Some("Mixed-Case_1.x")),
            (format!("{field}={at_cap}"), Some(at_cap.as_str())),
            (format!("{field}="), None),
        ];
        for (query, sent) in cases {
            let (body, req, _, _) = jobs_request(&query).await?;
            let got = if field == "box" { req.r#box } else { req.repo };
            assert_eq!(got.as_deref(), sent, "{query}");
            let pointer = format!("/filters/{field}");
            assert_eq!(body.pointer(&pointer), Some(&json!(sent.unwrap_or(""))));
            assert_eq!(
                body.get("filtered"),
                Some(&json!(sent.is_some())),
                "{query}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn all_filters_combine_in_one_request() -> TestResult {
    let (body, req, _, _) =
        jobs_request("status=failed&box=b1&repo=o%2Fr&since=7d&archived=1&").await?;
    assert_eq!(req.state, Some(i32::from(JobState::Failed)));
    assert_eq!(req.r#box.as_deref(), Some("b1"));
    assert_eq!(req.repo.as_deref(), Some("o/r"));
    assert!(req.since_ms.is_some());
    assert!(req.archived);
    assert_eq!(
        body.get("filters"),
        Some(
            &json!({"status": "failed", "box": "b1", "repo": "o/r", "since": "7d", "archived": true})
        )
    );
    Ok(())
}

struct Hostile {
    field: &'static str,
    name: &'static str,
    query: String,
}

fn hostile_values() -> Vec<(&'static str, String)> {
    vec![
        ("cr", "a%0Db".to_owned()),
        ("lf", "a%0Ab".to_owned()),
        ("crlf", "a%0D%0Ab".to_owned()),
        ("nul", "a%00b".to_owned()),
        ("tab", "a%09b".to_owned()),
        ("del", "a%7Fb".to_owned()),
        ("nel", "a%C2%85b".to_owned()),
        ("u2028", "a%E2%80%A8b".to_owned()),
        ("u2029", "a%E2%80%A9b".to_owned()),
        ("bidi override", "a%E2%80%AEb".to_owned()),
        ("non-ascii", "caf%C3%A9".to_owned()),
        ("invalid utf-8", "a%FFb".to_owned()),
        ("over cap", "a".repeat(MAX_FILTER_TEXT + 1)),
        ("leading space", "+running".to_owned()),
        ("trailing space", "running+".to_owned()),
        ("whitespace only", "+++".to_owned()),
    ]
}

fn hostile() -> Vec<Hostile> {
    let mut rows = Vec::new();
    let fields = ["status", "box", "repo", "since", "archived"];
    for field in fields {
        for (name, value) in hostile_values() {
            rows.push(Hostile {
                field,
                name,
                query: format!("{field}={value}"),
            });
        }
        let ok = match field {
            "status" => "running",
            "since" => "24h",
            "archived" => "1",
            _ => "x",
        };
        rows.push(Hostile {
            field,
            name: "duplicate identical",
            query: format!("{field}={ok}&{field}={ok}"),
        });
        rows.push(Hostile {
            field,
            name: "duplicate with empty",
            query: format!("{field}=&{field}={ok}"),
        });
        rows.push(Hostile {
            field,
            name: "key case variant",
            query: format!("{}={ok}", field.to_uppercase()),
        });
        rows.push(Hostile {
            field,
            name: "key decorated",
            query: format!("{field}%20={ok}"),
        });
        rows.push(Hostile {
            field,
            name: "key percent-encoded",
            query: {
                let (first, rest) = field.split_at(1);
                format!(
                    "%{:02X}{rest}={ok}",
                    first.bytes().next().unwrap_or_default()
                )
            },
        });
    }
    let closed = [
        ("status", "Running"),
        ("status", "RUNNING"),
        ("status", "succeeded"),
        ("status", "needs-me"),
        ("status", ""),
        ("since", "24H"),
        ("since", "1h"),
        ("since", "Any"),
        ("since", ""),
        ("archived", "true"),
        ("archived", "2"),
        ("archived", ""),
    ];
    for (field, value) in closed {
        rows.push(Hostile {
            field,
            name: "outside closed list",
            query: format!("{field}={value}"),
        });
    }
    for field in ["status", "since", "archived"] {
        rows.push(Hostile {
            field,
            name: "no equals sign",
            query: field.to_owned(),
        });
    }
    rows.push(Hostile {
        field: "query",
        name: "unknown key",
        query: "page=2".to_owned(),
    });
    rows.push(Hostile {
        field: "query",
        name: "over query cap",
        query: "&".repeat(MAX_JOBS_QUERY + 1),
    });
    rows
}

#[tokio::test]
async fn hostile_filters_are_400_before_any_upstream_call() -> TestResult {
    for row in hostile() {
        let fake = signed_in_fake().await?;
        let res = send(&format!("/api/jobs?{}", row.query), Some(COOKIE), &fake).await?;
        let label = format!("{} {}", row.field, row.name);
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{label}");
        assert_eq!(res.json()?, json!({"error": BAD}), "{label}");
        assert_eq!(res.cache(), Some("no-store"), "{label}");
        assert!(fake.calls().is_empty(), "{label}");
    }
    Ok(())
}

#[tokio::test]
async fn hostile_positive_controls_reach_upstream() -> TestResult {
    let controls = [
        "status=running",
        "box=x",
        "repo=x",
        "since=24h",
        "archived=1",
        &"&".repeat(MAX_JOBS_QUERY),
        "box=a+b",
    ];
    for query in controls {
        jobs_request(query).await?;
    }
    Ok(())
}

struct Mapped {
    code: Code,
    status: StatusCode,
    body: Value,
}

fn mapped() -> Vec<Mapped> {
    let m = |code, status, error: &str, message: &str| Mapped {
        code,
        status,
        body: json!({"error": error, "message": message}),
    };
    vec![
        Mapped {
            code: Code::Unauthenticated,
            status: StatusCode::UNAUTHORIZED,
            body: json!({"error": "unauthenticated"}),
        },
        m(
            Code::PermissionDenied,
            StatusCode::FORBIDDEN,
            "forbidden",
            "You do not have access to this page.",
        ),
        m(
            Code::NotFound,
            StatusCode::NOT_FOUND,
            "not found",
            "Not found.",
        ),
        m(
            Code::Unavailable,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "Fleet server is unreachable. Try again.",
        ),
        m(
            Code::DeadlineExceeded,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "Fleet server is unreachable. Try again.",
        ),
        m(
            Code::FailedPrecondition,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Something went wrong.",
        ),
        m(
            Code::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Something went wrong.",
        ),
        m(
            Code::Unknown,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Something went wrong.",
        ),
        m(
            Code::Cancelled,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Something went wrong.",
        ),
    ]
}

#[tokio::test]
async fn upstream_errors_map_to_fixed_status_and_message() -> TestResult {
    for (path, method) in [
        ("/api/boxes", "ListBoxesPage"),
        ("/api/jobs", "ListJobsPage"),
    ] {
        for case in mapped() {
            let fake = signed_in_fake().await?;
            fake.script(method, Reply::Status(case.code))?;
            let res = send(path, Some(COOKIE), &fake).await?;
            let label = format!("{path} {:?}", case.code);
            assert_eq!(res.status, case.status, "{label}");
            assert_eq!(res.json()?, case.body, "{label}");
            assert_eq!(res.cache(), Some("no-store"), "{label}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn slow_upstream_is_503_after_the_call_timeout() -> TestResult {
    for (path, method) in [
        ("/api/boxes", "ListBoxesPage"),
        ("/api/jobs", "ListJobsPage"),
    ] {
        let fake = signed_in_fake().await?;
        fake.script(method, Reply::Slow(Duration::from_secs(30)))?;
        let res = send(path, Some(COOKIE), &fake).await?;
        assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(
            res.json()?,
            json!({"error": "unavailable", "message": "Fleet server is unreachable. Try again."})
        );
    }
    Ok(())
}
