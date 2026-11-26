//! `fleetd ask-mcp`: a stdio MCP server that gives a Claude job the tools `ask_decision`,
//! `submit_plan` and `ask_wait` (ADR-0102).
//!
//! The workspace has no MCP crate, so this speaks the small part of JSON-RPC 2.0 that Claude Code
//! needs: `initialize`, `ping`, `tools/list`, `tools/call` and the `initialized` notification.
//! Each tool call is one or two exchanges with the `ask` service on the Job socket. While a call
//! is pending, a `notifications/progress` goes out every [`PROGRESS_EVERY`] when the client sent
//! a progress token, so an idle tool timeout cannot cut a long wait. Nothing but JSON-RPC
//! messages is written to stdout.

use std::future::Future;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};

use crate::jobsock::{MAX_FRAME_BYTES, ServiceName, connect, read_frame, write_frame};

/// Seconds between progress notifications of a pending call.
pub const PROGRESS_EVERY: Duration = Duration::from_secs(30);

/// Longest one exchange with the service takes: the wait slice plus headroom.
pub const EXCHANGE_BOUND: Duration = Duration::from_secs(90);

/// Most bytes of one JSON-RPC line from the client.
pub const MAX_LINE_BYTES: usize = 256 * 1024;

const PROTOCOL_VERSION: &str = "2025-03-26";
const SERVER_NAME: &str = "fleet-ask";
const WAIT_REQUEST_S: u64 = 60;

/// A boxed future of one socket exchange.
pub type ExchangeFuture<'a> = Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>>;

/// Sends one request frame to the `ask` service and returns the reply frame.
pub trait AskTransport: Send + Sync {
    /// One exchange.
    fn call(&self, request: Vec<u8>) -> ExchangeFuture<'_>;
}

/// The Job socket as an [`AskTransport`].
#[derive(Debug, Clone)]
pub struct SocketTransport {
    socket: PathBuf,
}

impl SocketTransport {
    /// A transport over the Job socket at `socket`.
    #[must_use]
    pub const fn new(socket: PathBuf) -> Self {
        Self { socket }
    }
}

impl AskTransport for SocketTransport {
    fn call(&self, request: Vec<u8>) -> ExchangeFuture<'_> {
        Box::pin(async move {
            let invalid = || io::Error::from(io::ErrorKind::InvalidData);
            let parent = self.socket.parent().ok_or_else(invalid)?;
            let uid = std::fs::metadata(parent)?.uid();
            let exchange = async {
                let mut stream = connect(&self.socket, ServiceName::Ask, uid).await?;
                write_frame(&mut stream, &request).await?;
                read_frame(&mut BufReader::new(stream)).await
            };
            tokio::time::timeout(EXCHANGE_BOUND, exchange)
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
        })
    }
}

fn decision_schema() -> Value {
    let option = json!({
        "type": "object",
        "properties": {
            "key": {"type": "string", "description": "short id, [a-z0-9_-], at most 32 chars"},
            "label": {"type": "string", "description": "at most 80 chars"},
            "detail": {"type": "string"},
            "consequence": {"type": "string"}
        },
        "required": ["key", "label"]
    });
    json!({
        "type": "object",
        "properties": {
            "question": {"type": "string", "description": "what you need decided, at most 500 chars"},
            "why": {"type": "string", "description": "why it arises now"},
            "options": {"type": "array", "items": option, "minItems": 2, "maxItems": 5},
            "recommended_key": {"type": "string"},
            "default_key": {"type": "string", "description": "used if nobody answers in time"},
            "expires_in_s": {"type": "integer"},
            "ask_id": {"type": "string", "description": "set to submit a new version after a reroll"}
        },
        "required": ["question", "options"]
    })
}

fn plan_schema() -> Value {
    let step = json!({
        "type": "object",
        "properties": {
            "key": {"type": "string"},
            "title": {"type": "string"},
            "detail": {"type": "string"},
            "files": {"type": "array", "items": {"type": "string"}},
            "risk": {"type": "string", "enum": ["low", "medium", "high"]},
            "depends_on": {"type": "array", "items": {"type": "string"}}
        },
        "required": ["key", "title", "risk"]
    });
    json!({
        "type": "object",
        "properties": {
            "summary": {"type": "string"},
            "steps": {"type": "array", "items": step},
            "sections": {"type": "array", "items": {"type": "string"}},
            "risks": {"type": "array", "items": {"type": "string"}},
            "open_decisions": {"type": "array", "items": {"type": "object"}, "description": "decisions with key, question, options and affects_step_keys"},
            "plan_file": {"type": "string"},
            "expires_in_s": {"type": "integer"},
            "ask_id": {"type": "string", "description": "set to submit a new version after a reroll"}
        },
        "required": ["summary", "steps"]
    })
}

fn tools() -> Value {
    json!([
        {
            "name": "ask_decision",
            "description": "Ask the user to choose between 2 to 5 options. Returns the choice, or `pending` with an ask_id to pass to ask_wait.",
            "inputSchema": decision_schema()
        },
        {
            "name": "submit_plan",
            "description": "Submit a plan for the user to approve, steer or reject before you act on it. Returns the answer, or `pending` with an ask_id to pass to ask_wait.",
            "inputSchema": plan_schema()
        },
        {
            "name": "ask_wait",
            "description": "Keep waiting for the answer to an earlier ask. Call it again while it returns `pending`.",
            "inputSchema": {
                "type": "object",
                "properties": {"ask_id": {"type": "string"}},
                "required": ["ask_id"]
            }
        }
    ])
}

struct ToolResult {
    text: String,
    error: bool,
}

impl ToolResult {
    fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            error: false,
        }
    }

    fn err(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            error: true,
        }
    }

    fn value(&self) -> Value {
        json!({"content": [{"type": "text", "text": self.text}], "isError": self.error})
    }
}

pub(crate) const UNAVAILABLE: &str = "The ask service is not available. Decide yourself and record your assumption; for a plan, write it to a file and stop.";

pub(crate) fn error_text(code: &str, detail: Option<&str>) -> String {
    match (code, detail) {
        ("invalid", Some(detail)) => {
            format!("The ask was refused: {detail}. Fix it and call again.")
        }
        ("invalid", None) => "The ask was refused as malformed.".to_owned(),
        ("refused", _) => {
            "The ask is not open at that version, or was already answered.".to_owned()
        }
        ("limit", _) => "Too many asks. Decide yourself and record your assumption.".to_owned(),
        _ => UNAVAILABLE.to_owned(),
    }
}

pub(crate) async fn exchange(transport: &dyn AskTransport, request: &Value) -> Option<Value> {
    let bytes = serde_json::to_vec(request).ok()?;
    if bytes.len() > MAX_FRAME_BYTES {
        return None;
    }
    let frame = transport.call(bytes).await.ok()?;
    serde_json::from_slice(&frame).ok()
}

fn pending_text(ask_id: &str) -> String {
    format!(
        "pending: the user has not answered yet. Call ask_wait with ask_id `{ask_id}` to keep waiting, and do nothing else meanwhile."
    )
}

fn reply_result(reply: &Value, ask_id: &str) -> ToolResult {
    match reply.get("status").and_then(Value::as_str) {
        Some("done") => ToolResult::ok(
            reply
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
        Some("pending") => ToolResult::ok(pending_text(ask_id)),
        Some("error") => ToolResult::err(error_text(
            reply
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            reply.get("detail").and_then(Value::as_str),
        )),
        _ => ToolResult::err(UNAVAILABLE),
    }
}

async fn wait_exchange(transport: &dyn AskTransport, ask_id: &str) -> Option<ToolResult> {
    let request = json!({"op": "wait", "ask_id": ask_id, "wait_s": WAIT_REQUEST_S});
    let reply = exchange(transport, &request).await?;
    Some(reply_result(&reply, ask_id))
}

async fn wait_for(transport: &dyn AskTransport, ask_id: &str) -> ToolResult {
    wait_exchange(transport, ask_id)
        .await
        .unwrap_or_else(|| ToolResult::err(UNAVAILABLE))
}

/// The `submit` request for a spec given as `arguments`, with `kind` set and an `ask_id` field
/// moved out of the spec. `None` when `arguments` is not an object or the request is over
/// [`MAX_FRAME_BYTES`].
pub(crate) fn submit_request(kind: &str, arguments: &Value) -> Option<Value> {
    let Value::Object(mut spec) = arguments.clone() else {
        return None;
    };
    let ask_id = spec.remove("ask_id");
    spec.insert("kind".to_owned(), json!(kind));
    if kind == "decision" {
        spec.entry("key".to_owned())
            .or_insert_with(|| json!("decision"));
    }
    let request = json!({"op": "submit", "spec": spec, "ask_id": ask_id});
    let size = serde_json::to_vec(&request).ok()?.len();
    (size <= MAX_FRAME_BYTES).then_some(request)
}

async fn submit(transport: &dyn AskTransport, tool: &str, arguments: &Value) -> ToolResult {
    let kind = if tool == "ask_decision" {
        "decision"
    } else {
        "plan"
    };
    let Some(request) = submit_request(kind, arguments) else {
        return ToolResult::err(error_text("invalid", None));
    };
    let Some(reply) = exchange(transport, &request).await else {
        return ToolResult::err(UNAVAILABLE);
    };
    if reply.get("status").and_then(Value::as_str) != Some("ok") {
        return reply_result(&reply, "");
    }
    let Some(id) = reply.get("ask_id").and_then(Value::as_str) else {
        return ToolResult::err(UNAVAILABLE);
    };
    wait_exchange(transport, id)
        .await
        .unwrap_or_else(|| ToolResult::ok(pending_text(id)))
}

async fn call_tool(transport: &dyn AskTransport, name: &str, arguments: &Value) -> ToolResult {
    match name {
        "ask_decision" | "submit_plan" => submit(transport, name, arguments).await,
        "ask_wait" => match arguments.get("ask_id").and_then(Value::as_str) {
            Some(id) => wait_for(transport, id).await,
            None => ToolResult::err(error_text("invalid", None)),
        },
        _ => ToolResult::err("unknown tool"),
    }
}

async fn send<W: AsyncWrite + Unpin>(writer: &mut W, message: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(message).map_err(io::Error::other)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

async fn tool_call<W: AsyncWrite + Unpin>(
    writer: &mut W,
    transport: &dyn AskTransport,
    params: &Value,
    progress_every: Duration,
) -> io::Result<ToolResult> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let token = params.pointer("/_meta/progressToken").cloned();
    let call = call_tool(transport, name, &arguments);
    tokio::pin!(call);
    let mut tick =
        tokio::time::interval_at(tokio::time::Instant::now() + progress_every, progress_every);
    let mut count = 0_u64;
    loop {
        tokio::select! {
            result = &mut call => return Ok(result),
            _ = tick.tick() => {
                if let Some(token) = &token {
                    count += 1;
                    let note = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": {"progressToken": token, "progress": count}
                    });
                    send(writer, &note).await?;
                }
            }
        }
    }
}

async fn read_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let read = (&mut *reader)
        .take(MAX_LINE_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)
        .await?;
    if read == 0 {
        return Ok(None);
    }
    if line.len() > MAX_LINE_BYTES {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    Ok(Some(line))
}

/// Serves MCP on `reader` and `writer` until `reader` ends.
///
/// # Errors
///
/// Fails when a line is over [`MAX_LINE_BYTES`] or a read or write fails.
pub async fn serve<R, W>(
    mut reader: R,
    mut writer: W,
    transport: &dyn AskTransport,
    progress_every: Duration,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    while let Some(line) = read_line(&mut reader).await? {
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            send(&mut writer, &rpc_error(&Value::Null, -32700, "parse error")).await?;
            continue;
        };
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        let response = match method {
            "initialize" => {
                let version = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(PROTOCOL_VERSION);
                json!({"jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")}
                }})
            }
            "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
            "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools()}}),
            "tools/call" => {
                let result = tool_call(&mut writer, transport, &params, progress_every).await?;
                json!({"jsonrpc": "2.0", "id": id, "result": result.value()})
            }
            _ => rpc_error(&id, -32601, "method not found"),
        };
        send(&mut writer, &response).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::io::{AsyncWriteExt, BufReader};

    use super::{AskTransport, ExchangeFuture, MAX_LINE_BYTES, serve};

    struct Slow;

    impl AskTransport for Slow {
        fn call(&self, _request: Vec<u8>) -> ExchangeFuture<'_> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(230)).await;
                Ok(serde_json::to_vec(&json!({"status": "pending"})).unwrap_or_default())
            })
        }
    }

    struct SubmitOnly;

    impl AskTransport for SubmitOnly {
        fn call(&self, request: Vec<u8>) -> ExchangeFuture<'_> {
            Box::pin(async move {
                if serde_json::from_slice::<Value>(&request)
                    .is_ok_and(|value| value["op"] == "submit")
                {
                    Ok(serde_json::to_vec(
                        &json!({"status": "ok", "ask_id": "ask-9", "version": 1, "expires_in_s": 60}),
                    )
                    .unwrap_or_default())
                } else {
                    Err(io::Error::from(io::ErrorKind::ConnectionReset))
                }
            })
        }
    }

    #[tokio::test]
    async fn a_failed_first_wait_after_a_submit_still_hands_back_the_ask_id() {
        let arguments = json!({"question": "Which?", "options": [{"key": "a", "label": "A"}]});
        let result = super::submit(&SubmitOnly, "ask_decision", &arguments).await;
        assert!(!result.error, "{}", result.text);
        assert!(result.text.contains("ask-9"), "{}", result.text);
    }

    async fn run(input: Vec<u8>) -> (io::Result<()>, Vec<Value>) {
        let (mut client, server_in) = tokio::io::duplex(1 << 21);
        let (server_out, mut sink) = tokio::io::duplex(1 << 21);
        client.write_all(&input).await.expect("write");
        drop(client);
        let served = serve(
            BufReader::new(server_in),
            server_out,
            &Slow,
            Duration::from_millis(100),
        )
        .await;
        let mut text = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut sink, &mut text)
            .await
            .expect("read");
        let lines = text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        (served, lines)
    }

    #[tokio::test]
    async fn a_pending_call_sends_progress_when_the_client_gave_a_token() {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "ask_wait", "arguments": {"ask_id": "a1"}, "_meta": {"progressToken": "t1"}
        }});
        let (served, lines) = run(format!("{call}\n").into_bytes()).await;
        assert!(served.is_ok());
        let progress = lines
            .iter()
            .filter(|line| line["method"] == "notifications/progress")
            .count();
        assert!(progress >= 2, "{lines:?}");
        let last = lines.last().expect("response");
        assert_eq!(last["id"], 1);
        assert!(
            last["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("pending"))
        );
    }

    #[tokio::test]
    async fn a_line_over_the_cap_ends_the_server() {
        let mut input = vec![b'x'; MAX_LINE_BYTES + 10];
        input.push(b'\n');
        let (served, lines) = run(input).await;
        assert_eq!(
            served.err().map(|err| err.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        assert_eq!(lines.len(), 0);
    }
}
