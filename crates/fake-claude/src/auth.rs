//! `auth status` and `auth login`, backed by files in the config directory.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::Config;
use crate::json::Json;
use crate::time::now_ms;

const CREDENTIALS: &str = ".credentials.json";
const STATUS_FILE: &str = ".fake-auth-status";
const LOGIN_SEQ: &str = ".fake-login-seq";
const LOGIN_URL: &str = "https://claude.ai/oauth/authorize?client=fake-claude";

pub(crate) fn set_status(config: &Config, code: i32) -> io::Result<()> {
    fs::create_dir_all(&config.config_dir)?;
    fs::write(config.config_dir.join(STATUS_FILE), code.to_string())
}

pub(crate) fn login_seq(dir: &Path) -> u64 {
    fs::read_to_string(dir.join(LOGIN_SEQ))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

pub(crate) fn status(config: &Config, out: &mut dyn Write) -> io::Result<i32> {
    let dir = &config.config_dir;
    if let Some(code) = fs::read_to_string(dir.join(STATUS_FILE))
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
    {
        return Ok(code);
    }
    if config.env_token {
        writeln!(out, "{}", Json::object([("loggedIn", Json::Bool(true))]))?;
        return Ok(0);
    }
    let expiry = fs::read_to_string(dir.join(CREDENTIALS))
        .ok()
        .and_then(|text| Json::parse(&text))
        .and_then(|creds| creds.get("claudeAiOauth")?.get("expiresAt")?.as_u64());
    if let Some(ms) = expiry {
        let report = Json::object([
            ("loggedIn", Json::Bool(true)),
            ("loginExpiresAt", Json::number(ms)),
        ]);
        writeln!(out, "{report}")?;
        return Ok(0);
    }
    writeln!(out, "{}", Json::object([("loggedIn", Json::Bool(false))]))?;
    Ok(1)
}

pub(crate) fn login(
    config: &Config,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> io::Result<i32> {
    write!(
        out,
        "Browser didn't open? Use the url below to sign in:\n\n{LOGIN_URL}\n\nPaste code here if prompted > "
    )?;
    out.flush()?;
    let mut code = String::new();
    stdin.read_line(&mut code)?;
    let code = code.trim();
    if code.is_empty() {
        writeln!(err, "Login cancelled: no code was entered")?;
        return Ok(1);
    }
    let dir = &config.config_dir;
    fs::create_dir_all(dir)?;
    let seq = login_seq(dir) + 1;
    let credentials = Json::object([(
        "claudeAiOauth",
        Json::object([
            ("accessToken", Json::text(format!("fake-access-{seq}"))),
            ("refreshToken", Json::text(format!("fake-refresh-{seq}"))),
            (
                "expiresAt",
                Json::number(now_ms().saturating_add(config.login_ttl_ms)),
            ),
            (
                "scopes",
                Json::Arr(vec![
                    Json::text("user:inference"),
                    Json::text("user:profile"),
                ]),
            ),
            ("subscriptionType", Json::text("max")),
        ]),
    )]);
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(dir.join(CREDENTIALS))?;
    writeln!(file, "{credentials}")?;
    fs::write(dir.join(LOGIN_SEQ), seq.to_string())?;
    match fs::remove_file(dir.join(STATUS_FILE)) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    writeln!(out, "Login successful.")?;
    Ok(0)
}
