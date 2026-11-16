//! F14 `GET /api/jobs/{id}`: job detail with its paged transcript, against the fake upstream.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::time::Duration;

use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use fake::{Call, Fake, Reply};
use s4_prerender_stream::fleet::v1::{
    GetJobRequest, GetSessionReply, Job, JobState, JobSummary, ReadTranscriptReply,
    ReadTranscriptRequest, TranscriptChunk,
};
use s4_prerender_stream::{
    CUT_SOME_TEXT, CUT_UNKNOWN, EMPTY_ENDED, EMPTY_NOT_STARTED, EMPTY_PENDING, LogLimits,
    MAX_JOB_QUERY, MAX_PAGES, MAX_PR_URL, MAX_TRANSCRIPT_BYTES, MAX_TRANSCRIPT_ENTRIES,
    MESSAGE_NOT_FOUND, MESSAGE_UNAVAILABLE, PAGE_LIMIT, Upstream, WebProxy,
};
use serde_json::{Value, json};
use tonic::{Code, transport::Channel};
use tower::ServiceExt;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;
type Error = Box<dyn std::error::Error + Send + Sync>;

const OUTER: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_millis(500);
const COOKIE: &str = "__Host-fleet_session=sid-abc123";
const JOB: &str = "/api/jobs/42";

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

async fn send_with(path: &str, fake: &Fake, max_pages: usize) -> Result<Answer, Error> {
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(
        channel,
        CALL_TIMEOUT,
        s4_prerender_stream::ClientToken::fixed("test-client-token")?,
    )
    .with_max_pages(max_pages);
    let stream = LogLimits::default();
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

async fn send(path: &str, fake: &Fake) -> Result<Answer, Error> {
    send_with(path, fake, MAX_PAGES).await
}

fn calls_of(fake: &Fake, method: &str) -> Vec<Call> {
    fake.calls()
        .into_iter()
        .filter(|c| c.method == method)
        .collect()
}

fn job(state: JobState) -> Job {
    Job {
        job_id: "42".to_owned(),
        state: state.into(),
        repo: "o/r".to_owned(),
        base_ref: "main".to_owned(),
        prompt: "fix it".to_owned(),
        created_at_ms: 1_700_000_000_000,
        ..Job::default()
    }
}

fn chunk(seq: u64, text: &str) -> TranscriptChunk {
    TranscriptChunk {
        seq,
        ts_ms: 0,
        text: text.to_owned(),
        truncated: false,
    }
}

fn page(chunks: Vec<TranscriptChunk>, done: bool) -> Reply {
    Reply::ok(&ReadTranscriptReply { chunks, done })
}

fn summary_of(body: &Value) -> Value {
    let at = |k: &str| body.pointer(&format!("/transcript/{k}")).cloned();
    json!({"raw": at("raw"), "cut": at("cut"), "cutText": at("cutText")})
}

fn entry_count(body: &Value) -> Option<usize> {
    body.pointer("/transcript/entries")
        .and_then(Value::as_array)
        .map(Vec::len)
}

fn after_seqs(fake: &Fake) -> Result<Vec<u64>, Error> {
    calls_of(fake, "ReadTranscript")
        .iter()
        .map(|c| Ok(c.decode::<ReadTranscriptRequest>()?.after_seq))
        .collect()
}

#[tokio::test]
async fn detail_carries_job_summary_and_paged_transcript() -> TestResult {
    let fake = signed_in_fake().await?;
    let mut j = job(JobState::Succeeded);
    j.branch = Some("fleet/42".to_owned());
    j.pr_url = Some("https://github.com/o/r/pull/7".to_owned());
    j.error = Some("boom".to_owned());
    j.phase = "push".to_owned();
    j.progress = "3/4".to_owned();
    j.summary = Some(JobSummary {
        turns: Some(3),
        duration_ms: Some(1500),
        tool_calls: Some(9),
        tool_errors: Some(1),
        cost_est_usd: Some(0.25),
        stop_reason: Some("end_turn".to_owned()),
        ..JobSummary::default()
    });
    fake.script("GetJob", Reply::ok(&j))?;
    fake.script_queue(
        "ReadTranscript",
        vec![
            page(vec![chunk(1, "a"), chunk(2, "b")], false),
            page(vec![chunk(3, "c")], true),
        ],
    )?;
    let res = send(JOB, &fake).await?;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.cache(), Some("no-store"));
    let body = res.json()?;
    let now = body["nowMs"].as_i64().ok_or("nowMs")?;
    assert!(now > 0);
    let entries = body["transcript"]["entries"].clone();
    assert_eq!(entries.as_array().map(Vec::len), Some(3));
    assert_eq!(entries[2]["kind"], json!("Raw"));
    assert_eq!(entries[2]["title"], json!("c"));
    assert_eq!(
        body,
        json!({
            "job": {
                "id": "42", "status": "done", "repo": "o/r", "baseRef": "main",
                "branch": "fleet/42", "phase": "push", "progress": "3/4", "error": "boom",
                "prUrl": "https://github.com/o/r/pull/7", "prLink": true,
                "createdMs": 1_700_000_000_000_u64, "prompt": "fix it"
            },
            "summary": {
                "turns": 3, "durationMs": 1500, "toolCalls": 9, "toolErrors": 1,
                "costEstUsd": 0.25, "stopReason": "end_turn"
            },
            "nowMs": now,
            "raw": false,
            "transcript": {
                "entries": entries, "raw": "a\nb\nc", "cut": false, "cutText": "", "failureId": null
            },
            "empty": null
        })
    );
    let get = calls_of(&fake, "GetJob");
    assert_eq!(get.len(), 1);
    assert_eq!(get[0].decode::<GetJobRequest>()?.job_id, "42");
    assert_eq!(get[0].session, vec!["sid-abc123".to_owned()]);
    let reads = calls_of(&fake, "ReadTranscript");
    assert_eq!(reads.len(), 2);
    for read in &reads {
        let req = read.decode::<ReadTranscriptRequest>()?;
        assert_eq!(req.job_id, "42");
        assert_eq!(req.limit, PAGE_LIMIT);
    }
    assert_eq!(after_seqs(&fake)?, vec![0, 2]);
    Ok(())
}

#[tokio::test]
async fn pretty_view_pairs_tool_results_and_names_the_failure() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Failed)))?;
    let tool_use = json!({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "make\r\nrm -rf x"}}
    ]}});
    let tool_result = json!({"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": "exit 2"}
    ]}});
    let result = json!({"type": "result", "subtype": "error", "result": "failed", "num_turns": 2});
    fake.script(
        "ReadTranscript",
        page(
            vec![
                chunk(1, &tool_use.to_string()),
                chunk(2, &tool_result.to_string()),
                chunk(3, &result.to_string()),
            ],
            true,
        ),
    )?;
    let body = send(JOB, &fake).await?.json()?;
    let t = &body["transcript"];
    assert_eq!(entry_count(&body), Some(2));
    assert_eq!(t["entries"][0]["kind"], json!("Tool"));
    assert_eq!(t["entries"][0]["title"], json!("Bash: make"));
    assert_eq!(t["entries"][0]["result"], json!("failed"));
    assert_eq!(t["entries"][0]["output"], json!("exit 2"));
    assert_eq!(t["entries"][1]["kind"], json!("Result"));
    assert_eq!(t["entries"][1]["stats"]["turns"], json!(2.0));
    assert_eq!(t["failureId"], json!("e-0"));
    assert_eq!(t["raw"].as_str().map(|r| r.lines().count()), Some(3));
    Ok(())
}

#[tokio::test]
async fn absent_optionals_are_null() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    fake.script("ReadTranscript", page(vec![chunk(1, "x")], true))?;
    let body = send(JOB, &fake).await?.json()?;
    assert_eq!(body["summary"], Value::Null);
    assert_eq!(body["job"]["branch"], Value::Null);
    assert_eq!(body["job"]["error"], Value::Null);
    assert_eq!(body["job"]["prUrl"], Value::Null);
    assert_eq!(body["job"]["prLink"], json!(false));
    assert_eq!(body["job"]["status"], json!("running"));
    Ok(())
}

struct IdCase {
    name: &'static str,
    path: String,
}

fn id_case(name: &'static str, id: &str) -> IdCase {
    IdCase {
        name,
        path: format!("/api/jobs/{id}"),
    }
}

#[tokio::test]
async fn hostile_ids_are_400_before_any_upstream_call() -> TestResult {
    let over = (i128::from(i64::MAX) + 1).to_string();
    let cases = [
        id_case("zero", "0"),
        id_case("leading zero", "042"),
        id_case("twenty digits", "12345678901234567890"),
        id_case("i64 max plus one", &over),
        id_case("negative", "-1"),
        id_case("plus sign", "+1"),
        id_case("encoded plus", "%2B1"),
        id_case("leading space", "%201"),
        id_case("trailing space", "1%20"),
        id_case("tab", "1%09"),
        id_case("newline", "1%0A"),
        id_case("arabic-indic one", "%D9%A1"),
        id_case("fullwidth one", "%EF%BC%91"),
        id_case("percent-encoded digit", "%31"),
        id_case("empty", ""),
        id_case("hex", "0x1"),
        id_case("letters", "abc"),
        id_case("dot", "1.0"),
        id_case("double dot", ".."),
    ];
    for case in &cases {
        let fake = signed_in_fake().await?;
        fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
        let res = send(&case.path, &fake).await?;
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
    Ok(())
}

#[tokio::test]
async fn edge_ids_reach_get_job() -> TestResult {
    let max = i64::MAX.to_string();
    for id in ["1", "9", "10", max.as_str()] {
        let fake = signed_in_fake().await?;
        fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
        let res = send(&format!("/api/jobs/{id}"), &fake).await?;
        assert_eq!(res.status, StatusCode::OK, "{id}");
        let get = calls_of(&fake, "GetJob");
        assert_eq!(get.len(), 1, "{id}");
        assert_eq!(get[0].decode::<GetJobRequest>()?.job_id, id);
    }
    Ok(())
}

#[tokio::test]
async fn raw_is_a_closed_list() -> TestResult {
    let long = format!("raw=1{}", "&".repeat(MAX_JOB_QUERY));
    let hostile = [
        "raw=2",
        "raw=",
        "raw",
        "raw=true",
        "raw=yes",
        "raw=%31",
        "raw=1%20",
        "raw=+1",
        "RAW=1",
        "raw=1&raw=1",
        "raw=0&raw=1",
        "x=1",
        "raw=1&x=1",
        long.as_str(),
    ];
    for query in hostile {
        let fake = signed_in_fake().await?;
        let res = send(&format!("{JOB}?{query}"), &fake).await?;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(res.json()?, json!({"error": "bad request"}), "{query}");
        assert!(fake.calls().is_empty(), "{query}");
    }
    for (path, raw) in [
        (JOB.to_owned(), false),
        (format!("{JOB}?"), false),
        (format!("{JOB}?raw=0"), false),
        (format!("{JOB}?raw=1"), true),
    ] {
        let fake = signed_in_fake().await?;
        let res = send(&path, &fake).await?;
        assert_eq!(res.status, StatusCode::OK, "{path}");
        assert_eq!(res.json()?["raw"], json!(raw), "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn pr_link_only_for_plain_https() -> TestResult {
    let long = format!("https://github.com/{}", "a".repeat(MAX_PR_URL));
    let just_fits = format!(
        "https://g.io/{}",
        "a".repeat(MAX_PR_URL - "https://g.io/".len())
    );
    let cases: [(&str, &str, bool); 23] = [
        ("https", "https://github.com/o/r/pull/1", true),
        ("https at cap", just_fits.as_str(), true),
        ("http", "http://github.com/o/r/pull/1", false),
        ("javascript", "javascript:alert(1)", false),
        ("javascript mixed case", "JaVaScRiPt:alert(1)", false),
        ("data", "data:text/html,<script>alert(1)</script>", false),
        ("vbscript", "vbscript:msgbox", false),
        ("upper https", "HTTPS://github.com/o/r/pull/1", false),
        ("leading space", " https://github.com/o/r/pull/1", false),
        ("leading tab", "\thttps://github.com/o/r/pull/1", false),
        ("userinfo", "https://a@b.example/x", false),
        ("userinfo with password", "https://a:p@b.example/x", false),
        ("password only", "https://:p@b.example/x", false),
        ("non-ascii host", "https://gith\u{fc}b.com/", false),
        ("backslash", "https:\\\\evil.example/x", false),
        (
            "backslash in path",
            "https://github.com\\@evil.example/",
            false,
        ),
        ("embedded cr lf", "https://github.com/o\r\n/r", false),
        ("embedded lf", "https://git\nhub.com/", false),
        ("nel", "https://github.com/\u{85}x", false),
        ("line separator", "https://github.com/\u{2028}x", false),
        ("over-long", long.as_str(), false),
        ("relative", "//github.com/o/r", false),
        ("empty", "", false),
    ];
    for (name, url, link) in cases {
        let fake = signed_in_fake().await?;
        let mut j = job(JobState::Succeeded);
        j.pr_url = Some(url.to_owned());
        fake.script("GetJob", Reply::ok(&j))?;
        let body = send(JOB, &fake).await?.json()?;
        assert_eq!(body["job"]["prLink"], json!(link), "{name}");
        assert_eq!(body["job"]["prUrl"], json!(url), "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn repeated_seq_stops_the_loop() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    fake.script(
        "ReadTranscript",
        page(vec![chunk(1, "a"), chunk(2, "b")], false),
    )?;
    let body = send(JOB, &fake).await?.json()?;
    assert_eq!(calls_of(&fake, "ReadTranscript").len(), 2);
    assert_eq!(after_seqs(&fake)?, vec![0, 2]);
    assert_eq!(
        summary_of(&body),
        json!({"raw": "a\nb", "cut": true, "cutText": CUT_UNKNOWN})
    );
    Ok(())
}

#[tokio::test]
async fn backwards_seq_stops_the_loop() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    fake.script_queue(
        "ReadTranscript",
        vec![
            page(vec![chunk(5, "a")], false),
            page(vec![chunk(6, "b"), chunk(3, "c")], false),
            page(vec![chunk(9, "d")], true),
        ],
    )?;
    let body = send(JOB, &fake).await?.json()?;
    assert_eq!(calls_of(&fake, "ReadTranscript").len(), 2);
    assert_eq!(
        summary_of(&body),
        json!({"raw": "a", "cut": true, "cutText": CUT_UNKNOWN})
    );
    Ok(())
}

#[tokio::test]
async fn seq_zero_on_the_first_page_stops_the_loop() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    fake.script("ReadTranscript", page(vec![chunk(0, "a")], false))?;
    let body = send(JOB, &fake).await?.json()?;
    assert_eq!(calls_of(&fake, "ReadTranscript").len(), 1);
    assert_eq!(body["transcript"]["cut"], json!(true));
    assert_eq!(body["empty"], json!(EMPTY_PENDING));
    Ok(())
}

#[tokio::test]
async fn empty_page_ends_the_loop() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    fake.script_queue(
        "ReadTranscript",
        vec![page(vec![chunk(1, "a")], false), page(vec![], false)],
    )?;
    let body = send(JOB, &fake).await?.json()?;
    assert_eq!(calls_of(&fake, "ReadTranscript").len(), 2);
    assert_eq!(
        summary_of(&body),
        json!({"raw": "a", "cut": false, "cutText": ""})
    );
    Ok(())
}

fn pages(n: u64, last_done: bool) -> Vec<Reply> {
    (1..=n)
        .map(|i| page(vec![chunk(i, "x")], last_done && i == n))
        .collect()
}

#[tokio::test]
async fn page_cap_stops_one_page_over() -> TestResult {
    let cap = 3;
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    fake.script_queue("ReadTranscript", pages(4, true))?;
    let body = send_with(JOB, &fake, cap).await?.json()?;
    assert_eq!(calls_of(&fake, "ReadTranscript").len(), cap);
    assert_eq!(body["transcript"]["cut"], json!(true));
    assert_eq!(body["transcript"]["cutText"], json!(CUT_UNKNOWN));
    assert_eq!(entry_count(&body), Some(cap));
    Ok(())
}

#[tokio::test]
async fn page_cap_reached_with_done_is_whole() -> TestResult {
    let cap = 3;
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    fake.script_queue("ReadTranscript", pages(3, true))?;
    let body = send_with(JOB, &fake, cap).await?.json()?;
    assert_eq!(calls_of(&fake, "ReadTranscript").len(), cap);
    assert_eq!(body["transcript"]["cut"], json!(false));
    Ok(())
}

#[tokio::test]
async fn default_page_cap_is_max_pages() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    let over = u64::try_from(MAX_PAGES)? + 1;
    fake.script_queue("ReadTranscript", pages(over, true))?;
    let body = send(JOB, &fake).await?.json()?;
    assert_eq!(calls_of(&fake, "ReadTranscript").len(), MAX_PAGES);
    assert_eq!(body["transcript"]["cut"], json!(true));
    Ok(())
}

#[tokio::test]
async fn entry_cap_counts_dropped_entries() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    let total = u64::try_from(MAX_TRANSCRIPT_ENTRIES)? + 2;
    let chunks: Vec<TranscriptChunk> = (1..=total).map(|i| chunk(i, "x")).collect();
    fake.script("ReadTranscript", page(chunks, true))?;
    let body = send(JOB, &fake).await?.json()?;
    assert_eq!(entry_count(&body), Some(MAX_TRANSCRIPT_ENTRIES));
    assert_eq!(
        body["transcript"]["cutText"],
        json!("Transcript cut: at least 2 entries not shown.")
    );
    Ok(())
}

#[tokio::test]
async fn entry_cap_names_one_entry() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    let total = u64::try_from(MAX_TRANSCRIPT_ENTRIES)? + 1;
    let chunks: Vec<TranscriptChunk> = (1..=total).map(|i| chunk(i, "x")).collect();
    fake.script("ReadTranscript", page(chunks, true))?;
    let body = send(JOB, &fake).await?.json()?;
    assert_eq!(
        body["transcript"]["cutText"],
        json!("Transcript cut: at least 1 entry not shown.")
    );
    Ok(())
}

#[tokio::test]
async fn text_cap_counts_bytes_and_keeps_char_boundaries() -> TestResult {
    let fits = "é".repeat(MAX_TRANSCRIPT_BYTES / 2);
    assert!(fits.chars().count() < MAX_TRANSCRIPT_BYTES);
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    fake.script("ReadTranscript", page(vec![chunk(1, &fits)], true))?;
    let body = send(JOB, &fake).await?.json()?;
    assert_eq!(body["transcript"]["cut"], json!(false));
    assert_eq!(body["transcript"]["raw"], json!(fits));

    let over = format!("a{fits}");
    assert!(over.chars().count() < MAX_TRANSCRIPT_BYTES);
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    fake.script(
        "ReadTranscript",
        page(vec![chunk(1, &over), chunk(2, "after")], true),
    )?;
    let body = send(JOB, &fake).await?.json()?;
    let kept = body["transcript"]["raw"].as_str().ok_or("raw")?;
    assert_eq!(kept.len(), MAX_TRANSCRIPT_BYTES - 1);
    assert!(over.starts_with(kept));
    assert_eq!(entry_count(&body), Some(1));
    assert_eq!(body["transcript"]["cut"], json!(true));
    assert_eq!(
        body["transcript"]["cutText"],
        json!("Transcript cut: at least 1 entry not shown.")
    );
    Ok(())
}

#[tokio::test]
async fn text_cap_alone_says_some_text() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    let over = "a".repeat(MAX_TRANSCRIPT_BYTES + 1);
    fake.script("ReadTranscript", page(vec![chunk(1, &over)], true))?;
    let body = send(JOB, &fake).await?.json()?;
    assert_eq!(body["transcript"]["cutText"], json!(CUT_SOME_TEXT));
    Ok(())
}

#[tokio::test]
async fn empty_state_follows_status() -> TestResult {
    let cases = [
        (JobState::Queued, json!(EMPTY_NOT_STARTED)),
        (JobState::Running, json!(EMPTY_PENDING)),
        (JobState::Succeeded, json!(EMPTY_ENDED)),
        (JobState::Failed, json!(EMPTY_ENDED)),
        (JobState::Lost, json!(EMPTY_ENDED)),
        (JobState::Cancelled, json!(EMPTY_ENDED)),
        (JobState::Unspecified, json!(EMPTY_ENDED)),
    ];
    for (state, empty) in cases {
        let fake = signed_in_fake().await?;
        fake.script("GetJob", Reply::ok(&job(state)))?;
        let body = send(JOB, &fake).await?.json()?;
        assert_eq!(body["empty"], empty, "{state:?}");
        assert_eq!(body["transcript"]["cut"], json!(false), "{state:?}");
    }
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Queued)))?;
    fake.script("ReadTranscript", page(vec![chunk(1, "a")], true))?;
    assert_eq!(send(JOB, &fake).await?.json()?["empty"], Value::Null);
    Ok(())
}

#[tokio::test]
async fn get_job_not_found_is_404_without_transcript_reads() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::Status(Code::NotFound))?;
    let res = send(JOB, &fake).await?;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(res.cache(), Some("no-store"));
    assert_eq!(
        res.json()?,
        json!({"error": "not found", "message": MESSAGE_NOT_FOUND})
    );
    assert_eq!(calls_of(&fake, "ReadTranscript"), Vec::<Call>::new());
    Ok(())
}

#[tokio::test]
async fn transcript_failure_maps_through_page_error() -> TestResult {
    let fake = signed_in_fake().await?;
    fake.script("GetJob", Reply::ok(&job(JobState::Running)))?;
    fake.script_queue(
        "ReadTranscript",
        vec![
            page(vec![chunk(1, "a")], false),
            Reply::Status(Code::Unavailable),
        ],
    )?;
    let res = send(JOB, &fake).await?;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        res.json()?,
        json!({"error": "unavailable", "message": MESSAGE_UNAVAILABLE})
    );
    assert_eq!(calls_of(&fake, "ReadTranscript").len(), 2);
    Ok(())
}

#[tokio::test]
async fn signed_out_is_401_without_job_calls() -> TestResult {
    let fake = Fake::start().await?;
    fake.script("GetSession", Reply::Status(Code::Unauthenticated))?;
    let res = send(JOB, &fake).await?;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    assert_eq!(calls_of(&fake, "GetJob"), Vec::<Call>::new());
    Ok(())
}
