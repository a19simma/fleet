//! `fleetd ask submit` and `fleetd ask wait`: the ask service from a shell, for an agent with no
//! MCP client (ADR-0102).
//!
//! Both subcommands reuse [`crate::ask_mcp::SocketTransport`], so they reach the `ask` service
//! over the Job socket with the same peer check and no other path out. A reply goes to stdout as
//! one JSON line. A refusal goes to stderr as a line chosen by the service's refusal code; the only
//! server text in it is the fixed [`fleet_core::ask::AskError`] wording of an invalid spec.

use std::io::{self, Read, Write};
use std::path::PathBuf;

use fleet_core::Redactor;
use fleet_core::ask::{AskKind, AskSpec, MAX_POLL_WAIT_S, MAX_SPEC_JSON_BYTES};
use serde_json::{Value, json};

use crate::ask_mcp::{
    AskTransport, SocketTransport, UNAVAILABLE, error_text, exchange, submit_request,
};

/// Exit code of `ask wait` when the ask is still open: `EX_TEMPFAIL`. Call `ask wait` again.
pub const EXIT_PENDING: u8 = 75;

/// Exit code of `ask wait` when the ask expired with no answer.
pub const EXIT_EXPIRED: u8 = 3;

/// Exit code of `ask wait` when the ask was cancelled.
pub const EXIT_CANCELLED: u8 = 4;

/// Exit code of a refusal or a transport failure.
pub const EXIT_FAILED: u8 = 1;

/// Where `ask submit` reads the spec from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecSource {
    /// Standard input, written `-`.
    Stdin,
    /// A file, written `@path`.
    File(PathBuf),
}

impl SpecSource {
    /// Parses `-` or `@path`. Anything else is `None`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "-" => Some(Self::Stdin),
            _ => raw
                .strip_prefix('@')
                .filter(|path| !path.is_empty())
                .map(|path| Self::File(PathBuf::from(path))),
        }
    }

    fn read(&self, stdin: &mut (dyn Read + Send)) -> io::Result<Vec<u8>> {
        let cap = MAX_SPEC_JSON_BYTES as u64 + 1;
        let mut bytes = Vec::new();
        match self {
            Self::Stdin => stdin.take(cap).read_to_end(&mut bytes)?,
            Self::File(path) => std::fs::File::open(path)?
                .take(cap)
                .read_to_end(&mut bytes)?,
        };
        Ok(bytes)
    }
}

fn fail(err: &mut (dyn Write + Send), text: &str) -> u8 {
    let _ = writeln!(err, "fleetd ask: {text}");
    EXIT_FAILED
}

fn transport(socket: Option<PathBuf>) -> Option<SocketTransport> {
    socket.map(SocketTransport::new)
}

fn refusal(reply: &Value) -> String {
    error_text(
        reply
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        reply.get("detail").and_then(Value::as_str),
    )
}

/// Validates the spec of `kind` read from `source`, submits it and prints the reply line.
///
/// Returns the exit code: 0 when the ask is open, [`EXIT_FAILED`] for no socket, an unreadable
/// or invalid spec, a refusal or a transport failure. A spec is checked with
/// [`fleet_core::ask::AskSpec::from_json`] before anything is sent.
pub async fn submit(
    socket: Option<PathBuf>,
    kind: AskKind,
    source: &SpecSource,
    stdin: &mut (dyn Read + Send),
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> u8 {
    let Some(transport) = transport(socket) else {
        return fail(err, "no job socket");
    };
    submit_via(&transport, kind, source, stdin, out, err).await
}

async fn submit_via(
    transport: &dyn AskTransport,
    kind: AskKind,
    source: &SpecSource,
    stdin: &mut (dyn Read + Send),
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> u8 {
    let Ok(bytes) = source.read(stdin) else {
        return fail(err, "the spec could not be read");
    };
    let Ok(arguments) = serde_json::from_slice::<Value>(&bytes) else {
        return fail(err, "the spec is not valid JSON");
    };
    let Some(request) = submit_request(kind.as_str(), &arguments) else {
        return fail(err, "the spec is not a JSON object within the size cap");
    };
    let checked = serde_json::to_vec(request.get("spec").unwrap_or(&Value::Null))
        .map_err(|_| ())
        .and_then(|spec| {
            AskSpec::from_json(&spec, &Redactor::default()).map_err(|refused| {
                let _ = writeln!(err, "fleetd ask: the spec was refused: {refused}");
            })
        });
    if checked.is_err() {
        return EXIT_FAILED;
    }
    let Some(reply) = exchange(transport, &request).await else {
        return fail(err, UNAVAILABLE);
    };
    if reply.get("status").and_then(Value::as_str) != Some("ok") {
        return fail(err, &refusal(&reply));
    }
    if writeln!(out, "{reply}").is_err() {
        return EXIT_FAILED;
    }
    0
}

/// Waits at most `timeout_s` seconds, capped at [`MAX_POLL_WAIT_S`], for the answer to `ask_id`
/// and prints the reply line.
///
/// Returns 0 on any outcome but expiry and cancel (read `outcome` to tell a pick from a reject), [`EXIT_PENDING`] when the ask is still open, [`EXIT_EXPIRED`] or
/// [`EXIT_CANCELLED`] when it ended with no answer, else [`EXIT_FAILED`]. The reply is printed
/// in every case but a failure, so an expired decision still shows its default.
pub async fn wait(
    socket: Option<PathBuf>,
    ask_id: &str,
    timeout_s: u32,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> u8 {
    let Some(transport) = transport(socket) else {
        return fail(err, "no job socket");
    };
    wait_via(&transport, ask_id, timeout_s, out, err).await
}

async fn wait_via(
    transport: &dyn AskTransport,
    ask_id: &str,
    timeout_s: u32,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> u8 {
    let request = json!({"op": "wait", "ask_id": ask_id, "wait_s": timeout_s.min(MAX_POLL_WAIT_S)});
    let Some(mut reply) = exchange(transport, &request).await else {
        return fail(err, UNAVAILABLE);
    };
    match reply.get("status").and_then(Value::as_str) {
        Some("pending") => {
            let _ = writeln!(out, "{}", json!({"status": "pending", "ask_id": ask_id}));
            EXIT_PENDING
        }
        Some("done") => {
            if let Some(fields) = reply.as_object_mut() {
                fields.insert("ask_id".to_owned(), json!(ask_id));
            }
            if writeln!(out, "{reply}").is_err() {
                return EXIT_FAILED;
            }
            match reply.get("outcome").and_then(Value::as_str) {
                Some("cancelled") => EXIT_CANCELLED,
                Some("expired") => EXIT_EXPIRED,
                Some(_) => 0,
                None => EXIT_FAILED,
            }
        }
        Some("error") => fail(err, &refusal(&reply)),
        _ => fail(err, UNAVAILABLE),
    }
}
