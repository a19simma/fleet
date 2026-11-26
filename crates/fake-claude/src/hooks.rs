//! Hook invocation: `fleetd hook <Event>` with a JSON payload on stdin.

use std::io::Write;
use std::process::{Command, Stdio};

use crate::Config;
use crate::json::Json;

pub(crate) fn fire(config: &Config, event: &str, session: &str, mut payload: Json) {
    payload.set("session_id", Json::text(session));
    payload.set("transcript_path", Json::text(""));
    payload.set("cwd", Json::text(config.cwd.to_string_lossy()));
    payload.set("hook_event_name", Json::text(event));
    let spawned = Command::new(&config.hook_program)
        .arg("hook")
        .arg(event)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = spawned else {
        return;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{payload}");
    }
    let _ = child.wait();
}
