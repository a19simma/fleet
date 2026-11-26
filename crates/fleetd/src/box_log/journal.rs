//! The journal reader: a fixed `journalctl` argv, one JSON entry per line, parsed as untrusted.
//!
//! No argument comes from a job or from the journal except the resume cursor, which must match
//! the journald cursor grammar before it reaches the argv. An entry over [`MAX_ENTRY_BYTES`]
//! is skipped whole, a non-UTF-8 message is decoded lossily, and an unknown unit is dropped.

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use fleet_proto::v1::{BoxLogLevel, BoxLogUnit};
use serde_json::{Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};

use crate::backoff::{Backoff, SystemRandom};

/// Path of the journal reader on a box.
pub const JOURNALCTL_PATH: &str = "/usr/bin/journalctl";

/// Longest journal entry read, in bytes. A longer entry is skipped.
pub const MAX_ENTRY_BYTES: usize = 64 * 1024;

/// Lines read from the journal at the first start, to cover the time before fleetd started.
pub const BACKFILL_LINES: u32 = 200;

/// Units the reader follows, as `journalctl -u` patterns.
pub const UNIT_PATTERNS: [&str; 9] = [
    "fleetd.service",
    "fleet-agent@*.service",
    "fleet-env@*.service",
    "fleet-tool-install@*.service",
    "box-enroll.service",
    "dockerd.service",
    "docker.service",
    "box-bootlog.service",
    "docker-data.service",
];

const FIELDS: &str = "MESSAGE,PRIORITY,_SYSTEMD_UNIT,UNIT";

const MAX_CURSOR_BYTES: usize = 512;

const MAX_JOB_ID_BYTES: usize = 64;

/// One journal entry reduced to what the shipper keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEntry {
    /// The unit the entry maps to.
    pub unit: BoxLogUnit,
    /// The job id of a job unit.
    pub job: Option<String>,
    /// The level the journal priority maps to.
    pub level: BoxLogLevel,
    /// The message, not yet cleaned or redacted.
    pub message: String,
    /// The journald cursor of the entry, when it is well formed.
    pub cursor: Option<String>,
}

/// Where the reader gets entries.
pub trait JournalSource: Send + 'static {
    /// The next entry, or `None` when the source has ended for good.
    fn next(&mut self) -> impl Future<Output = Option<RawEntry>> + Send;
}

/// Maps a systemd unit name to a box log unit and, for a job unit, the job id.
#[must_use]
pub fn classify(unit: &str) -> Option<(BoxLogUnit, Option<String>)> {
    match unit {
        "fleetd.service" => return Some((BoxLogUnit::Fleetd, None)),
        "box-enroll.service" => return Some((BoxLogUnit::Enrol, None)),
        "dockerd.service" | "docker.service" => return Some((BoxLogUnit::Dockerd, None)),
        "box-bootlog.service" | "docker-data.service" => return Some((BoxLogUnit::Boot, None)),
        _ => {}
    }
    ["fleet-agent@", "fleet-env@", "fleet-tool-install@"]
        .iter()
        .find_map(|prefix| unit.strip_prefix(prefix))
        .and_then(|rest| rest.strip_suffix(".service"))
        .map(|id| {
            let valid = !id.is_empty()
                && id.len() <= MAX_JOB_ID_BYTES
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
            (BoxLogUnit::Job, valid.then(|| id.to_owned()))
        })
}

/// Maps a syslog priority to a level. A missing or unknown priority is `Info`.
#[must_use]
pub const fn level_of(priority: Option<u8>) -> BoxLogLevel {
    match priority {
        Some(0..=3) => BoxLogLevel::Error,
        Some(4) => BoxLogLevel::Warn,
        Some(7) => BoxLogLevel::Debug,
        _ => BoxLogLevel::Info,
    }
}

fn text_field(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let bytes: Option<Vec<u8>> = items
                .iter()
                .map(|item| item.as_u64().and_then(|n| u8::try_from(n).ok()))
                .collect();
            bytes.map_or_else(
                || items.first().and_then(text_field),
                |bytes| Some(String::from_utf8_lossy(&bytes).into_owned()),
            )
        }
        _ => None,
    }
}

fn valid_cursor(cursor: &str) -> bool {
    !cursor.is_empty()
        && cursor.len() <= MAX_CURSOR_BYTES
        && cursor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'=' | b';' | b'-' | b'_'))
}

/// Parses one `journalctl -o json` line. `None` for bad JSON, an unmapped unit or no message.
#[must_use]
pub fn parse_entry(line: &[u8]) -> Option<RawEntry> {
    if line.len() > MAX_ENTRY_BYTES {
        return None;
    }
    let fields: Map<String, Value> = serde_json::from_slice(line).ok()?;
    let get = |name: &str| fields.get(name).and_then(text_field);
    let from = get("_SYSTEMD_UNIT").filter(|unit| unit != "init.scope");
    let unit_name = from.or_else(|| get("UNIT"))?;
    let (unit, job) = classify(&unit_name)?;
    let message = get("MESSAGE")?;
    let priority = get("PRIORITY").and_then(|p| p.parse::<u8>().ok());
    let cursor = get("__CURSOR").filter(|cursor| valid_cursor(cursor));
    Some(RawEntry {
        unit,
        job,
        level: level_of(priority),
        message,
        cursor,
    })
}

/// How one capped read of a line ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineRead {
    /// A whole line is in the buffer, newline removed.
    Line,
    /// A line over the cap was read and dropped.
    TooLong,
    /// The stream ended. A partial last line is dropped.
    Eof,
}

/// Reads one newline-terminated line of at most `cap` bytes into `buf`.
///
/// `buf` and `skipping` hold the state of a partly read line, so a dropped call loses nothing.
///
/// # Errors
///
/// Returns the read error of `reader`.
pub async fn read_capped_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    skipping: &mut bool,
    cap: usize,
) -> io::Result<LineRead> {
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(LineRead::Eof);
        }
        let newline = chunk.iter().position(|b| *b == b'\n');
        let take = newline.unwrap_or(chunk.len());
        if !*skipping {
            if buf.len() + take > cap {
                *skipping = true;
                buf.clear();
            } else if let Some(part) = chunk.get(..take) {
                buf.extend_from_slice(part);
            }
        }
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(if std::mem::take(skipping) {
                LineRead::TooLong
            } else {
                LineRead::Line
            });
        }
    }
}

struct Running {
    child: Child,
    reader: BufReader<ChildStdout>,
}

/// Follows the journal through `journalctl`, restarting it with a backoff when it ends.
pub struct JournalctlSource {
    bin: PathBuf,
    cursor: Option<String>,
    running: Option<Running>,
    buf: Vec<u8>,
    skipping: bool,
    wait: Option<Duration>,
    backoff: Backoff<SystemRandom>,
}

impl JournalctlSource {
    /// A source that runs `bin`.
    #[must_use]
    pub fn new(bin: impl Into<PathBuf>) -> Self {
        Self {
            bin: bin.into(),
            cursor: None,
            running: None,
            buf: Vec::new(),
            skipping: false,
            wait: None,
            backoff: Backoff::standard(SystemRandom::new()),
        }
    }

    pub(super) fn argv(&self) -> Vec<String> {
        let mut argv: Vec<String> = [
            "--follow",
            "--no-pager",
            "--quiet",
            "--all",
            "--output=json",
        ]
        .map(str::to_owned)
        .into();
        argv.push(format!("--output-fields={FIELDS}"));
        match &self.cursor {
            Some(cursor) => argv.push(format!("--after-cursor={cursor}")),
            None => argv.push(format!("--lines={BACKFILL_LINES}")),
        }
        for pattern in UNIT_PATTERNS {
            argv.push("-u".to_owned());
            argv.push(pattern.to_owned());
        }
        argv
    }

    fn start(&self) -> io::Result<Running> {
        let mut child = Command::new(&self.bin)
            .args(self.argv())
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("no stdout"))?;
        Ok(Running {
            child,
            reader: BufReader::new(stdout),
        })
    }

    fn lose(&mut self) {
        if let Some(mut running) = self.running.take() {
            let _ = running.child.start_kill();
        }
        self.buf.clear();
        self.skipping = false;
        self.wait = Some(self.backoff.next_delay());
    }
}

impl JournalSource for JournalctlSource {
    async fn next(&mut self) -> Option<RawEntry> {
        loop {
            if self.running.is_none() {
                if let Some(wait) = self.wait.take() {
                    tokio::time::sleep(wait).await;
                }
                match self.start() {
                    Ok(running) => self.running = Some(running),
                    Err(err) => {
                        tracing::warn!(kind = ?err.kind(), "journal reader did not start");
                        self.wait = Some(self.backoff.next_delay());
                        continue;
                    }
                }
            }
            let Some(running) = self.running.as_mut() else {
                continue;
            };
            let read = read_capped_line(
                &mut running.reader,
                &mut self.buf,
                &mut self.skipping,
                MAX_ENTRY_BYTES,
            )
            .await;
            match read {
                Ok(LineRead::Line) => {
                    let entry = parse_entry(&self.buf);
                    self.buf.clear();
                    if let Some(entry) = entry {
                        self.backoff.reset();
                        if entry.cursor.is_some() {
                            self.cursor.clone_from(&entry.cursor);
                        }
                        return Some(entry);
                    }
                }
                Ok(LineRead::TooLong) => self.buf.clear(),
                Ok(LineRead::Eof) | Err(_) => {
                    tracing::warn!("journal reader ended, restarting");
                    self.lose();
                }
            }
        }
    }
}
