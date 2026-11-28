//! `fleet box facts [<name>]` (ADR-0110): the latest facts snapshot of a box, as a table of fact,
//! value and taken time, or as JSON with `--json`.
//!
//! Every server-supplied field prints through [`Scrub`]. A refusal prints fixed text and never a
//! server message or an input.

use std::io::Write;

use crate::trace::TracedChannel;
use fleet_core::stamp::utc_stamp;
use fleet_proto::v1::fleet_box_facts_client::FleetBoxFactsClient;
use fleet_proto::v1::{BoxFacts, GetBoxFactsReply, GetBoxFactsRequest, ToolFact, ToolState};
use serde_json::json;
use tonic::service::interceptor::InterceptedService;
use tonic::{Code, Status};

use crate::{Bearer, CliError, Scrub};

/// A `FleetBoxFacts` client carrying the bearer token.
pub(crate) type FactsClient = FleetBoxFactsClient<InterceptedService<TracedChannel, Bearer>>;

const HEADER: &str = "fact\tvalue\ttaken";

fn refuse(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::PermissionDenied => "a per-user API token is required to read box facts",
        Code::NotFound => "no facts for that box yet, or it is not yours",
        Code::InvalidArgument => "name the box, or the server refused the box name",
        Code::Unauthenticated => "the server refused the token",
        Code::Unavailable => "the server is unavailable",
        _ => "the request failed",
    })
}

fn tool_state(tool: &ToolFact) -> &'static str {
    match ToolState::try_from(tool.state) {
        Ok(ToolState::Present) => "present",
        Ok(ToolState::Missing) => "missing",
        Ok(ToolState::TimedOut) => "timed_out",
        Ok(ToolState::Failed) => "failed",
        _ => "unknown",
    }
}

fn tool_value(scrub: &Scrub, tool: &ToolFact) -> String {
    match ToolState::try_from(tool.state) {
        Ok(ToolState::Present) => {
            format!(
                "{} ({})",
                scrub.ident(&tool.version),
                scrub.ident(&tool.path)
            )
        }
        _ => tool_state(tool).to_owned(),
    }
}

fn bytes(value: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    if value >= GIB {
        format!("{}.{} GiB", value / GIB, (value % GIB) * 10 / GIB)
    } else {
        format!("{} MiB", value / MIB)
    }
}

fn free(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".to_owned(), bytes)
}

fn or_unknown(scrub: &Scrub, text: &str) -> String {
    if text.is_empty() {
        "unknown".to_owned()
    } else {
        scrub.ident(text)
    }
}

fn rows(scrub: &Scrub, name: &str, facts: &BoxFacts) -> Vec<(String, String)> {
    let build = if facts.fleetd_build.is_empty() {
        scrub.ident(&facts.fleetd_version)
    } else {
        format!(
            "{} ({})",
            scrub.ident(&facts.fleetd_version),
            scrub.ident(&facts.fleetd_build)
        )
    };
    let logins = if facts.login_names.is_empty() {
        "0".to_owned()
    } else {
        format!(
            "{}: {}",
            facts.login_names.len(),
            facts
                .login_names
                .iter()
                .map(|login| scrub.ident(login))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let mut out = vec![
        ("box".to_owned(), scrub.ident(name)),
        ("fleetd".to_owned(), build),
        ("image".to_owned(), or_unknown(scrub, &facts.image_digest)),
        ("os".to_owned(), or_unknown(scrub, &facts.os)),
        ("kernel".to_owned(), or_unknown(scrub, &facts.kernel)),
        ("cpus".to_owned(), facts.cpu_count.to_string()),
        ("memory".to_owned(), bytes(facts.memory_total_bytes)),
        (
            "jobs_disk_free".to_owned(),
            free(facts.jobs_disk_free_bytes),
        ),
        (
            "home_disk_free".to_owned(),
            free(facts.home_disk_free_bytes),
        ),
        ("job_slots".to_owned(), facts.job_slots.to_string()),
        ("logins".to_owned(), logins),
    ];
    out.extend(facts.tools.iter().map(|tool| {
        (
            format!("tool.{}", scrub.ident(&tool.name)),
            tool_value(scrub, tool),
        )
    }));
    out
}

fn json_of(scrub: &Scrub, reply: &GetBoxFactsReply, facts: &BoxFacts) -> serde_json::Value {
    let opt = |value: Option<u64>| value.map_or(serde_json::Value::Null, |v| json!(v));
    json!({
        "box": scrub.ident(&reply.box_name),
        "taken_at": utc_stamp(reply.taken_at_ms),
        "taken_at_ms": reply.taken_at_ms,
        "fleetd_version": scrub.ident(&facts.fleetd_version),
        "fleetd_build": scrub.ident(&facts.fleetd_build),
        "image": scrub.ident(&facts.image_digest),
        "os": scrub.ident(&facts.os),
        "kernel": scrub.ident(&facts.kernel),
        "cpus": facts.cpu_count,
        "memory_total_bytes": facts.memory_total_bytes,
        "jobs_disk_free_bytes": opt(facts.jobs_disk_free_bytes),
        "home_disk_free_bytes": opt(facts.home_disk_free_bytes),
        "job_slots": facts.job_slots,
        "logins": facts.login_names.iter().map(|login| scrub.ident(login)).collect::<Vec<_>>(),
        "tools": facts.tools.iter().map(|tool| json!({
            "name": scrub.ident(&tool.name),
            "state": tool_state(tool),
            "path": scrub.ident(&tool.path),
            "version": scrub.ident(&tool.version),
        })).collect::<Vec<_>>(),
    })
}

/// Prints the facts of `name`, or of the caller's only box without a name.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal, including a box the caller
/// does not own, and [`CliError::Io`] when writing fails.
pub(crate) async fn facts(
    client: &mut FactsClient,
    scrub: &Scrub,
    name: Option<&str>,
    as_json: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .get_box_facts(GetBoxFactsRequest {
            box_name: name.unwrap_or_default().to_owned(),
        })
        .await
        .map_err(|status| refuse(&status))?
        .into_inner();
    let facts = reply.facts.clone().unwrap_or_default();
    if as_json {
        writeln!(out, "{}", json_of(scrub, &reply, &facts))?;
        return Ok(());
    }
    let taken = utc_stamp(reply.taken_at_ms);
    writeln!(out, "{HEADER}")?;
    for (fact, value) in rows(scrub, &reply.box_name, &facts) {
        writeln!(out, "{fact}\t{value}\t{taken}")?;
    }
    Ok(())
}
