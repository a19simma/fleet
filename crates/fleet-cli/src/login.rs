//! `fleet auth login` and `fleet auth logout` (ADR-0097).
//!
//! Login signs the CLI in through the User's browser and stores the minted API token. The
//! loopback method binds `127.0.0.1` and takes a one-shot code from the browser, which it
//! exchanges with a PKCE verifier. The device method prints a sign-in code and polls. Every
//! failure is a fixed [`CliError::Refused`] text: no server message, no client input and no
//! token reaches the terminal.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use crate::trace::{Trace, TracedChannel};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fleet_core::constant_time_eq;
use fleet_proto::v1::fleet_cli_login_client::FleetCliLoginClient;
use fleet_proto::v1::{
    CliLoginFlow, CliPollStatus, ExchangeCliLoginRequest, PollCliLoginRequest,
    RevokeOwnCliTokenRequest, StartCliLoginReply, StartCliLoginRequest,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;
use tonic::{Code, Status};

use crate::config::{self, EnvSnapshot};
use crate::token_store::{self, StoreSet, TokenSource};
use crate::{CliError, auth, bearer, open_channel_with};

/// The text for a loopback sign-in that cannot open a browser.
pub const NO_BROWSER: &str = "no browser could be opened; run `fleet auth login --device`";

/// The text for a loopback sign-in that nobody approved before the request expired.
pub const LOOPBACK_TIMEOUT: &str = "no sign-in received, try `fleet auth login --device`";

/// The text for a loopback listener that dropped too many bad requests.
pub const CALLBACK_REFUSED: &str = "too many bad requests reached the sign-in listener; aborted";

/// The text for a sign-in address the client will not open or print.
pub const BAD_ORIGIN: &str = "the server sent a sign-in address this client will not use";

/// The text for a sign-in denied in the browser.
pub const DENIED: &str = "the sign-in was denied in the browser";

/// The text for a sign-in request the server no longer knows.
pub const EXPIRED: &str =
    "the sign-in request is unknown, expired or used; run `fleet auth login` again";

/// The line a login under the keychain opt-out ends with.
pub const KEYCHAIN_MAY_REMAIN: &str = "a keychain token from an earlier login may still exist and outrank this one; run `fleet auth logout` without the keychain opt-out to remove it";

/// The text when `logout` could not remove a stored copy of the token.
pub const LOGOUT_INCOMPLETE: &str =
    "logout incomplete: a stored copy of the token could not be removed";

/// The text for a token that no store accepted.
pub const NOT_STORED: &str =
    "signed in, but no store accepted the token, so it was discarded; run `fleet auth login` again";

const TOO_MANY: &str = "too many sign-ins or tokens; wait and retry, or revoke an old CLI token on the web UI tokens page";
const NOT_AVAILABLE: &str = "sign-in is not available on this server";
const START_REFUSED: &str = "the server refused the sign-in request";
const BAD_REPLY: &str = "the server sent an unusable sign-in reply";
const BIND_FAILED: &str = "could not open a local port for the sign-in";

/// The listener reads at most this many bytes of one request.
const MAX_REQUEST_BYTES: usize = 8 * 1024;

/// The listener gives one request this long to arrive.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// The listener aborts the sign-in after this many bad requests.
const MAX_BAD_REQUESTS: u8 = 16;
const MAX_POLL_FAILURES: u8 = 5;

const MAX_CODE_BYTES: usize = 256;
const MAX_LABEL_CHARS: usize = 64;
const MAX_POLL_INTERVAL_SECS: u32 = 60;
const MAX_REQUEST_SECS: u32 = 3_600;

const SUCCESS_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>fleet</title></head><body><p>Signed in. You can close this tab and return to the terminal.</p></body></html>";
const REFUSED_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>fleet</title></head><body><p>Request refused.</p></body></html>";

/// Opens a URL in the User's browser.
pub trait Browser: Send + Sync {
    /// Opens `url`. Returns whether a browser was launched.
    fn open(&self, url: &str) -> bool;
}

/// The system browser, through the hardened `webbrowser` launcher.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemBrowser;

impl Browser for SystemBrowser {
    fn open(&self, url: &str) -> bool {
        webbrowser::open(url).is_ok()
    }
}

/// What a sign-in run depends on besides the server: the browser and the length of one server
/// second.
#[derive(Clone)]
pub struct LoginSeams {
    browser: Arc<dyn Browser>,
    second: Duration,
}

impl LoginSeams {
    /// Seams over `browser`, with `second` as the real length of one second of server time.
    #[must_use]
    pub fn new(browser: Arc<dyn Browser>, second: Duration) -> Self {
        Self { browser, second }
    }

    /// The system browser and real seconds.
    #[must_use]
    pub fn system() -> Self {
        Self::new(Arc::new(SystemBrowser), Duration::from_secs(1))
    }
}

impl std::fmt::Debug for LoginSeams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoginSeams")
    }
}

/// How the sign-in reaches the browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    Loopback,
    Device,
}

/// What `login` and `logout` read once per run.
pub(crate) struct Context<'a> {
    pub(crate) server: Option<String>,
    pub(crate) insecure: bool,
    pub(crate) env: &'a EnvSnapshot,
    pub(crate) stores: &'a StoreSet,
    pub(crate) seams: &'a LoginSeams,
    pub(crate) timeouts: bool,
    pub(crate) trace: Trace,
}

impl Context<'_> {
    fn lookup(&self) -> impl Fn(&str) -> Option<String> {
        |name: &str| self.env.get(name)
    }

    fn account(&self) -> Result<String, CliError> {
        config::server_account(self.server.as_deref(), &self.lookup())
            .ok_or(CliError::Config(config::ConfigError::InvalidServer))
    }

    async fn channel(&self, config: &config::Config) -> Result<TracedChannel, CliError> {
        match open_channel_with(config, self.timeouts, true, &self.trace).await {
            Err(CliError::Connect(_)) => Err(CliError::Refused(auth::UNREACHABLE)),
            other => other,
        }
    }
}

pub(crate) fn choose(forced: Option<Method>, env: &EnvSnapshot, linux: bool) -> Method {
    if let Some(method) = forced {
        return method;
    }
    let set = |name: &str| config::non_empty(env.get(name)).is_some();
    let remote = [
        config::SSH_CONNECTION_VAR,
        config::SSH_CLIENT_VAR,
        config::SSH_TTY_VAR,
    ]
    .into_iter()
    .any(set);
    let headless = linux && !set(config::DISPLAY_VAR) && !set(config::WAYLAND_DISPLAY_VAR);
    if remote || headless {
        Method::Device
    } else {
        Method::Loopback
    }
}

struct Issued {
    token: String,
    expires_at_ms: i64,
}

struct Pkce {
    verifier: String,
    challenge: String,
    state: String,
}

fn random_text(bytes: usize) -> Result<String, CliError> {
    let mut buf = vec![0_u8; bytes];
    getrandom::fill(&mut buf).map_err(|_| CliError::Refused(BIND_FAILED))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

fn pkce() -> Result<Pkce, CliError> {
    let verifier = random_text(32)?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    Ok(Pkce {
        verifier,
        challenge,
        state: random_text(16)?,
    })
}

fn label(env: &EnvSnapshot) -> String {
    let host: String = config::non_empty(env.get(config::HOSTNAME_VAR))
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
        .take(MAX_LABEL_CHARS)
        .collect();
    if host.is_empty() {
        "fleet cli".to_owned()
    } else {
        host
    }
}

fn rpc_refusal(status: &Status, invalid: &'static str) -> CliError {
    CliError::Refused(match status.code() {
        Code::InvalidArgument | Code::NotFound => invalid,
        Code::ResourceExhausted => TOO_MANY,
        Code::Unavailable => NOT_AVAILABLE,
        _ => auth::UNREACHABLE,
    })
}

fn is_hex_handle(handle: &str) -> bool {
    handle.len() == 32
        && handle
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn web_url(origin: &str, path: &str) -> Result<String, CliError> {
    let bad = || CliError::Refused(BAD_ORIGIN);
    let trimmed = origin.trim_end_matches('/');
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(bad());
    }
    let uri: tonic::codegen::http::Uri = trimmed.parse().map_err(|_| bad())?;
    let (Some(scheme), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
        return Err(bad());
    };
    let plain_ok = scheme == "http" && config::is_loopback_host(authority.host());
    let path_clean = uri.query().is_none() && matches!(uri.path(), "" | "/");
    if !(scheme == "https" || plain_ok) || authority.as_str().contains('@') || !path_clean {
        return Err(bad());
    }
    Ok(format!("{scheme}://{authority}{path}"))
}

fn printable(text: &str, max: usize, allowed: impl Fn(char) -> bool) -> bool {
    !text.is_empty() && text.len() <= max && text.chars().all(allowed)
}

fn utc_minutes(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let rem = secs.rem_euclid(86_400);
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    )
}

fn seconds(count: u32, second: Duration) -> Duration {
    second.saturating_mul(count)
}

/// Signs in and stores the token.
///
/// # Errors
/// [`CliError::Refused`] with a fixed text for every failed step; [`CliError::Config`] for a
/// missing or invalid server; [`CliError::Io`] when writing fails.
pub(crate) async fn login(
    forced: Option<Method>,
    ctx: &Context<'_>,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let config = config::Config::anonymous(ctx.server.clone(), ctx.insecure, ctx.lookup())?;
    let account = ctx.account()?;
    let mut client = FleetCliLoginClient::new(ctx.channel(&config).await?);
    let method = choose(forced, ctx.env, cfg!(target_os = "linux"));
    let loopback = if method == Method::Loopback {
        loopback(&mut client, ctx, out).await?
    } else {
        None
    };
    let issued = match loopback {
        Some(issued) => issued,
        None if forced == Some(Method::Loopback) => return Err(CliError::Refused(NO_BROWSER)),
        None => device(&mut client, ctx, out).await?,
    };
    finish(ctx, &account, issued, out).await
}

async fn finish(
    ctx: &Context<'_>,
    account: &str,
    issued: Issued,
    out: &mut impl Write,
) -> Result<(), CliError> {
    if !printable(&issued.token, MAX_CODE_BYTES * 2, |c| c.is_ascii_graphic()) {
        return Err(CliError::Refused(BAD_REPLY));
    }
    for old in token_store::stored_tokens(ctx.stores, account, ctx.stores.keychain_enabled()).await
    {
        if old != issued.token {
            let _ = revoke(ctx, &old).await;
        }
    }
    let source = token_store::save_token(ctx.stores, account, &issued.token)
        .await
        .map_err(|_| CliError::Refused(NOT_STORED))?;
    writeln!(out, "signed in to {account}")?;
    writeln!(out, "token_source\t{source}")?;
    writeln!(out, "token_expires\t{}", utc_minutes(issued.expires_at_ms))?;
    if !ctx.stores.keychain_enabled() {
        writeln!(out, "{KEYCHAIN_MAY_REMAIN}")?;
    }
    if config::non_empty(ctx.env.get(config::TOKEN_VAR)).is_some() && source != TokenSource::Env {
        let _ = writeln!(
            std::io::stderr(),
            "fleet: warning: {} overrides the stored login; unset it to use the stored login",
            config::TOKEN_VAR
        );
    }
    Ok(())
}

async fn start(
    client: &mut FleetCliLoginClient<TracedChannel>,
    request: StartCliLoginRequest,
) -> Result<StartCliLoginReply, CliError> {
    client
        .start_cli_login(request)
        .await
        .map(tonic::Response::into_inner)
        .map_err(|status| rpc_refusal(&status, START_REFUSED))
}

async fn loopback(
    client: &mut FleetCliLoginClient<TracedChannel>,
    ctx: &Context<'_>,
    out: &mut impl Write,
) -> Result<Option<Issued>, CliError> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|_| CliError::Refused(BIND_FAILED))?;
    let port = listener
        .local_addr()
        .map_err(|_| CliError::Refused(BIND_FAILED))?
        .port();
    let pkce = pkce()?;
    let reply = start(
        client,
        StartCliLoginRequest {
            flow: CliLoginFlow::Loopback.into(),
            code_challenge: pkce.challenge.clone(),
            state: pkce.state.clone(),
            port: u32::from(port),
            label: label(ctx.env),
        },
    )
    .await?;
    if !is_hex_handle(&reply.handle) || reply.expires_in_secs == 0 {
        return Err(CliError::Refused(BAD_ORIGIN));
    }
    let url = web_url(&reply.web_origin, &format!("/cli/confirm/{}", reply.handle))?;
    let browser = Arc::clone(&ctx.seams.browser);
    let target = url.clone();
    let opened = tokio::task::spawn_blocking(move || browser.open(&target))
        .await
        .unwrap_or(false);
    if !opened {
        return Ok(None);
    }
    writeln!(
        out,
        "Opened your browser to sign in. If it did not open, visit:\n{url}"
    )?;
    out.flush()?;
    let total = seconds(
        reply.expires_in_secs.min(MAX_REQUEST_SECS),
        ctx.seams.second,
    );
    let code = wait_for_code(&listener, port, &pkce.state, total).await?;
    let exchanged = client
        .exchange_cli_login(ExchangeCliLoginRequest {
            auth_code: code,
            code_verifier: pkce.verifier,
        })
        .await
        .map_err(|status| rpc_refusal(&status, EXPIRED))?
        .into_inner();
    Ok(Some(Issued {
        token: exchanged.token,
        expires_at_ms: exchanged.expires_at_ms,
    }))
}

enum Verdict {
    Code(String),
    Bad,
    Empty,
}

fn transient_accept(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind;
    matches!(
        kind,
        ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::Interrupted
            | ErrorKind::WouldBlock
    )
}

async fn wait_for_code(
    listener: &TcpListener,
    port: u16,
    state: &str,
    total: Duration,
) -> Result<String, CliError> {
    let end = Instant::now() + total;
    let timed_out = || CliError::Refused(LOOPBACK_TIMEOUT);
    let mut bad = 0_u8;
    let mut accept_errors = 0_u8;
    loop {
        let accepted = tokio::time::timeout_at(end, listener.accept())
            .await
            .map_err(|_| timed_out())?;
        let mut stream = match accepted {
            Ok((stream, _)) => stream,
            Err(err) if transient_accept(err.kind()) && accept_errors < MAX_BAD_REQUESTS => {
                accept_errors += 1;
                continue;
            }
            Err(_) => return Err(CliError::Refused(BIND_FAILED)),
        };
        let verdict = tokio::time::timeout_at(end, serve_one(&mut stream, port, state))
            .await
            .map_err(|_| timed_out())?;
        match verdict {
            Verdict::Code(code) => return Ok(code),
            Verdict::Empty => {}
            Verdict::Bad => {
                bad += 1;
                if bad >= MAX_BAD_REQUESTS {
                    return Err(CliError::Refused(CALLBACK_REFUSED));
                }
            }
        }
    }
}

async fn read_head(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut head = Vec::new();
    let mut limited = stream.take(MAX_REQUEST_BYTES as u64 + 1);
    let mut chunk = [0_u8; 1024];
    loop {
        let read = limited.read(&mut chunk).await.ok()?;
        head.extend_from_slice(chunk.get(..read)?);
        if head.windows(4).any(|w| w == b"\r\n\r\n") {
            return Some(head);
        }
        if read == 0 || head.len() > MAX_REQUEST_BYTES {
            return Some(head);
        }
    }
}

fn response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn serve_one(stream: &mut TcpStream, port: u16, state: &str) -> Verdict {
    let head = tokio::time::timeout(READ_TIMEOUT, read_head(stream))
        .await
        .ok()
        .flatten();
    let Some(head) = head.filter(|head| !head.is_empty()) else {
        return Verdict::Empty;
    };
    let (verdict, page) = judge(&head, port, state).map_or_else(
        || (Verdict::Bad, response("404 Not Found", REFUSED_PAGE)),
        |code| (Verdict::Code(code), response("200 OK", SUCCESS_PAGE)),
    );
    let _ = stream.write_all(page.as_bytes()).await;
    let _ = stream.shutdown().await;
    verdict
}

fn token_chars(text: &str, max: usize) -> bool {
    printable(text, max, |c| {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '_')
    })
}

fn judge(head: &[u8], port: u16, state: &str) -> Option<String> {
    if head.len() > MAX_REQUEST_BYTES {
        return None;
    }
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut parts = lines.next()?.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if method != "GET" || parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return None;
    }
    let mut hosts = lines
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("host"))
        .map(|(_, value)| value.trim());
    let host = hosts.next()?;
    if hosts.next().is_some() || host != format!("127.0.0.1:{port}") {
        return None;
    }
    let (path, query) = target.split_once('?')?;
    if path != "/callback" {
        return None;
    }
    let (mut code, mut seen) = (None, None);
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        let slot = match key {
            "code" => &mut code,
            "state" => &mut seen,
            _ => return None,
        };
        if slot.replace(value).is_some() {
            return None;
        }
    }
    let (code, seen) = (code?, seen?);
    if !token_chars(code, MAX_CODE_BYTES) || !token_chars(seen, MAX_CODE_BYTES) {
        return None;
    }
    constant_time_eq(seen.as_bytes(), state.as_bytes()).then(|| code.to_owned())
}

async fn device(
    client: &mut FleetCliLoginClient<TracedChannel>,
    ctx: &Context<'_>,
    out: &mut impl Write,
) -> Result<Issued, CliError> {
    let reply = start(
        client,
        StartCliLoginRequest {
            flow: CliLoginFlow::Device.into(),
            label: label(ctx.env),
            ..StartCliLoginRequest::default()
        },
    )
    .await?;
    let url = web_url(&reply.web_origin, "/cli")?;
    let secret_ok = printable(&reply.poll_secret, MAX_CODE_BYTES, |c| c.is_ascii_graphic());
    let code_ok = printable(&reply.sign_in_code, 16, |c| {
        c.is_ascii_uppercase() || c.is_ascii_digit() || c == '-'
    });
    if !secret_ok || !code_ok || reply.expires_in_secs == 0 {
        return Err(CliError::Refused(BAD_REPLY));
    }
    writeln!(
        out,
        "To sign in, open {url} and enter this code:\n\n    {}\n",
        reply.sign_in_code
    )?;
    writeln!(out, "Waiting for approval...")?;
    out.flush()?;
    let second = ctx.seams.second;
    let mut interval = reply.interval_secs.clamp(1, MAX_POLL_INTERVAL_SECS);
    let mut failures = 0_u8;
    let end = Instant::now() + seconds(reply.expires_in_secs.min(MAX_REQUEST_SECS), second);
    loop {
        tokio::time::sleep(seconds(interval, second)).await;
        if Instant::now() >= end {
            return Err(CliError::Refused(EXPIRED));
        }
        let polled = match client
            .poll_cli_login(PollCliLoginRequest {
                poll_secret: reply.poll_secret.clone(),
            })
            .await
        {
            Ok(polled) => polled.into_inner(),
            Err(status) if transient_poll(&status) && failures + 1 < MAX_POLL_FAILURES => {
                failures += 1;
                continue;
            }
            Err(status) => return Err(rpc_refusal(&status, EXPIRED)),
        };
        failures = 0;
        match polled.status() {
            CliPollStatus::Approved => {
                return Ok(Issued {
                    token: polled.token,
                    expires_at_ms: polled.expires_at_ms,
                });
            }
            CliPollStatus::Denied => return Err(CliError::Refused(DENIED)),
            CliPollStatus::SlowDown => {
                interval = polled.interval_secs.clamp(interval, MAX_POLL_INTERVAL_SECS);
            }
            CliPollStatus::Pending | CliPollStatus::Unspecified => {}
        }
    }
}

fn transient_poll(status: &Status) -> bool {
    matches!(
        status.code(),
        Code::Unavailable | Code::DeadlineExceeded | Code::Unknown | Code::Internal
    )
}

enum Revoked {
    Yes,
    Kept,
    Failed,
}

async fn revoke(ctx: &Context<'_>, token: &str) -> Revoked {
    let masked = |name: &str| {
        if name == config::TOKEN_VAR {
            None
        } else {
            ctx.env.get(name)
        }
    };
    let stored = token_store::StoredToken::new(token.to_owned(), TokenSource::File, None);
    let Ok(config) =
        config::Config::from_lookup_with(ctx.server.clone(), ctx.insecure, masked, Some(stored))
    else {
        return Revoked::Failed;
    };
    let Ok(channel) = ctx.channel(&config).await else {
        return Revoked::Failed;
    };
    let Ok(bearer) = bearer(&config) else {
        return Revoked::Failed;
    };
    let mut client = FleetCliLoginClient::with_interceptor(channel, bearer);
    match client
        .revoke_own_cli_token(RevokeOwnCliTokenRequest {})
        .await
    {
        Ok(_) => Revoked::Yes,
        Err(status) if status.code() == Code::NotFound => Revoked::Kept,
        Err(_) => Revoked::Failed,
    }
}

fn removal(what: &str, result: Result<bool, token_store::StoreError>) -> Option<String> {
    match result {
        Ok(true) => Some(format!("removed the {what}")),
        Ok(false) => None,
        Err(_) => Some(format!("could not remove the {what}")),
    }
}

/// Revokes the stored CLI token on the server, then deletes the keychain entry and the file.
///
/// # Errors
/// [`CliError::Config`] for a missing or invalid server; [`CliError::Io`] when writing fails.
/// A failed revoke is reported on `out`, not as an error: the local copies are deleted anyway.
pub(crate) async fn logout(ctx: &Context<'_>, out: &mut impl Write) -> Result<(), CliError> {
    config::Config::anonymous(ctx.server.clone(), ctx.insecure, ctx.lookup())?;
    let account = ctx.account()?;
    let tokens = token_store::stored_tokens(ctx.stores, &account, true).await;
    let mut revoked = Vec::new();
    for token in &tokens {
        revoked.push(revoke(ctx, token).await);
    }
    let (keychain, file) = token_store::delete_stored(ctx.stores, &account).await;
    let keychain = if ctx.stores.keychain_enabled() {
        keychain
    } else {
        keychain.or(Ok(false))
    };
    let incomplete = keychain.is_err() || file.is_err();
    let mut lines = Vec::new();
    if !revoked.is_empty() {
        lines.push(if revoked.iter().all(|r| matches!(r, Revoked::Yes)) {
            "revoked the token on the server".to_owned()
        } else if revoked.iter().any(|r| matches!(r, Revoked::Failed)) {
            "not revoked on the server: the token stays valid until it expires; revoke it on the web UI tokens page".to_owned()
        } else {
            "the stored token is not a CLI sign-in token, so the server kept it".to_owned()
        });
    }
    lines.extend(removal("keychain entry", keychain));
    lines.extend(removal("token file", file));
    if lines.is_empty() {
        lines.push(format!("nothing stored for {account}"));
    }
    if config::non_empty(ctx.env.get(config::TOKEN_VAR)).is_some() {
        lines.push(format!(
            "{} is still set in the environment; logout leaves it alone",
            config::TOKEN_VAR
        ));
    }
    for line in lines {
        writeln!(out, "{line}")?;
    }
    if incomplete {
        return Err(CliError::Refused(LOGOUT_INCOMPLETE));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> EnvSnapshot {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        EnvSnapshot::capture(&move |name: &str| {
            vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
        })
    }

    #[test]
    fn only_connection_level_accept_errors_are_retried() {
        use std::io::ErrorKind;
        for kind in [
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionReset,
            ErrorKind::Interrupted,
            ErrorKind::WouldBlock,
        ] {
            assert!(transient_accept(kind), "{kind:?}");
        }
        for kind in [ErrorKind::PermissionDenied, ErrorKind::InvalidInput] {
            assert!(!transient_accept(kind), "{kind:?}");
        }
    }

    type Case = (
        Option<Method>,
        &'static [(&'static str, &'static str)],
        bool,
        Method,
    );

    #[test]
    fn the_method_follows_the_flags_then_ssh_then_the_display() {
        let cases: [Case; 11] = [
            (None, &[("DISPLAY", ":0")], true, Method::Loopback),
            (
                None,
                &[("WAYLAND_DISPLAY", "wayland-0")],
                true,
                Method::Loopback,
            ),
            (None, &[], true, Method::Device),
            (None, &[], false, Method::Loopback),
            (
                None,
                &[("DISPLAY", ":0"), ("SSH_CONNECTION", "a b c d")],
                true,
                Method::Device,
            ),
            (None, &[("SSH_CLIENT", "a b c")], false, Method::Device),
            (None, &[("SSH_TTY", "/dev/pts/1")], false, Method::Device),
            (None, &[("SSH_TTY", "")], false, Method::Loopback),
            (
                Some(Method::Device),
                &[("DISPLAY", ":0")],
                true,
                Method::Device,
            ),
            (
                Some(Method::Loopback),
                &[("SSH_TTY", "/dev/pts/1")],
                true,
                Method::Loopback,
            ),
            (Some(Method::Loopback), &[], true, Method::Loopback),
        ];
        for (forced, vars, linux, want) in cases {
            assert_eq!(choose(forced, &env(vars), linux), want, "{vars:?} {linux}");
        }
    }

    #[test]
    fn the_expiry_prints_in_the_server_format() {
        assert_eq!(utc_minutes(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_minutes(1_800_000_000_000), "2027-01-15 08:00 UTC");
        assert_eq!(utc_minutes(951_782_400_000), "2000-02-29 00:00 UTC");
        assert_eq!(utc_minutes(-1_000), "1969-12-31 23:59 UTC");
    }

    #[test]
    fn a_label_keeps_only_host_characters() {
        let value = env(&[("HOSTNAME", "my laptop\u{7};rm -rf")]);
        assert_eq!(label(&value), "mylaptoprm-rf");
        assert_eq!(label(&env(&[])), "fleet cli");
    }

    #[test]
    fn a_web_url_needs_https_or_loopback_http_and_a_bare_origin() {
        let ok = [
            ("https://fleet.example", "https://fleet.example/cli"),
            ("https://fleet.example/", "https://fleet.example/cli"),
            (
                "https://fleet.example:8443",
                "https://fleet.example:8443/cli",
            ),
            ("http://127.0.0.1:8080", "http://127.0.0.1:8080/cli"),
            ("http://localhost:8080", "http://localhost:8080/cli"),
        ];
        for (origin, want) in ok {
            assert_eq!(
                web_url(origin, "/cli").unwrap_or_default(),
                want,
                "{origin}"
            );
        }
        let bad = [
            "http://fleet.example",
            "https://u@fleet.example",
            "https://fleet.example/path",
            "https://fleet.example?x=1",
            "https://fleet.example\n",
            "https://fleet .example",
            "ftp://fleet.example",
            "",
            "/",
        ];
        for origin in bad {
            assert!(web_url(origin, "/cli").is_err(), "{origin:?}");
        }
    }

    #[test]
    fn the_judge_accepts_one_exact_callback_only() {
        let good = "GET /callback?code=abc_-1&state=st HTTP/1.1\r\nHost: 127.0.0.1:5000\r\n\r\n";
        assert_eq!(
            judge(good.as_bytes(), 5000, "st"),
            Some("abc_-1".to_owned())
        );
        let wrong_port = judge(good.as_bytes(), 5001, "st");
        assert_eq!(wrong_port, None);
        assert_eq!(judge(good.as_bytes(), 5000, "other"), None);
        let bad = [
            "GET /callback?code=a&state=st HTTP/1.1\r\nHost: localhost:5000\r\n\r\n",
            "GET /callback?code=a&state=st HTTP/1.1\r\n\r\n",
            "GET /callback?code=a&state=st HTTP/1.1\r\nHost: 127.0.0.1:5000\r\nHost: 127.0.0.1:5000\r\n\r\n",
            "GET /callback?code=a&state=st&x=1 HTTP/1.1\r\nHost: 127.0.0.1:5000\r\n\r\n",
            "GET /callback?code=a&code=b&state=st HTTP/1.1\r\nHost: 127.0.0.1:5000\r\n\r\n",
            "GET /callback?code=%41&state=st HTTP/1.1\r\nHost: 127.0.0.1:5000\r\n\r\n",
            "GET /callback/?code=a&state=st HTTP/1.1\r\nHost: 127.0.0.1:5000\r\n\r\n",
            "POST /callback?code=a&state=st HTTP/1.1\r\nHost: 127.0.0.1:5000\r\n\r\n",
            "GET /callback HTTP/1.1\r\nHost: 127.0.0.1:5000\r\n\r\n",
        ];
        for request in bad {
            assert_eq!(judge(request.as_bytes(), 5000, "st"), None, "{request:?}");
        }
        let long = format!(
            "GET /callback?code={}&state=st HTTP/1.1\r\nHost: 127.0.0.1:5000\r\n\r\n",
            "a".repeat(MAX_CODE_BYTES + 1)
        );
        assert_eq!(judge(long.as_bytes(), 5000, "st"), None);
    }
}
