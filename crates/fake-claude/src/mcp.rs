//! The MCP stdio client the fake plays the model with for `@ask`.

use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};

use crate::json::Json;

const PROTOCOL_VERSION: &str = "2025-03-26";

/// One `mcpServers` entry of the `--mcp-config` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServer {
    /// The name the server is listed under.
    pub name: String,
    /// The program to start.
    pub command: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// Extra environment for the server.
    pub env: Vec<(String, String)>,
}

/// The two ends of a connection to an MCP server.
pub struct McpPipe {
    /// Lines the server writes.
    pub reader: Box<dyn BufRead + Send>,
    /// Lines the client writes.
    pub writer: Box<dyn Write + Send>,
    /// The server process, killed when the pipe drops.
    pub child: Option<Child>,
}

impl Drop for McpPipe {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Opens a connection to an MCP server.
pub trait McpSpawn {
    /// Starts or reaches `server`.
    ///
    /// # Errors
    ///
    /// Fails when the server cannot be started.
    fn open(&self, server: &McpServer) -> io::Result<McpPipe>;
}

/// Starts the server as a child process.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessSpawn;

impl McpSpawn for ProcessSpawn {
    fn open(&self, server: &McpServer) -> io::Result<McpPipe> {
        let mut child = Command::new(&server.command)
            .args(&server.args)
            .envs(server.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("no stdout"))?;
        Ok(McpPipe {
            reader: Box::new(BufReader::new(stdout)),
            writer: Box::new(stdin),
            child: Some(child),
        })
    }
}

pub(crate) fn servers(config: &str) -> Result<Vec<McpServer>, String> {
    let parsed = Json::parse(config).ok_or("--mcp-config is not JSON")?;
    let Some(Json::Obj(entries)) = parsed.get("mcpServers") else {
        return Err("--mcp-config has no mcpServers".to_owned());
    };
    entries
        .iter()
        .map(|(name, entry)| {
            let command = entry
                .get("command")
                .and_then(Json::as_str)
                .ok_or("mcp server has no command")?;
            let args = entry
                .get("args")
                .and_then(Json::as_array)
                .into_iter()
                .flatten()
                .filter_map(|arg| arg.as_str().map(str::to_owned))
                .collect();
            let env = match entry.get("env") {
                Some(Json::Obj(vars)) => vars
                    .iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                    .collect(),
                _ => Vec::new(),
            };
            Ok(McpServer {
                name: name.clone(),
                command: command.to_owned(),
                args,
                env,
            })
        })
        .collect()
}

pub(crate) struct Client {
    pipe: McpPipe,
    next_id: u64,
}

impl Client {
    pub(crate) fn connect(pipe: McpPipe) -> io::Result<Self> {
        let mut client = Self { pipe, next_id: 1 };
        let init = client.request(
            "initialize",
            Json::object([
                ("protocolVersion", Json::text(PROTOCOL_VERSION)),
                ("capabilities", Json::Obj(Vec::new())),
                (
                    "clientInfo",
                    Json::object([
                        ("name", Json::text("claude-code")),
                        ("version", Json::text(crate::CLAUDE_VERSION)),
                    ]),
                ),
            ]),
        )?;
        if init.get("protocolVersion").is_none() {
            return Err(io::Error::other("initialize reply has no protocolVersion"));
        }
        let note = Json::object([
            ("jsonrpc", Json::text("2.0")),
            ("method", Json::text("notifications/initialized")),
        ]);
        writeln!(client.pipe.writer, "{note}")?;
        client.pipe.writer.flush()?;
        let tools = client.request("tools/list", Json::Obj(Vec::new()))?;
        if tools.get("tools").and_then(Json::as_array).is_none() {
            return Err(io::Error::other("tools/list reply has no tools"));
        }
        Ok(client)
    }

    pub(crate) fn call(&mut self, tool: &str, arguments: Json) -> io::Result<(String, bool)> {
        let result = self.request(
            "tools/call",
            Json::object([("name", Json::text(tool)), ("arguments", arguments)]),
        )?;
        let text = result
            .get("content")
            .and_then(Json::as_array)
            .and_then(<[Json]>::first)
            .and_then(|item| item.get("text")?.as_str())
            .unwrap_or_default()
            .to_owned();
        let failed = result.get("isError").and_then(Json::as_bool) == Some(true);
        Ok((text, failed))
    }

    fn request(&mut self, method: &str, params: Json) -> io::Result<Json> {
        let id = self.next_id;
        self.next_id += 1;
        let message = Json::object([
            ("jsonrpc", Json::text("2.0")),
            ("id", Json::number(id)),
            ("method", Json::text(method)),
            ("params", params),
        ]);
        writeln!(self.pipe.writer, "{message}")?;
        self.pipe.writer.flush()?;
        loop {
            let mut line = String::new();
            if self.pipe.reader.read_line(&mut line)? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let Some(reply) = Json::parse(line.trim()) else {
                continue;
            };
            if reply.get("id").and_then(Json::as_u64) != Some(id) {
                continue;
            }
            return match (reply.get("result"), reply.get("error")) {
                (Some(result), _) => Ok(result.clone()),
                (None, Some(error)) => Err(io::Error::other(error.to_string())),
                (None, None) => Err(io::Error::other("reply has neither result nor error")),
            };
        }
    }
}
