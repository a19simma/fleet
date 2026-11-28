//! `fleet box logs [<name>] [--job ID] [--since DUR] [--unit U]` (ADR-0128): the guest journal
//! tail a box shipped to the server, one line per row of time, unit, level and text.
//!
//! Every server-supplied field prints through [`Scrub`]. A refusal prints fixed text and never a
//! server message or an input.

use std::io::Write;

use crate::trace::TracedChannel;
use clap::ValueEnum;
use fleet_core::stamp::utc_stamp;
use fleet_proto::v1::fleet_box_logs_client::FleetBoxLogsClient;
use fleet_proto::v1::{BoxLogLevel, BoxLogUnit, GetBoxLogsRequest};
use tonic::service::interceptor::InterceptedService;
use tonic::{Code, Status};

use crate::{Bearer, CliError, Scrub};

/// A `FleetBoxLogs` client carrying the bearer token.
pub(crate) type LogsClient = FleetBoxLogsClient<InterceptedService<TracedChannel, Bearer>>;

const SINCE_USAGE: &str = "invalid --since: use a duration such as 45s, 90m, 24h or 7d";

/// A guest unit `--unit` filters on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LogUnit {
    /// The fleet daemon.
    Fleetd,
    /// A job account unit.
    Job,
    /// The enrolment unit.
    Enrol,
    /// The Docker daemon.
    Dockerd,
    /// The boot dump.
    Boot,
}

impl LogUnit {
    const fn wire(self) -> BoxLogUnit {
        match self {
            Self::Fleetd => BoxLogUnit::Fleetd,
            Self::Job => BoxLogUnit::Job,
            Self::Enrol => BoxLogUnit::Enrol,
            Self::Dockerd => BoxLogUnit::Dockerd,
            Self::Boot => BoxLogUnit::Boot,
        }
    }
}

/// Parses `<n>s`, `<n>m`, `<n>h` or `<n>d` into seconds.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for any other text, zero and a span past `u32::MAX` seconds.
pub(crate) fn parse_span(text: &str) -> Result<u32, CliError> {
    let usage = || CliError::Usage(SINCE_USAGE.into());
    let (digits, per_unit) = match text.char_indices().last() {
        Some((at, 's')) => (&text[..at], 1_u64),
        Some((at, 'm')) => (&text[..at], 60),
        Some((at, 'h')) => (&text[..at], 3_600),
        Some((at, 'd')) => (&text[..at], 86_400),
        _ => return Err(usage()),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(usage());
    }
    let span = digits
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(per_unit))
        .and_then(|seconds| u32::try_from(seconds).ok())
        .filter(|seconds| *seconds > 0)
        .ok_or_else(usage)?;
    Ok(span)
}

fn refuse(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::PermissionDenied => "a per-user API token is required to read box logs",
        Code::NotFound => "no logs for that box yet, or it is not yours",
        Code::InvalidArgument => "name the box, or the server refused the request",
        Code::Unauthenticated => "the server refused the token",
        Code::Unavailable => "the server is unavailable",
        _ => "the request failed",
    })
}

fn unit_name(value: i32) -> &'static str {
    match BoxLogUnit::try_from(value) {
        Ok(BoxLogUnit::Fleetd) => "fleetd",
        Ok(BoxLogUnit::Job) => "job",
        Ok(BoxLogUnit::Enrol) => "enrol",
        Ok(BoxLogUnit::Dockerd) => "dockerd",
        Ok(BoxLogUnit::Boot) => "boot",
        _ => "unknown",
    }
}

fn level_name(value: i32) -> &'static str {
    match BoxLogLevel::try_from(value) {
        Ok(BoxLogLevel::Error) => "error",
        Ok(BoxLogLevel::Warn) => "warn",
        Ok(BoxLogLevel::Info) => "info",
        Ok(BoxLogLevel::Debug) => "debug",
        _ => "unknown",
    }
}

/// What `fleet box logs` asks for.
#[derive(Debug, Clone, Default)]
pub(crate) struct LogQuery {
    /// Box name, or `None` for the caller's only box.
    pub name: Option<String>,
    /// Job id of the attached failure tail.
    pub job: Option<String>,
    /// Seconds back from now, 0 for no filter.
    pub since_seconds: u32,
    /// Unit filter.
    pub unit: Option<LogUnit>,
}

/// Prints the logs of the box `query` names.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal, including a box the caller
/// does not own, and [`CliError::Io`] when writing fails.
pub(crate) async fn logs(
    client: &mut LogsClient,
    scrub: &Scrub,
    query: LogQuery,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .get_box_logs(GetBoxLogsRequest {
            box_name: query.name.unwrap_or_default(),
            job_id: query.job.unwrap_or_default(),
            unit: query.unit.map_or(0, |unit| unit.wire() as i32),
            since_seconds: query.since_seconds,
            limit: 0,
        })
        .await
        .map_err(|status| refuse(&status))?
        .into_inner();
    for entry in &reply.entries {
        writeln!(
            out,
            "{}\t{}\t{}\t{}",
            utc_stamp(entry.at_ms),
            unit_name(entry.unit),
            level_name(entry.level),
            scrub.ident(&entry.text)
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_parse_to_seconds() {
        assert_eq!(parse_span("45s").ok(), Some(45));
        assert_eq!(parse_span("90m").ok(), Some(5_400));
        assert_eq!(parse_span("2h").ok(), Some(7_200));
        assert_eq!(parse_span("7d").ok(), Some(604_800));
        for bad in ["", "d", "0s", "10", "-5m", "1.5h", "99999999999d"] {
            assert!(parse_span(bad).is_err(), "{bad}");
        }
    }
}
