//! F15 `GET /api/jobs/{id}/timing`: the shell timing breakdown of one job.
//!
//! Copies the fleet-ui timing page load: one `GetJobTiming` call, the six
//! summary figures, one row per shell command, and the log of the command
//! named by `?task=`. The id and the query are checked by the [`TimingQuery`]
//! extractor before the session lookup, so a hostile request is 400 with no
//! upstream call. fleet-ui drops an invalid task id to no selection instead.

use axum::{
    Json,
    extract::{FromRequestParts, State},
    http::request::Parts,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use crate::{
    Session, Upstream,
    fleet::v1::{
        GetJobTimingRequest, ShellCommand, TimingSummary, fleet_jobs_client::FleetJobsClient,
    },
    page_error::call,
    pages::Status,
    record_id::RecordId,
    session::{bad_request, no_store},
};

/// Longest shell command id, copied from fleet-ui `MAX_TASK_ID`.
pub const MAX_TASK_ID: usize = 64;
/// Longest `/api/jobs/{id}/timing` query string, in bytes.
pub const MAX_TIMING_QUERY: usize = TASK_PREFIX.len() + MAX_TASK_ID;

const TASK_PREFIX: &str = "task=";
const TIMING_SUFFIX: &str = "/timing";

/// A validated `/api/jobs/{id}/timing` request.
#[derive(Clone, Debug)]
pub(crate) struct TimingQuery {
    id: RecordId,
    task: Option<String>,
}

const fn is_task_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-')
}

pub(crate) fn parse_task_id(raw: &str) -> Option<String> {
    let shaped = (1..=MAX_TASK_ID).contains(&raw.len()) && raw.bytes().all(is_task_byte);
    shaped.then(|| raw.to_owned())
}

#[derive(Debug, PartialEq, Eq)]
struct BadTask;

fn parse_task(query: Option<&str>) -> Result<Option<String>, BadTask> {
    let query = query.unwrap_or_default();
    if query.len() > MAX_TIMING_QUERY {
        return Err(BadTask);
    }
    let mut task = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let id = pair
            .strip_prefix(TASK_PREFIX)
            .and_then(parse_task_id)
            .ok_or(BadTask)?;
        if task.replace(id).is_some() {
            return Err(BadTask);
        }
    }
    Ok(task)
}

fn parse_request(path: &str, query: Option<&str>) -> Option<TimingQuery> {
    let id = path
        .strip_prefix("/api/jobs/")?
        .strip_suffix(TIMING_SUFFIX)?;
    Some(TimingQuery {
        id: RecordId::parse(id)?,
        task: parse_task(query).ok()?,
    })
}

/// Checks the id and `?task`; declare it before [`Session`] in a handler.
///
/// A hostile request is 400 `{"error":"bad request"}` with no upstream call.
impl<S: Send + Sync> FromRequestParts<S> for TimingQuery {
    type Rejection = Response;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Response>> + Send {
        std::future::ready(
            parse_request(parts.uri.path(), parts.uri.query()).ok_or_else(bad_request),
        )
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_field_names,
    reason = "field names are the fleet-ui JSON keys"
)]
struct SummaryView {
    wall_ms: u64,
    api_wait_ms: u64,
    tool_ms: u64,
    shell_ms: u64,
    idle_ms: u64,
    overhead_ms: u64,
}

impl From<TimingSummary> for SummaryView {
    fn from(s: TimingSummary) -> Self {
        Self {
            wall_ms: s.wall_ms,
            api_wait_ms: s.api_wait_ms,
            tool_ms: s.tool_ms,
            shell_ms: s.shell_ms,
            idle_ms: s.idle_ms,
            overhead_ms: s.overhead_ms,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RowView {
    id: String,
    command: String,
    background: bool,
    start_ms: u64,
    end_ms: Option<u64>,
    duration_ms: u64,
    exit: Option<i32>,
    ended_by: Option<String>,
    status: Status,
}

impl From<&ShellCommand> for RowView {
    fn from(c: &ShellCommand) -> Self {
        let status = match (c.ended_ms, c.exit_code) {
            (None, _) => Status::Running,
            (Some(_), Some(0)) => Status::Done,
            (Some(_), _) => Status::Failed,
        };
        Self {
            id: c.id.clone(),
            command: c.command.clone(),
            background: c.background,
            start_ms: c.started_ms,
            end_ms: c.ended_ms,
            duration_ms: c.duration_ms,
            exit: c.exit_code,
            ended_by: c.ended_by.clone(),
            status,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SelectedView {
    id: String,
    log: String,
    cut: bool,
    live: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TimingBody {
    job_id: String,
    summary: Option<SummaryView>,
    rows: Vec<RowView>,
    selected: Option<SelectedView>,
}

pub(crate) async fn timing(
    query: TimingQuery,
    session: Session,
    State(upstream): State<Upstream>,
) -> Response {
    let mut client = FleetJobsClient::with_interceptor(upstream.channel(), session.read());
    let request = GetJobTimingRequest {
        job_id: query.id.to_string(),
    };
    let reply = match call(upstream.call_timeout(), client.get_job_timing(request)).await {
        Ok(reply) => reply,
        Err(err) => return err.into_response(),
    };
    let rows = reply.shell_commands.iter().map(RowView::from).collect();
    let selected = query.task.as_deref().and_then(|task| {
        reply
            .shell_commands
            .into_iter()
            .find(|c| c.id == task)
            .map(|c| SelectedView {
                live: c.ended_ms.is_none(),
                id: c.id,
                log: c.log,
                cut: c.log_truncated,
            })
    });
    let body = TimingBody {
        job_id: query.id.to_string(),
        summary: reply.summary.map(SummaryView::from),
        rows,
        selected,
    };
    no_store(Json(body).into_response())
}

#[cfg(test)]
mod tests {
    use super::{BadTask, MAX_TASK_ID, parse_task, parse_task_id};

    #[test]
    fn task_id_rule_matches_fleet_ui() {
        assert!(parse_task_id("Az09_.:-").is_some());
        assert!(parse_task_id(&"a".repeat(MAX_TASK_ID)).is_some());
        assert!(parse_task_id(&"a".repeat(MAX_TASK_ID + 1)).is_none());
        assert!(parse_task_id("").is_none());
        assert!(parse_task_id("a b").is_none());
    }

    #[test]
    fn task_is_optional_and_single() {
        assert_eq!(parse_task(None), Ok(None));
        assert_eq!(parse_task(Some("task=a")), Ok(Some("a".to_owned())));
        assert_eq!(parse_task(Some("task=a&task=a")), Err(BadTask));
    }
}
