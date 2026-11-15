//! F12 `GET /api/boxes` and F13 `GET /api/jobs`: the Boxes and Jobs lists.
//!
//! Row mapping, sort order and the `needsMe` count copy the fleet-ui loads.
//! The Jobs filters are stricter than fleet-ui: a value outside its closed
//! list or plain-text rule is a 400 before any upstream call, where fleet-ui
//! falls back to the default.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    Extension, Json,
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use percent_encoding::percent_decode_str;
use serde::Serialize;

use crate::{
    Session, Upstream,
    fleet::v1::{
        BoxPageState, JobState, ListBoxesPageRequest, ListJobsPageRequest,
        fleet_boxes_client::FleetBoxesClient, fleet_jobs_client::FleetJobsClient,
    },
    page_error::call,
    session::no_store,
};

/// fleet-server returns at most this many jobs; `/api/jobs` keeps at most this many rows.
pub const JOBS_CAP: usize = 100;
/// Longest `box` or `repo` filter value, in bytes of printable ASCII.
pub const MAX_FILTER_TEXT: usize = 200;
/// Longest `/api/jobs` query string, in bytes.
pub const MAX_JOBS_QUERY: usize = 2048;

const DAY_MS: i64 = 86_400_000;

const STATUS_FILTERS: [(&str, Option<JobState>); 7] = [
    ("all", None),
    ("running", Some(JobState::Running)),
    ("queued", Some(JobState::Queued)),
    ("failed", Some(JobState::Failed)),
    ("lost", Some(JobState::Lost)),
    ("done", Some(JobState::Succeeded)),
    ("inactive", Some(JobState::Cancelled)),
];

const SINCE_FILTERS: [(&str, Option<i64>); 4] = [
    ("any", None),
    ("24h", Some(DAY_MS)),
    ("7d", Some(7 * DAY_MS)),
    ("30d", Some(30 * DAY_MS)),
];

const ARCHIVED_FILTERS: [(&str, bool); 2] = [("0", false), ("1", true)];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Status {
    NeedsMe,
    Failed,
    Lost,
    Running,
    Queued,
    Done,
    Inactive,
}

impl Status {
    const fn rank(self) -> u8 {
        match self {
            Self::NeedsMe => 0,
            Self::Failed => 1,
            Self::Lost => 2,
            Self::Running => 3,
            Self::Queued => 4,
            Self::Done => 5,
            Self::Inactive => 6,
        }
    }

    pub(crate) const fn ended(self) -> bool {
        matches!(
            self,
            Self::Failed | Self::Lost | Self::Done | Self::Inactive
        )
    }

    fn from_box(state: i32, busy: bool) -> Self {
        match BoxPageState::try_from(state) {
            Ok(BoxPageState::Live) if busy => Self::Running,
            Ok(BoxPageState::Live) => Self::Done,
            Ok(BoxPageState::Lost) => Self::Lost,
            Ok(BoxPageState::Stale) => Self::Inactive,
            _ => Self::NeedsMe,
        }
    }

    pub(crate) fn from_job(state: i32) -> Self {
        match JobState::try_from(state) {
            Ok(JobState::Running) => Self::Running,
            Ok(JobState::Queued) => Self::Queued,
            Ok(JobState::Failed) => Self::Failed,
            Ok(JobState::Lost) => Self::Lost,
            Ok(JobState::Succeeded) => Self::Done,
            _ => Self::Inactive,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxRow {
    name: String,
    status: Status,
    never: bool,
    version: String,
    heartbeat_age_s: Option<u64>,
    busy: bool,
    job_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxesBody {
    as_of_ms: u64,
    needs_me: usize,
    rows: Vec<BoxRow>,
}

pub(crate) async fn boxes(session: Session, State(upstream): State<Upstream>) -> Response {
    let mut client = FleetBoxesClient::with_interceptor(upstream.channel(), session.read());
    let reply = match call(
        upstream.call_timeout(),
        client.list_boxes_page(ListBoxesPageRequest {}),
    )
    .await
    {
        Ok(reply) => reply,
        Err(err) => return err.into_response(),
    };
    let mut rows: Vec<BoxRow> = reply
        .rows
        .into_iter()
        .map(|r| BoxRow {
            status: Status::from_box(r.state, r.busy),
            never: r.state == i32::from(BoxPageState::Never),
            name: r.name,
            version: r.fleetd_version,
            heartbeat_age_s: r.heartbeat_age_s,
            busy: r.busy,
            job_id: r.running_job_id,
        })
        .collect();
    rows.sort_by(|a, b| {
        a.status
            .rank()
            .cmp(&b.status.rank())
            .then_with(|| a.name.cmp(&b.name))
    });
    let body = BoxesBody {
        as_of_ms: reply.as_of_ms,
        needs_me: rows.iter().filter(|r| r.status == Status::NeedsMe).count(),
        rows,
    };
    no_store(Json(body).into_response())
}

/// Validated `/api/jobs` filters.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct JobFilters {
    status: &'static str,
    #[serde(skip)]
    state: Option<JobState>,
    #[serde(rename = "box")]
    box_name: String,
    repo: String,
    since: &'static str,
    #[serde(skip)]
    window_ms: Option<i64>,
    archived: bool,
}

impl JobFilters {
    fn filtered(&self) -> bool {
        self.state.is_some()
            || !self.box_name.is_empty()
            || !self.repo.is_empty()
            || self.window_ms.is_some()
    }

    fn request(&self, now_ms: i64) -> ListJobsPageRequest {
        let text = |v: &str| (!v.is_empty()).then(|| v.to_owned());
        ListJobsPageRequest {
            state: self.state.map(i32::from),
            r#box: text(&self.box_name),
            repo: text(&self.repo),
            since_ms: self.window_ms.map(|w| now_ms.saturating_sub(w)),
            archived: self.archived,
        }
    }
}

#[derive(Debug)]
struct BadFilter;

fn decode(raw: &str) -> Result<String, BadFilter> {
    percent_decode_str(&raw.replace('+', " "))
        .decode_utf8()
        .map(std::borrow::Cow::into_owned)
        .map_err(|_| BadFilter)
}

fn closed<T: Copy>(
    list: &[(&'static str, T)],
    raw: Option<&str>,
) -> Result<(&'static str, T), BadFilter> {
    match raw {
        None => list.first().copied().ok_or(BadFilter),
        Some(v) => list
            .iter()
            .find(|(name, _)| *name == v)
            .copied()
            .ok_or(BadFilter),
    }
}

fn plain_text(raw: Option<String>) -> Result<String, BadFilter> {
    let v = raw.unwrap_or_default();
    let printable = v.bytes().all(|b| (0x20..=0x7e).contains(&b));
    let padded = v.starts_with(' ') || v.ends_with(' ');
    if v.len() > MAX_FILTER_TEXT || !printable || padded {
        return Err(BadFilter);
    }
    Ok(v)
}

#[derive(Default)]
struct RawFilters {
    status: Option<String>,
    box_name: Option<String>,
    repo: Option<String>,
    since: Option<String>,
    archived: Option<String>,
}

fn parse_filters(query: Option<&str>) -> Result<JobFilters, BadFilter> {
    let query = query.unwrap_or_default();
    if query.len() > MAX_JOBS_QUERY {
        return Err(BadFilter);
    }
    let mut raw = RawFilters::default();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let slot = match key {
            "status" => &mut raw.status,
            "box" => &mut raw.box_name,
            "repo" => &mut raw.repo,
            "since" => &mut raw.since,
            "archived" => &mut raw.archived,
            _ => return Err(BadFilter),
        };
        if slot.replace(decode(value)?).is_some() {
            return Err(BadFilter);
        }
    }
    let (status, state) = closed(&STATUS_FILTERS, raw.status.as_deref())?;
    let (since, window_ms) = closed(&SINCE_FILTERS, raw.since.as_deref())?;
    let (_, archived) = closed(&ARCHIVED_FILTERS, raw.archived.as_deref())?;
    Ok(JobFilters {
        status,
        state,
        box_name: plain_text(raw.box_name)?,
        repo: plain_text(raw.repo)?,
        since,
        window_ms,
        archived,
    })
}

#[derive(Serialize)]
struct BadRequest {
    error: &'static str,
}

/// 400 `{"error":"bad request"}` with `no-store`, for a refused page request.
pub(crate) fn bad_request() -> Response {
    no_store(
        (
            StatusCode::BAD_REQUEST,
            Json(BadRequest {
                error: "bad request",
            }),
        )
            .into_response(),
    )
}

/// Parse the `/api/jobs` filters ahead of the session middleware.
///
/// A hostile query is 400 `{"error":"bad request"}` with no upstream call.
pub(crate) async fn filter_gate(mut req: Request, next: Next) -> Response {
    match parse_filters(req.uri().query()) {
        Ok(filters) => {
            req.extensions_mut().insert(filters);
            next.run(req).await
        }
        Err(BadFilter) => bad_request(),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JobRow {
    id: String,
    status: Status,
    #[serde(rename = "box")]
    box_name: String,
    repo: String,
    created_ms: u64,
    duration_s: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JobsBody {
    filters: JobFilters,
    filtered: bool,
    capped: bool,
    now_ms: i64,
    rows: Vec<JobRow>,
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or_default()
}

pub(crate) async fn jobs(
    session: Session,
    State(upstream): State<Upstream>,
    Extension(filters): Extension<JobFilters>,
) -> Response {
    let now_ms = now_ms();
    let mut client = FleetJobsClient::with_interceptor(upstream.channel(), session.read());
    let reply = match call(
        upstream.call_timeout(),
        client.list_jobs_page(filters.request(now_ms)),
    )
    .await
    {
        Ok(reply) => reply,
        Err(err) => return err.into_response(),
    };
    let rows: Vec<JobRow> = reply
        .jobs
        .into_iter()
        .take(JOBS_CAP)
        .map(|j| JobRow {
            status: Status::from_job(j.state),
            id: j.job_id,
            box_name: j.r#box,
            repo: j.repo,
            created_ms: j.created_ms,
            duration_s: j.duration_s,
        })
        .collect();
    let body = JobsBody {
        filtered: filters.filtered(),
        capped: rows.len() >= JOBS_CAP,
        filters,
        now_ms,
        rows,
    };
    no_store(Json(body).into_response())
}

#[cfg(test)]
mod tests {
    use super::Status;

    #[test]
    fn ended_matches_the_fleet_ui_table() {
        let ended: Vec<bool> = [
            Status::NeedsMe,
            Status::Failed,
            Status::Lost,
            Status::Running,
            Status::Queued,
            Status::Done,
            Status::Inactive,
        ]
        .iter()
        .map(|s| s.ended())
        .collect();
        assert_eq!(ended, vec![false, true, true, false, false, true, true]);
    }

    #[test]
    fn ranks_follow_the_fleet_ui_order() {
        let order = [
            Status::NeedsMe,
            Status::Failed,
            Status::Lost,
            Status::Running,
            Status::Queued,
            Status::Done,
            Status::Inactive,
        ];
        let ranks: Vec<u8> = order.iter().map(|s| s.rank()).collect();
        assert_eq!(ranks, vec![0, 1, 2, 3, 4, 5, 6]);
    }
}
