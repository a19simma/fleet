//! `fleet ask list|show|answer`: read and answer the Asks your Jobs wait on (ADR-0101, ADR-0104).
//!
//! Every Ask RPC needs a per-user API token; the server refuses the shared client token. An
//! answer is built locally, validated with [`fleet_core::ask`] against the spec of the version it
//! answers, and only then sent. `expired` is never built: the server alone records it. Every
//! server-supplied field prints through [`Scrub`]. A refusal prints fixed text and never a server
//! message or an input.

use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::trace::TracedChannel;
use clap::{Args, Subcommand};
use fleet_core::ask::{AskError, AskKind, AskSpec, AskState, Outcome};
use fleet_proto::v1::fleet_asks_client::FleetAsksClient;
use fleet_proto::v1::{
    AnswerAskRequest, AskKind as WireKind, AskState as WireState, AskSummary, GetAskReply,
    GetAskRequest, ListAsksRequest,
};
use serde_json::json;
use tonic::service::interceptor::InterceptedService;
use tonic::{Code, Status};

use super::{Bearer, CliError, Scrub};

/// A `FleetAsks` client carrying the bearer token.
pub(crate) type AsksClient = FleetAsksClient<InterceptedService<TracedChannel, Bearer>>;

/// Printed when an answer names a version that is no longer the open one.
pub const STALE: &str = "answer is stale, reload";

const HEADER: &str = "id\tkind\tstate\tversion\ttitle\tleft";
const PAGE_SIZE: u32 = 100;
const MAX_PAGES: usize = 50;

/// A `fleet ask` action.
#[derive(Debug, Subcommand)]
pub enum AskAction {
    /// List the Asks your Jobs wait on: id, kind, state, version, title and time left.
    List {
        /// Show only Asks in this state (open, rerolling, answered, dismissed, expired or
        /// cancelled). Repeat for several. Without it, only open Asks.
        #[arg(long, value_name = "STATE", value_parser = parse_state)]
        state: Vec<AskState>,
        /// Print one JSON array instead of the table.
        #[arg(long)]
        json: bool,
    },
    /// Show the newest version of an Ask as plain text.
    Show {
        /// Ask id.
        #[arg(allow_hyphen_values = true)]
        id: String,
    },
    /// Answer an Ask. Give exactly one of the answer flags.
    Answer(AnswerArgs),
}

/// The arguments of `fleet ask answer`.
#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("answer").required(true).multiple(false)))]
pub struct AnswerArgs {
    /// Ask id.
    #[arg(allow_hyphen_values = true)]
    id: String,
    /// Decision: choose the option with this key.
    #[arg(long, value_name = "KEY", group = "answer", allow_hyphen_values = true)]
    pick: Option<String>,
    /// Plan: proceed.
    #[arg(long, group = "answer")]
    approve: bool,
    /// Plan: do not implement.
    #[arg(long, group = "answer")]
    reject: bool,
    /// Plan: proceed with this instruction.
    #[arg(
        long,
        value_name = "TEXT",
        group = "answer",
        allow_hyphen_values = true
    )]
    steer: Option<String>,
    /// Decision: let the job decide and record its assumption.
    #[arg(long, group = "answer")]
    dismiss: bool,
    /// The version you answer. Defaults to the newest one.
    #[arg(long, value_name = "N")]
    version: Option<u32>,
}

fn parse_state(raw: &str) -> Result<AskState, String> {
    AskState::parse(raw).ok_or_else(|| "not an ask state".to_owned())
}

fn wire_state(state: AskState) -> WireState {
    match state {
        AskState::Open => WireState::Open,
        AskState::Rerolling => WireState::Rerolling,
        AskState::Answered => WireState::Answered,
        AskState::Dismissed => WireState::Dismissed,
        AskState::Expired => WireState::Expired,
        AskState::Cancelled => WireState::Cancelled,
    }
}

fn state_name(state: i32) -> &'static str {
    match WireState::try_from(state) {
        Ok(WireState::Open) => "open",
        Ok(WireState::Rerolling) => "rerolling",
        Ok(WireState::Answered) => "answered",
        Ok(WireState::Dismissed) => "dismissed",
        Ok(WireState::Expired) => "expired",
        Ok(WireState::Cancelled) => "cancelled",
        _ => "unknown",
    }
}

fn kind_name(kind: i32) -> &'static str {
    match WireKind::try_from(kind) {
        Ok(WireKind::Decision) => AskKind::Decision.as_str(),
        Ok(WireKind::Plan) => AskKind::Plan.as_str(),
        _ => "unknown",
    }
}

pub(crate) fn refuse(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::PermissionDenied => "a per-user API token is required for asks",
        Code::NotFound => "you have no such ask",
        Code::InvalidArgument => "the ask request is not valid",
        Code::FailedPrecondition if status.message() == fleet_proto::ERR_ASK_STALE => STALE,
        Code::FailedPrecondition => "the ask cannot take that answer",
        Code::ResourceExhausted => "too many asks",
        Code::Unauthenticated => "the server refused the token",
        Code::Unavailable => "the server is unavailable",
        _ => "the request failed",
    })
}

fn invalid(err: &AskError) -> CliError {
    CliError::Refused(match err {
        AskError::UnknownKey(_) => "that answer names a key the ask does not have",
        AskError::WrongKind => "that answer does not fit this kind of ask",
        AskError::ServerOnly => "that answer is set by the server",
        AskError::TooLong(_) | AskError::TooLarge => "that answer is too long",
        _ => "that answer is not valid for this ask",
    })
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .unwrap_or(0)
}

fn left(summary: &AskSummary, now: i64) -> String {
    if WireState::try_from(summary.state) != Ok(WireState::Open) {
        return "-".to_owned();
    }
    let secs = summary.expires_at_unix.saturating_sub(now).max(0);
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        _ => format!("{}h{}m", secs / 3600, secs % 3600 / 60),
    }
}

/// Prints the caller's Asks, paging until the server has no more.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn list(
    client: &mut AsksClient,
    scrub: &Scrub,
    states: &[AskState],
    as_json: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let wanted: Vec<i32> = if states.is_empty() {
        vec![WireState::Open.into()]
    } else {
        states.iter().map(|s| wire_state(*s).into()).collect()
    };
    let mut asks = Vec::new();
    let mut page_token = String::new();
    for _ in 0..MAX_PAGES {
        let reply = client
            .list_asks(ListAsksRequest {
                states: wanted.clone(),
                job_id: None,
                page_size: PAGE_SIZE,
                page_token: std::mem::take(&mut page_token),
            })
            .await
            .map_err(|s| refuse(&s))?
            .into_inner();
        asks.extend(reply.asks);
        if reply.next_page_token.is_empty() {
            break;
        }
        page_token = reply.next_page_token;
    }
    let now = now_unix();
    if as_json {
        let rows: Vec<_> = asks
            .iter()
            .map(|a| {
                json!({
                    "id": scrub.ident(&a.ask_id),
                    "job_id": scrub.job_id(&a.job_id),
                    "kind": kind_name(a.kind),
                    "state": state_name(a.state),
                    "version": a.version,
                    "title": scrub.ident(&a.title),
                    "expires_at_unix": a.expires_at_unix,
                })
            })
            .collect();
        writeln!(out, "{}", serde_json::Value::Array(rows))?;
        return Ok(());
    }
    writeln!(out, "{HEADER}")?;
    for ask in &asks {
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}",
            scrub.ident(&ask.ask_id),
            kind_name(ask.kind),
            state_name(ask.state),
            ask.version,
            scrub.free(&ask.title),
            left(ask, now),
        )?;
    }
    Ok(())
}

async fn fetch(client: &mut AsksClient, id: &str) -> Result<GetAskReply, CliError> {
    client
        .get_ask(GetAskRequest {
            ask_id: id.to_owned(),
        })
        .await
        .map(tonic::Response::into_inner)
        .map_err(|s| refuse(&s))
}

fn newest(reply: &GetAskReply) -> Result<&fleet_proto::v1::AskVersion, CliError> {
    reply
        .versions
        .iter()
        .max_by_key(|v| v.version)
        .ok_or(CliError::Refused("the ask has no stored version"))
}

fn spec_of(scrub: &Scrub, json: &str) -> Result<AskSpec, CliError> {
    AskSpec::from_json(json.as_bytes(), scrub.redactor())
        .map_err(|_| CliError::Refused("the stored ask does not parse"))
}

fn line(out: &mut impl Write, scrub: &Scrub, label: &str, text: &str) -> Result<(), CliError> {
    writeln!(out, "{label}{}", scrub.text(text))?;
    Ok(())
}

fn render(spec: &AskSpec, scrub: &Scrub, out: &mut impl Write) -> Result<(), CliError> {
    match spec {
        AskSpec::Decision(decision) => {
            line(out, scrub, "question: ", &decision.question)?;
            if !decision.why.is_empty() {
                line(out, scrub, "why: ", &decision.why)?;
            }
            for option in &decision.options {
                line(
                    out,
                    scrub,
                    "",
                    &format!("option {}: {}", option.key.as_str(), option.label),
                )?;
                if !option.detail.is_empty() {
                    line(out, scrub, "  detail: ", &option.detail)?;
                }
                if !option.consequence.is_empty() {
                    line(out, scrub, "  consequence: ", &option.consequence)?;
                }
            }
            if let Some(key) = &decision.recommended_key {
                line(out, scrub, "recommended: ", key.as_str())?;
            }
            if let Some(key) = &decision.default_key {
                line(out, scrub, "default on expiry: ", key.as_str())?;
            }
        }
        AskSpec::Plan(plan) => {
            line(out, scrub, "summary: ", &plan.summary)?;
            for step in &plan.steps {
                line(
                    out,
                    scrub,
                    "",
                    &format!("step {}: {}", step.key.as_str(), step.title),
                )?;
                if !step.detail.is_empty() {
                    line(out, scrub, "  detail: ", &step.detail)?;
                }
            }
            for risk in &plan.risks {
                line(out, scrub, "risk: ", risk)?;
            }
            for open in &plan.open_decisions {
                line(
                    out,
                    scrub,
                    "",
                    &format!(
                        "open decision {}: {}",
                        open.decision.key.as_str(),
                        open.decision.question
                    ),
                )?;
            }
        }
        _ => return Err(CliError::Refused("the stored ask does not parse")),
    }
    Ok(())
}

/// Prints the newest version of one Ask under a "from job" header.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn show(
    client: &mut AsksClient,
    scrub: &Scrub,
    id: &str,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = fetch(client, id).await?;
    let version = newest(&reply)?;
    let spec = spec_of(scrub, &version.spec_json)?;
    let summary = reply
        .ask
        .as_ref()
        .ok_or(CliError::Refused("the request failed"))?;
    writeln!(
        out,
        "from job {}\n{} {} state {} version {}",
        scrub.job_id(&summary.job_id),
        kind_name(summary.kind),
        scrub.ident(&summary.ask_id),
        state_name(summary.state),
        version.version,
    )?;
    render(&spec, scrub, out)
}

fn outcome_json(args: &AnswerArgs) -> serde_json::Value {
    match (&args.pick, &args.steer) {
        (Some(key), _) => json!({"outcome": "pick", "key": key}),
        (None, Some(text)) => json!({"outcome": "steer", "text": text}),
        _ if args.approve => json!({"outcome": "approve"}),
        _ if args.reject => json!({"outcome": "reject"}),
        _ => json!({"outcome": "dismiss"}),
    }
}

/// Builds, validates and sends one answer.
///
/// The spec checked is the one of the version answered. A version the Ask does not hold prints
/// [`STALE`].
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a local validation failure or a server
/// refusal and [`CliError::Io`] when writing fails.
pub(crate) async fn answer(
    client: &mut AsksClient,
    scrub: &Scrub,
    args: &AnswerArgs,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = fetch(client, &args.id).await?;
    let latest = newest(&reply)?.version;
    let version = args.version.unwrap_or(latest);
    let stored = reply
        .versions
        .iter()
        .find(|v| v.version == version)
        .ok_or(CliError::Refused(STALE))?;
    let spec = spec_of(scrub, &stored.spec_json)?;
    let body = outcome_json(args).to_string();
    Outcome::from_json(body.as_bytes(), &spec, scrub.redactor()).map_err(|e| invalid(&e))?;
    let sent = client
        .answer_ask(AnswerAskRequest {
            ask_id: args.id.clone(),
            version,
            outcome_json: body,
        })
        .await
        .map_err(|s| refuse(&s))?
        .into_inner();
    writeln!(out, "{}\t{}", scrub.ident(&args.id), state_name(sent.state))?;
    Ok(())
}
