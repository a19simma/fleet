//! F14 `GET /api/jobs/{id}`: one job with its bounded transcript.
//!
//! Copies the fleet-ui job page load: `GetJob`, then `ReadTranscript` pages
//! of [`PAGE_LIMIT`] chunks until the reply is done, a page is empty, a page
//! does not advance `seq`, or the page cap passes. The id and the query are
//! checked in [`job_gate`] before the session lookup, so a hostile request
//! is 400 with no upstream call. fleet-ui checks neither.
//!
//! The transcript goes out as plain lines. The pretty entry view of fleet-ui
//! `buildTranscript` is not built here.

use axum::{
    Extension, Json,
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use crate::{
    Session, Upstream,
    fleet::v1::{
        GetJobRequest, Job, JobSummary, ReadTranscriptRequest, fleet_jobs_client::FleetJobsClient,
    },
    page_error::call,
    pages::{Status, bad_request, now_ms},
    session::no_store,
};

/// Chunks asked for per `ReadTranscript` call, copied from fleet-ui.
pub const PAGE_LIMIT: u32 = 500;
/// Most `ReadTranscript` calls one request makes, copied from fleet-ui.
pub const MAX_PAGES: usize = 20;
/// Most transcript lines one response carries.
pub const MAX_TRANSCRIPT_LINES: usize = 2000;
/// Most transcript text one response carries, in bytes, newlines included.
pub const MAX_TRANSCRIPT_BYTES: usize = 256 * 1024;
/// Longest PR URL that still renders as a link, in bytes.
pub const MAX_PR_URL: usize = 2048;
/// Longest `/api/jobs/{id}` query string, in bytes.
pub const MAX_JOB_QUERY: usize = 64;

/// Empty state of a queued job.
pub const EMPTY_NOT_STARTED: &str = "No transcript yet. The job has not started.";
/// Empty state of an ended job.
pub const EMPTY_ENDED: &str = "The job ended without a transcript.";
/// Empty state of any other job.
pub const EMPTY_PENDING: &str = "No transcript yet.";
/// Cut text when the page loop stopped before the transcript was done.
pub const CUT_UNKNOWN: &str = "Transcript cut: the count of entries not shown is unknown.";
/// Cut text when only part of one line was dropped.
pub const CUT_SOME_TEXT: &str = "Transcript cut: some text not shown.";

const RAW_VALUES: [(&str, bool); 2] = [("0", false), ("1", true)];

/// A validated `/api/jobs/{id}` request.
#[derive(Clone, Debug)]
pub(crate) struct JobQuery {
    id: String,
    raw: bool,
}

pub(crate) fn parse_id(raw: &str) -> Option<String> {
    let shaped = raw.bytes().all(|b| b.is_ascii_digit()) && !raw.starts_with('0');
    (shaped && raw.parse::<i64>().is_ok()).then(|| raw.to_owned())
}

fn parse_raw(query: Option<&str>) -> Option<bool> {
    let query = query.unwrap_or_default();
    if query.len() > MAX_JOB_QUERY {
        return None;
    }
    let mut raw = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let value = pair.strip_prefix("raw=")?;
        let (_, on) = RAW_VALUES.iter().find(|(name, _)| *name == value)?;
        if raw.replace(*on).is_some() {
            return None;
        }
    }
    Some(raw.unwrap_or(false))
}

fn parse_request(path: &str, query: Option<&str>) -> Option<JobQuery> {
    let id = parse_id(path.strip_prefix("/api/jobs/")?)?;
    Some(JobQuery {
        id,
        raw: parse_raw(query)?,
    })
}

/// Check the id and `?raw` ahead of the session middleware.
///
/// A hostile request is 400 `{"error":"bad request"}` with no upstream call.
pub(crate) async fn job_gate(mut req: Request, next: Next) -> Response {
    match parse_request(req.uri().path(), req.uri().query()) {
        Some(query) => {
            req.extensions_mut().insert(query);
            next.run(req).await
        }
        None => bad_request(),
    }
}

/// True when `url` is a plain `https://` URL a link may point at.
///
/// Stricter than fleet-ui `isHttpsUrl`: the raw text must already be in the
/// form the URL parser would produce, so no case variant, whitespace, control
/// character, backslash, non-ASCII byte or userinfo passes.
fn is_https_link(url: &str) -> bool {
    let plain = url.len() <= MAX_PR_URL
        && url.starts_with("https://")
        && url
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && b != b'\\');
    plain && url::Url::parse(url).is_ok_and(|u| u.username().is_empty() && u.password().is_none())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JobView {
    id: String,
    status: Status,
    repo: String,
    base_ref: String,
    branch: Option<String>,
    phase: String,
    progress: String,
    error: Option<String>,
    pr_url: Option<String>,
    pr_link: bool,
    created_ms: u64,
    prompt: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SummaryView {
    turns: Option<u64>,
    duration_ms: Option<u64>,
    tool_calls: Option<u64>,
    tool_errors: Option<u64>,
    cost_est_usd: Option<f64>,
    stop_reason: Option<String>,
}

impl From<JobSummary> for SummaryView {
    fn from(s: JobSummary) -> Self {
        Self {
            turns: s.turns,
            duration_ms: s.duration_ms,
            tool_calls: s.tool_calls,
            tool_errors: s.tool_errors,
            cost_est_usd: s.cost_est_usd,
            stop_reason: s.stop_reason,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TranscriptView {
    lines: Vec<String>,
    cut: bool,
    cut_text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JobBody {
    job: JobView,
    summary: Option<SummaryView>,
    now_ms: i64,
    raw: bool,
    transcript: TranscriptView,
    empty: Option<&'static str>,
}

#[derive(Default)]
struct Bounded {
    lines: Vec<String>,
    bytes: usize,
    dropped: usize,
    clipped: bool,
}

impl Bounded {
    fn push(&mut self, mut line: String) {
        if self.lines.len() >= MAX_TRANSCRIPT_LINES || self.bytes >= MAX_TRANSCRIPT_BYTES {
            self.dropped += 1;
            return;
        }
        let room = MAX_TRANSCRIPT_BYTES - self.bytes;
        if line.len() > room {
            let cut = (0..=room)
                .rev()
                .find(|&i| line.is_char_boundary(i))
                .unwrap_or_default();
            line.truncate(cut);
            self.clipped = true;
        }
        self.bytes += line.len() + 1;
        self.lines.push(line);
    }

    fn finish(self, page_cut: bool) -> TranscriptView {
        let noun = if self.dropped == 1 {
            "entry"
        } else {
            "entries"
        };
        let cut_text = if self.dropped > 0 {
            format!(
                "Transcript cut: at least {} {noun} not shown.",
                self.dropped
            )
        } else if self.clipped {
            CUT_SOME_TEXT.to_owned()
        } else if page_cut {
            CUT_UNKNOWN.to_owned()
        } else {
            String::new()
        };
        TranscriptView {
            cut: self.dropped > 0 || self.clipped || page_cut,
            cut_text,
            lines: self.lines,
        }
    }
}

const fn empty_text(status: Status) -> &'static str {
    match status {
        Status::Queued => EMPTY_NOT_STARTED,
        s if s.ended() => EMPTY_ENDED,
        _ => EMPTY_PENDING,
    }
}

fn job_view(job: Job) -> (JobView, Option<SummaryView>) {
    let pr_link = job.pr_url.as_deref().is_some_and(is_https_link);
    let view = JobView {
        id: job.job_id,
        status: Status::from_job(job.state),
        repo: job.repo,
        base_ref: job.base_ref,
        branch: job.branch,
        phase: job.phase,
        progress: job.progress,
        error: job.error,
        pr_url: job.pr_url,
        pr_link,
        created_ms: job.created_at_ms,
        prompt: job.prompt,
    };
    (view, job.summary.map(SummaryView::from))
}

pub(crate) async fn job(
    session: Session,
    State(upstream): State<Upstream>,
    Extension(query): Extension<JobQuery>,
) -> Response {
    let limit = upstream.call_timeout();
    let mut client = FleetJobsClient::with_interceptor(upstream.channel(), session.read());
    let job = match call(
        limit,
        client.get_job(GetJobRequest {
            job_id: query.id.clone(),
        }),
    )
    .await
    {
        Ok(job) => job,
        Err(err) => return err.into_response(),
    };
    let mut bounded = Bounded::default();
    let mut after_seq = 0;
    let mut done = false;
    let mut pages = 0;
    while !done && pages < upstream.max_pages() {
        let request = ReadTranscriptRequest {
            job_id: query.id.clone(),
            after_seq,
            limit: PAGE_LIMIT,
        };
        let reply = match call(limit, client.read_transcript(request)).await {
            Ok(reply) => reply,
            Err(err) => return err.into_response(),
        };
        pages += 1;
        let last = reply.chunks.last().map(|c| c.seq);
        if last.is_some_and(|seq| seq <= after_seq) {
            break;
        }
        for chunk in reply.chunks {
            after_seq = chunk.seq;
            bounded.push(chunk.text);
        }
        done = reply.done || last.is_none();
    }
    let (job, summary) = job_view(job);
    let empty = bounded.lines.is_empty().then(|| empty_text(job.status));
    let body = JobBody {
        job,
        summary,
        now_ms: now_ms(),
        raw: query.raw,
        transcript: bounded.finish(!done),
        empty,
    };
    no_store(Json(body).into_response())
}

#[cfg(test)]
mod tests {
    use super::{parse_id, parse_raw};

    #[test]
    fn id_rule_matches_the_pattern_and_i64() {
        assert_eq!(parse_id("7").as_deref(), Some("7"));
        assert_eq!(parse_id(&i64::MAX.to_string()), Some(i64::MAX.to_string()));
        assert_eq!(parse_id("9223372036854775808"), None);
        assert_eq!(parse_id("0"), None);
    }

    #[test]
    fn raw_defaults_off() {
        assert_eq!(parse_raw(None), Some(false));
        assert_eq!(parse_raw(Some("raw=1")), Some(true));
        assert_eq!(parse_raw(Some("raw=1&raw=0")), None);
    }
}
