//! The `-p` run: scenario replay, directives, session records, hooks and `@ask`.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::time::Instant;

use crate::args::PrintArgs;
use crate::json::Json;
use crate::mcp::{self, Client};
use crate::scenario::{self, Step};
use crate::time::nanos;
use crate::{Config, auth, hooks};

const DEFAULT_SCENARIO: &str = "smoke-success";
const SESSIONS_DIR: &str = ".fake-sessions";
const FLEET_ASK: &str = "fleet_ask";
const AT_401: &str = ".fake-401-at";
const EXIT_USAGE: i32 = 2;
const EXIT_FAILED: i32 = 1;

#[derive(Debug)]
pub(crate) struct Failure {
    message: String,
    code: i32,
}

impl Failure {
    pub(crate) fn usage(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: EXIT_USAGE,
        }
    }

    pub(crate) const fn code(&self) -> i32 {
        self.code
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self {
            message: error.to_string(),
            code: EXIT_FAILED,
        }
    }
}

struct Toolcall {
    id: String,
    name: String,
    input: Json,
}

struct Player<'a> {
    config: &'a Config,
    out: &'a mut dyn Write,
    session: String,
    mcp: Vec<(String, Option<Client>)>,
    pending: Vec<Toolcall>,
    result: Option<bool>,
    calls: u32,
}

fn session_id() -> String {
    let mut state = nanos() ^ (u128::from(std::process::id()) << 64) ^ 0x9E37_79B9_7F4A_7C15;
    for _ in 0..4 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
    }
    let bits = (state & !(0xF << 76) | (0x4 << 76)) & !(0x3 << 62) | (0x2 << 62);
    let hex = format!("{bits:032x}");
    let (time_low, rest) = hex.split_at(8);
    let (time_mid, rest) = rest.split_at(4);
    let (time_high, rest) = rest.split_at(4);
    let (clock, node) = rest.split_at(4);
    format!("{time_low}-{time_mid}-{time_high}-{clock}-{node}")
}

fn read_scenario(config: &Config, name: &str) -> Result<Vec<Step>, Failure> {
    let path = config.scenario_dir.join(format!("{name}.jsonl"));
    let text = fs::read_to_string(&path)
        .map_err(|_| Failure::usage(format!("unknown scenario '{name}'")))?;
    scenario::parse(&text).map_err(Failure::usage)
}

pub(crate) fn play(
    config: &Config,
    print: &PrintArgs,
    out: &mut dyn Write,
) -> Result<i32, Failure> {
    let sessions = config.config_dir.join(SESSIONS_DIR);
    let (session, recorded) = match print.resume.as_deref() {
        Some(id) if scenario::valid_name(id) => {
            let recorded = fs::read_to_string(sessions.join(id)).ok();
            (id.to_owned(), recorded)
        }
        Some(_) => return Err(Failure::usage("--resume needs a session id")),
        None => (session_id(), None),
    };
    let name = scenario::marker(&print.prompt)
        .map(str::to_owned)
        .or(recorded)
        .unwrap_or_else(|| DEFAULT_SCENARIO.to_owned());
    let steps = read_scenario(config, &name)?;
    fs::create_dir_all(&sessions)?;
    fs::write(sessions.join(&session), &name)?;
    let mut player = Player {
        config,
        out,
        session,
        mcp: Vec::new(),
        pending: Vec::new(),
        result: None,
        calls: 0,
    };
    player.connect_mcp(print.mcp_config.as_deref())?;
    player.hook(
        "SessionStart",
        Json::object([("source", Json::text("startup"))]),
    );
    player.hook(
        "UserPromptSubmit",
        Json::object([("prompt", Json::text(print.prompt.as_str()))]),
    );
    for step in steps {
        if !player.step(step)? {
            break;
        }
    }
    if player.result.is_some() {
        player.hook(
            "Stop",
            Json::object([("stop_hook_active", Json::Bool(false))]),
        );
    }
    player.hook(
        "SessionEnd",
        Json::object([("reason", Json::text("other"))]),
    );
    Ok(i32::from(player.result != Some(true)))
}

impl Player<'_> {
    fn hook(&self, event: &str, payload: Json) {
        hooks::fire(self.config, event, &self.session, payload);
    }

    fn connect_mcp(&mut self, config: Option<&str>) -> Result<(), Failure> {
        let Some(config) = config else {
            return Ok(());
        };
        for server in mcp::servers(config).map_err(Failure::usage)? {
            let client = self
                .config
                .spawn
                .open(&server)
                .and_then(Client::connect)
                .ok();
            self.mcp.push((server.name, client));
        }
        Ok(())
    }

    fn emit(&mut self, value: &Json) -> io::Result<()> {
        writeln!(self.out, "{value}")?;
        self.out.flush()
    }

    fn step(&mut self, step: Step) -> Result<bool, Failure> {
        match step {
            Step::Line { text, terminated } => self.line(&text, terminated)?,
            Step::WaitFile(path) => self.wait_for(&self.config.cwd.join(path))?,
            Step::Gate(name) => {
                fs::write(self.config.cwd.join(format!("{name}.reached")), "")?;
                self.wait_for(&self.config.cwd.join(format!("{name}.open")))?;
            }
            Step::AuthStatus(code) => auth::set_status(self.config, code)?,
            Step::Result401 => return Ok(!self.result_401()?),
            Step::Ask { tool, arguments } => self.ask(&tool, &arguments)?,
        }
        Ok(true)
    }

    fn wait_for(&self, path: &Path) -> Result<(), Failure> {
        let started = Instant::now();
        while !path.exists() {
            if started.elapsed() >= self.config.wait_limit {
                return Err(Failure {
                    message: "wait limit reached".to_owned(),
                    code: EXIT_FAILED,
                });
            }
            std::thread::sleep(self.config.poll_every);
        }
        Ok(())
    }

    fn line(&mut self, text: &str, terminated: bool) -> io::Result<()> {
        let Some(mut value) = Json::parse(text) else {
            write!(self.out, "{text}{}", if terminated { "\n" } else { "" })?;
            self.result.get_or_insert(false);
            return self.out.flush();
        };
        if value.has("session_id") {
            value.set("session_id", Json::text(self.session.as_str()));
        }
        if value.get("subtype").and_then(Json::as_str) == Some("init")
            && value.get("type").and_then(Json::as_str) == Some("system")
            && !self.mcp.is_empty()
        {
            value.set("mcp_servers", self.mcp_listing());
        }
        self.emit(&value)?;
        self.observe(&value);
        Ok(())
    }

    fn mcp_listing(&self) -> Json {
        Json::Arr(
            self.mcp
                .iter()
                .map(|(name, client)| {
                    let status = if client.is_some() {
                        "connected"
                    } else {
                        "failed"
                    };
                    Json::object([
                        ("name", Json::text(name.as_str())),
                        ("status", Json::text(status)),
                    ])
                })
                .collect(),
        )
    }

    fn observe(&mut self, value: &Json) {
        match value.get("type").and_then(Json::as_str) {
            Some("assistant") => {
                for item in content(value) {
                    if item.get("type").and_then(Json::as_str) == Some("tool_use") {
                        self.pending.push(Toolcall {
                            id: item
                                .get("id")
                                .and_then(Json::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            name: item
                                .get("name")
                                .and_then(Json::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            input: item.get("input").cloned().unwrap_or(Json::Null),
                        });
                    }
                }
            }
            Some("user") => {
                for item in content(value) {
                    if item.get("type").and_then(Json::as_str) == Some("tool_result") {
                        self.tool_result(item);
                    }
                }
            }
            Some("result") => {
                let failed = value.get("is_error").and_then(Json::as_bool) == Some(true);
                self.result = Some(!failed);
            }
            _ => {}
        }
    }

    fn tool_result(&self, item: &Json) {
        let id = item
            .get("tool_use_id")
            .and_then(Json::as_str)
            .unwrap_or_default();
        let call = self.pending.iter().find(|call| call.id == id);
        let failed = item.get("is_error").and_then(Json::as_bool) == Some(true);
        let text = result_text(item);
        let mut payload = Json::object([
            (
                "tool_name",
                Json::text(call.map_or("", |call| call.name.as_str())),
            ),
            ("tool_use_id", Json::text(id)),
            (
                "tool_input",
                call.map_or_else(|| Json::Obj(Vec::new()), |call| call.input.clone()),
            ),
        ]);
        if failed {
            payload.set("error", Json::text(text));
            payload.set("is_interrupt", Json::Bool(false));
            self.hook("PostToolUseFailure", payload);
        } else {
            payload.set(
                "tool_response",
                Json::object([("content", Json::text(text))]),
            );
            self.hook("PostToolUse", payload);
        }
    }

    fn result_401(&mut self) -> Result<bool, Failure> {
        let dir = &self.config.config_dir;
        let seq = auth::login_seq(dir);
        let fired = fs::read_to_string(dir.join(AT_401))
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok());
        if fired.is_some_and(|at| at != seq) {
            return Ok(false);
        }
        fs::create_dir_all(dir)?;
        fs::write(dir.join(AT_401), seq.to_string())?;
        let hint = Json::object([
            ("type", Json::text("system")),
            ("subtype", Json::text("api_retry")),
            ("attempt", Json::number(1)),
            ("max_retries", Json::number(10)),
            ("retry_delay_ms", Json::number(1000)),
            ("error_status", Json::number(401)),
            ("error", Json::text("authentication_failed")),
        ]);
        self.emit(&hint)?;
        let usage = Json::object([
            ("input_tokens", Json::number(0)),
            ("output_tokens", Json::number(0)),
        ]);
        let body = r#"API Error: 401 {"type":"error","error":{"type":"authentication_error","message":"OAuth token has expired."}}"#;
        let result = Json::object([
            ("type", Json::text("result")),
            ("subtype", Json::text("success")),
            ("is_error", Json::Bool(true)),
            ("api_error_status", Json::number(401)),
            ("duration_ms", Json::number(120)),
            ("duration_api_ms", Json::number(80)),
            ("num_turns", Json::number(1)),
            ("result", Json::text(body)),
            ("session_id", Json::text(self.session.as_str())),
            ("total_cost_usd", Json::number(0)),
            ("usage", usage),
        ]);
        self.emit(&result)?;
        self.observe(&result);
        Ok(true)
    }

    fn ask(&mut self, tool: &str, arguments: &str) -> Result<(), Failure> {
        let arguments =
            Json::parse(arguments).ok_or_else(|| Failure::usage("@ask arguments are not JSON"))?;
        self.calls += 1;
        let id = format!("toolu_fake_{}", self.calls);
        let name = format!("mcp__{FLEET_ASK}__{tool}");
        let call = Json::object([
            ("type", Json::text("assistant")),
            (
                "message",
                Json::object([
                    ("role", Json::text("assistant")),
                    (
                        "content",
                        Json::Arr(vec![Json::object([
                            ("type", Json::text("tool_use")),
                            ("id", Json::text(id.as_str())),
                            ("name", Json::text(name)),
                            ("input", arguments.clone()),
                        ])]),
                    ),
                ]),
            ),
            ("session_id", Json::text(self.session.as_str())),
        ]);
        self.emit(&call)?;
        self.observe(&call);
        let client = self
            .mcp
            .iter_mut()
            .find(|(server, _)| server == FLEET_ASK)
            .and_then(|(_, client)| client.as_mut())
            .ok_or_else(|| {
                Failure::from(io::Error::other("@ask without a connected MCP server"))
            })?;
        let (text, failed) = client.call(tool, arguments)?;
        let mut item = Json::object([
            ("type", Json::text("tool_result")),
            ("tool_use_id", Json::text(id)),
            ("content", Json::text(text)),
        ]);
        if failed {
            item.set("is_error", Json::Bool(true));
        }
        let reply = Json::object([
            ("type", Json::text("user")),
            (
                "message",
                Json::object([
                    ("role", Json::text("user")),
                    ("content", Json::Arr(vec![item])),
                ]),
            ),
            ("session_id", Json::text(self.session.as_str())),
        ]);
        self.emit(&reply)?;
        self.observe(&reply);
        Ok(())
    }
}

fn content(value: &Json) -> &[Json] {
    value
        .get("message")
        .and_then(|message| message.get("content"))
        .and_then(Json::as_array)
        .unwrap_or_default()
}

fn result_text(item: &Json) -> String {
    match item.get("content") {
        Some(Json::Str(text)) => text.clone(),
        Some(Json::Arr(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text")?.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}
