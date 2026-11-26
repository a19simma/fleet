//! The `FleetBoxLogs` RPCs (ADR-0128): fleetd ships a bounded journal tail, a User reads the log
//! of a box they own and an admin reads any box.
//!
//! `ReportBoxLog` needs a per-Box token ([`BoxCaller`]) and names no box: the token names it. Each
//! report is validated once, here. Line text is stripped of control characters, then redacted,
//! then cut, so a secret that straddles the cut is masked first. Every refusal carries a fixed
//! message, so no log text reaches a status.

use fleet_core::box_log::{
    DEFAULT_BOX_LOG_READ_LINES, MAX_BOX_LOG_LINE_BYTES, MAX_BOX_LOG_LINES, MAX_BOX_LOG_READ_LINES,
    MAX_JOB_TAIL_LINES, clean_log_line,
};
use fleet_proto::v1::fleet_box_logs_server::FleetBoxLogs;
use fleet_proto::v1::{
    BoxLogEntry, BoxLogLevel, BoxLogLine, BoxLogTail, BoxLogUnit, GetBoxLogsReply,
    GetBoxLogsRequest, ReportBoxLogReply, ReportBoxLogRequest,
};
use tonic::{Request, Response, Status};

use super::FleetService;
use crate::auth::{BoxCaller, Caller, Credential};
use crate::box_log::{BoxLogStore, LogError, Selector, StoredLine};

/// `PERMISSION_DENIED` text when `ReportBoxLog` has no per-Box token or the box is not the token
/// user's.
pub const LOG_BOX_NOT_OWNED: &str = "a box token of the box's owner is required";

/// `PERMISSION_DENIED` text when `GetBoxLogs` has no per-user token.
pub const LOG_NEED_USER_TOKEN: &str = crate::auth::BOX_LOG_NEED_USER_TOKEN;

/// `INVALID_ARGUMENT` text for a report over a cap or with an unknown unit or level.
pub const LOG_INVALID: &str = "box log report is not valid";

/// `INVALID_ARGUMENT` text for a box name or job id that is not valid.
pub const LOG_NAME_INVALID: &str = "box name or job id is not valid";

/// `INVALID_ARGUMENT` text when an empty box name matches several boxes.
pub const LOG_BOX_NAME_REQUIRED: &str = "name the box, you have more than one";

/// `NOT_FOUND` text for no lines, an unknown box and a box of another user.
pub const LOG_NOT_FOUND: &str = "no box log for that box";

/// `INTERNAL` text when the store fails.
pub const LOG_STORE_FAILED: &str = "box log store error";

const MAX_NAME_BYTES: usize = 256;

fn status_of(err: LogError) -> Status {
    match err {
        LogError::NotOwner => Status::permission_denied(LOG_BOX_NOT_OWNED),
        LogError::NotFound => Status::not_found(LOG_NOT_FOUND),
        LogError::Ambiguous => Status::invalid_argument(LOG_BOX_NAME_REQUIRED),
        _ => Status::internal(LOG_STORE_FAILED),
    }
}

fn name_ok(text: &str) -> bool {
    text.len() <= MAX_NAME_BYTES && !text.chars().any(char::is_control)
}

fn user_of<T>(request: &Request<T>) -> Result<Caller, Status> {
    request
        .extensions()
        .get::<Caller>()
        .copied()
        .filter(|_| {
            request.extensions().get::<Credential>() != Some(&Credential::SharedClientToken)
        })
        .ok_or_else(|| Status::permission_denied(LOG_NEED_USER_TOKEN))
}

fn cut(text: &mut String, max: usize) {
    if text.len() <= max {
        return;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
}

fn known_unit(value: i32) -> Option<BoxLogUnit> {
    BoxLogUnit::try_from(value)
        .ok()
        .filter(|unit| *unit != BoxLogUnit::Unspecified)
}

fn known_level(value: i32) -> Option<BoxLogLevel> {
    BoxLogLevel::try_from(value)
        .ok()
        .filter(|level| *level != BoxLogLevel::Unspecified)
}

impl FleetService {
    /// Sets the most bytes of line text one `ReportBoxLog` may hold, for tests that shrink it.
    #[must_use]
    pub fn with_box_log_report_cap(mut self, cap: usize) -> Self {
        self.box_log_report_cap = cap;
        self
    }

    /// Sets the retention policy of the box log, for tests that shrink it.
    #[must_use]
    pub fn with_box_log_policy(mut self, policy: crate::box_log::LogPolicy) -> Self {
        self.box_log_policy = policy;
        self
    }

    pub(super) fn box_log_store(&self) -> BoxLogStore {
        BoxLogStore::new(self.store.pool().clone()).with_policy(self.box_log_policy)
    }

    fn prepare(
        &self,
        unit: i32,
        lines: &[BoxLogLine],
        max_lines: usize,
        max_bytes: usize,
    ) -> Option<Vec<StoredLine>> {
        known_unit(unit)?;
        let total: usize = lines.iter().map(|line| line.text.len()).sum();
        if lines.len() > max_lines || total > max_bytes {
            return None;
        }
        lines
            .iter()
            .map(|line| {
                known_level(line.level)?;
                if line.text.is_empty() || line.text.len() > MAX_BOX_LOG_LINE_BYTES {
                    return None;
                }
                let cleaned = clean_log_line(&line.text);
                let mut text = self.box_log_redactor.redact_str(&cleaned).into_owned();
                cut(&mut text, MAX_BOX_LOG_LINE_BYTES);
                Some(StoredLine {
                    level: line.level,
                    text,
                })
            })
            .collect()
    }

    /// Stores the tail a failed job report carries, for a per-Box token. A tail on any other report is dropped. An invalid tail is
    /// dropped with a fixed log line: the job report is not refused over display data.
    pub(super) async fn attach_failure_log(
        &self,
        bound: Option<&BoxCaller>,
        job_id: &str,
        tail: Option<&BoxLogTail>,
        failed: bool,
    ) {
        let (Some(bound), Some(tail)) = (bound, tail) else {
            return;
        };
        if !failed {
            tracing::warn!("failure log tail dropped, the report is not a failure");
            return;
        }
        let Some(lines) = self.prepare(
            tail.unit,
            &tail.lines,
            MAX_JOB_TAIL_LINES,
            self.box_log_report_cap,
        ) else {
            tracing::warn!("failure log tail dropped, outside the limits");
            return;
        };
        if let Err(err) = self
            .box_log_store()
            .attach_tail(bound.user_id, &bound.box_name, job_id, tail.unit, &lines)
            .await
        {
            tracing::warn!(kind = ?err, "failure log tail not stored");
        }
    }
}

#[tonic::async_trait]
impl FleetBoxLogs for FleetService {
    async fn report_box_log(
        &self,
        request: Request<ReportBoxLogRequest>,
    ) -> Result<Response<ReportBoxLogReply>, Status> {
        let bound = request
            .extensions()
            .get::<BoxCaller>()
            .cloned()
            .ok_or_else(|| Status::permission_denied(LOG_BOX_NOT_OWNED))?;
        let report = request.get_ref();
        let lines = self
            .prepare(
                report.unit,
                &report.lines,
                MAX_BOX_LOG_LINES,
                self.box_log_report_cap,
            )
            .ok_or_else(|| Status::invalid_argument(LOG_INVALID))?;
        self.box_log_store()
            .append(bound.user_id, &bound.box_name, report.unit, &lines)
            .await
            .map_err(status_of)?;
        Ok(Response::new(ReportBoxLogReply {}))
    }

    async fn get_box_logs(
        &self,
        request: Request<GetBoxLogsRequest>,
    ) -> Result<Response<GetBoxLogsReply>, Status> {
        let caller = user_of(&request)?;
        let get = request.get_ref();
        if !name_ok(&get.box_name) || !name_ok(&get.job_id) {
            return Err(Status::invalid_argument(LOG_NAME_INVALID));
        }
        let unit = match get.unit {
            0 => 0,
            value => known_unit(value)
                .map(|unit| unit as i32)
                .ok_or_else(|| Status::invalid_argument(LOG_INVALID))?,
        };
        let limit = match get.limit {
            0 => DEFAULT_BOX_LOG_READ_LINES,
            value => value.min(MAX_BOX_LOG_READ_LINES),
        };
        let (box_name, entries) = self
            .box_log_store()
            .read(&Selector {
                any_owner: caller.is_admin && !get.box_name.is_empty(),
                user_id: caller.user_id,
                box_name: &get.box_name,
                job_id: &get.job_id,
                unit,
                since_seconds: get.since_seconds,
                limit,
            })
            .await
            .map_err(status_of)?;
        Ok(Response::new(GetBoxLogsReply {
            box_name,
            entries: entries
                .into_iter()
                .map(|entry| BoxLogEntry {
                    at_ms: entry.at_ms,
                    unit: entry.unit,
                    level: entry.level,
                    text: entry.text,
                    job_id: entry.job_id,
                })
                .collect(),
        }))
    }
}
