//! Bounded primitives for provider limit signals and the per-attempt observation sink (ADR-0116, ADR-0118).
//!
//! Provider parsers read raw input only through [`read_json_line`], turn fields into numbers
//! only through [`parse_u64`], and hand a [`Signal`] to a [`LimitSink`]. Every failure drops the
//! observation: nothing here returns provider text.
//!
//! The runner feeds each agent stdout line to [`claude`], the only provider parser. The server
//! holds no agent credential (ADR-0118), so the observations describe a box-local Claude login.

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use fleet_core::limit::{
    LimitReason, LimitSource, LimitStatus, MAX_LIMIT_OBSERVATIONS, MAX_RESET_AHEAD,
    MAX_UTILIZATION_BP, Window,
};
use fleet_proto::limit::{wire_reason, wire_source, wire_status, wire_window};
use fleet_proto::v1::CredentialLimitObservation;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

/// Most bytes of one JSON line a parser reads, newline excluded.
pub const MAX_JSON_LINE_BYTES: usize = 64 * 1024;

/// Most bytes [`read_json_line`] discards from the rest of an over-long line.
pub const MAX_SKIP_BYTES: usize = 16 * 1024 * 1024;

/// Most bytes [`parse_u64`] accepts: the digits of `u64::MAX`.
pub const MAX_INTEGER_BYTES: usize = 20;

/// One read of [`read_json_line`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonLine {
    /// A line of at most the cap in bytes, newline removed.
    Line(Vec<u8>),
    /// The line passed the cap; its rest was discarded.
    TooLong,
    /// The reader ended.
    Eof,
}

/// Reads one line of at most `cap` bytes through `take(cap + 1)`.
///
/// An over-long line is discarded up to its newline or [`MAX_SKIP_BYTES`], whichever comes
/// first, so the next call starts on the following line.
///
/// # Errors
///
/// Returns the reader's IO error.
pub async fn read_json_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    cap: usize,
) -> io::Result<JsonLine> {
    let mut buf = Vec::new();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    (&mut *reader)
        .take(limit)
        .read_until(b'\n', &mut buf)
        .await?;
    if buf.is_empty() {
        return Ok(JsonLine::Eof);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        return Ok(JsonLine::Line(buf));
    }
    if buf.len() > cap {
        skip_line(reader).await?;
        return Ok(JsonLine::TooLong);
    }
    Ok(JsonLine::Line(buf))
}

async fn skip_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<()> {
    let mut skipped = 0;
    while skipped < MAX_SKIP_BYTES {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(());
        }
        let room = MAX_SKIP_BYTES - skipped;
        if let Some(at) = available.iter().take(room).position(|&b| b == b'\n') {
            reader.consume(at + 1);
            return Ok(());
        }
        let taken = available.len().min(room);
        reader.consume(taken);
        skipped += taken;
    }
    Ok(())
}

/// Parses ASCII decimal digits into a `u64`. No sign, space, exponent or separator.
#[must_use]
pub fn parse_u64(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_INTEGER_BYTES {
        return None;
    }
    bytes.iter().try_fold(0_u64, |acc, &b| {
        let digit = ascii_digit(b)?;
        acc.checked_mul(10)?.checked_add(u64::from(digit))
    })
}

const fn ascii_digit(byte: u8) -> Option<u8> {
    if byte.is_ascii_digit() {
        Some(byte - b'0')
    } else {
        None
    }
}

/// What an HTTP status from a model API says about the login, if anything.
///
/// 429 is `exhausted` with `rate_limited`, 401 and 403 are `disabled` with `auth_failed`. 529,
/// every other 5xx and every other status say nothing about the login.
#[must_use]
pub const fn status_signal(code: u16) -> Option<(LimitStatus, LimitReason)> {
    match code {
        429 => Some((LimitStatus::Exhausted, LimitReason::RateLimited)),
        401 | 403 => Some((LimitStatus::Disabled, LimitReason::AuthFailed)),
        _ => None,
    }
}

/// One parsed provider limit signal for the box-local login, before range checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signal {
    /// Limit window.
    pub window: Window,
    /// State in the window.
    pub status: LimitStatus,
    /// Provider-reported remaining amount.
    pub remaining: Option<u64>,
    /// Provider-reported limit.
    pub limit: Option<u64>,
    /// Utilization in basis points.
    pub utilization_bp: Option<u32>,
    /// Window reset, Unix milliseconds.
    pub reset_at_ms: Option<u64>,
    /// When fleetd saw the signal, Unix milliseconds.
    pub observed_at_ms: u64,
    /// Where the signal came from. [`LimitSource::Manual`] is dropped.
    pub source: LimitSource,
    /// Why the state holds.
    pub reason: LimitReason,
}

impl Signal {
    fn admissible(&self, now_ms: u64) -> bool {
        let wire_max = i64::MAX.unsigned_abs();
        let reset_max =
            now_ms.saturating_add(u64::try_from(MAX_RESET_AHEAD.as_millis()).unwrap_or(u64::MAX));
        self.source != LimitSource::Manual
            && self.utilization_bp.is_none_or(|v| v <= MAX_UTILIZATION_BP)
            && self
                .reset_at_ms
                .is_none_or(|v| v <= reset_max && v <= wire_max)
            && self.remaining.is_none_or(|v| v <= wire_max)
            && self.limit.is_none_or(|v| v <= wire_max)
            && self.observed_at_ms <= wire_max
    }

    const fn blocks(&self) -> bool {
        match self.status {
            LimitStatus::Exhausted => true,
            LimitStatus::Disabled => !matches!(self.reason, LimitReason::AuthFailed),
            LimitStatus::Ok | LimitStatus::Warning => false,
        }
    }
}

const _: () = assert!(Window::ALL.len() <= MAX_LIMIT_OBSERVATIONS);

#[derive(Debug, Clone, Copy)]
struct Held {
    signal: Signal,
    before_exit: bool,
}

/// Observations of one Job attempt for its Claude login, newest per window.
///
/// A non-blocking signal never replaces a blocking one held for the same window, so a later
/// `allowed` line cannot clear a limit seen in the same attempt. One entry per window keeps a drain under [`MAX_LIMIT_OBSERVATIONS`]; `cap` shrinks it in tests.
#[derive(Debug)]
pub(crate) struct Collector {
    bound: bool,
    cap: usize,
    exited: bool,
    held: BTreeMap<&'static str, Held>,
}

/// What [`LimitSink::drain`] hands the terminal report.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Drained {
    /// Wire observations, at most [`MAX_LIMIT_OBSERVATIONS`].
    pub limits: Vec<CredentialLimitObservation>,
    /// True when a blocking observation in `limits` came before agent exit: `exhausted`, or
    /// `disabled` for any reason but `auth_failed`.
    pub blocked: bool,
}

impl Collector {
    pub(crate) const fn with_cap(cap: usize) -> Self {
        Self {
            bound: false,
            cap,
            exited: false,
            held: BTreeMap::new(),
        }
    }

    pub(crate) const fn bind(&mut self) {
        self.bound = true;
    }

    pub(crate) fn observe(&mut self, signal: Signal, now_ms: u64) -> bool {
        if !self.bound || self.cap == 0 || !signal.admissible(now_ms) {
            return false;
        }
        let key = signal.window.wire_name();
        if let Some(old) = self.held.get(key)
            && (old.signal.observed_at_ms > signal.observed_at_ms
                || (old.signal.blocks() && !signal.blocks()))
        {
            return false;
        }
        if !self.held.contains_key(key) && self.held.len() >= self.cap {
            let oldest = self
                .held
                .iter()
                .min_by_key(|(_, held)| held.signal.observed_at_ms)
                .map(|(k, held)| (*k, held.signal.observed_at_ms));
            match oldest {
                Some((k, at)) if at <= signal.observed_at_ms => {
                    self.held.remove(k);
                }
                _ => return false,
            }
        }
        self.held.insert(
            key,
            Held {
                signal,
                before_exit: !self.exited,
            },
        );
        true
    }

    pub(crate) const fn mark_exit(&mut self) {
        self.exited = true;
    }

    pub(crate) const fn reopen(&mut self) {
        self.exited = false;
    }

    pub(crate) fn forget_auth_failed(&mut self) {
        self.held
            .retain(|_, held| !matches!(held.signal.reason, LimitReason::AuthFailed));
    }

    pub(crate) fn blocked(&self) -> bool {
        self.held
            .values()
            .any(|held| held.before_exit && held.signal.blocks())
    }

    pub(crate) fn drain(&mut self) -> Drained {
        let blocked = self.blocked();
        if !self.bound {
            return Drained::default();
        }
        let limits = std::mem::take(&mut self.held)
            .into_values()
            .map(|held| wire(&held.signal))
            .collect();
        Drained { limits, blocked }
    }
}

fn wire(signal: &Signal) -> CredentialLimitObservation {
    CredentialLimitObservation {
        window: wire_window(signal.window).into(),
        status: wire_status(signal.status).into(),
        remaining: signal.remaining,
        limit: signal.limit,
        utilization_bp: signal.utilization_bp,
        reset_at_ms: signal.reset_at_ms,
        observed_at_ms: signal.observed_at_ms,
        source: wire_source(signal.source).into(),
        reason: wire_reason(signal.reason).into(),
    }
}

/// Unix milliseconds of `time`, zero before the epoch.
#[must_use]
pub fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Shared handle to the observations of one Job attempt.
///
/// The runner binds the sink for a Job that runs under a login, marks the agent exit, and drains the sink into the terminal `ReportJob`. Parsers call [`LimitSink::observe`].
/// Before [`LimitSink::bind`] every signal is dropped.
#[derive(Debug, Clone)]
pub struct LimitSink {
    inner: Arc<Mutex<Collector>>,
    clock: fn() -> SystemTime,
}

impl Default for LimitSink {
    fn default() -> Self {
        Self::with_clock(SystemTime::now)
    }
}

impl LimitSink {
    /// A sink whose range checks use `clock` as the current time.
    #[must_use]
    pub fn with_clock(clock: fn() -> SystemTime) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Collector::with_cap(MAX_LIMIT_OBSERVATIONS))),
            clock,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Collector> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts keeping observations.
    pub fn bind(&self) {
        self.lock().bind();
    }

    /// Keeps `signal` when it passes the wire range checks and is the newest for its window.
    /// Returns whether it was kept.
    pub fn observe(&self, signal: Signal) -> bool {
        let now = unix_ms((self.clock)());
        self.lock().observe(signal, now)
    }

    /// Records that the agent process exited. Later observations never block.
    pub fn mark_exit(&self) {
        self.lock().mark_exit();
    }

    /// Clears the exit mark before the agent process starts, so its observations can block.
    ///
    /// The runner calls it before every launch, the relaunch after a login refresh included
    /// (ADR-0123). The finish step never relaunches the agent. Observations kept earlier keep their own mark.
    pub fn reopen(&self) {
        self.lock().reopen();
    }

    /// Drops every kept `auth_failed` observation. The runner calls it after a mid-job login
    /// refresh (ADR-0123), so the 401 that was repaired never marks the login.
    pub fn forget_auth_failed(&self) {
        self.lock().forget_auth_failed();
    }

    /// True when a kept blocking observation came before agent exit: `exhausted`, or `disabled`
    /// for any reason but `auth_failed`.
    #[must_use]
    pub fn blocked(&self) -> bool {
        self.lock().blocked()
    }

    /// Takes every kept observation in wire form.
    #[must_use]
    pub fn drain(&self) -> Drained {
        self.lock().drain()
    }
}

pub mod claude;

#[cfg(test)]
mod tests;
