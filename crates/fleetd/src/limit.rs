//! Bounded primitives for provider limit signals and the per-attempt observation sink (ADR-0086).
//!
//! Provider parsers read raw input only through [`read_header_value`] and [`read_json_line`],
//! turn fields into numbers only through [`parse_u64`], [`parse_rfc3339_ms`] and
//! [`parse_go_duration`], and hand a [`Signal`] to a [`LimitSink`]. Every failure drops the
//! observation: nothing here returns provider text.
//!
//! The runner feeds each agent stdout line to [`claude`], the only parser a runtime path
//! calls. [`anthropic`], [`openai`] and [`kimi`] are built, not wired.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_core::credential::CredentialKind;
use fleet_core::pool::{
    LimitReason, LimitSource, LimitStatus, MAX_LIMIT_OBSERVATIONS, MAX_RESET_AHEAD,
    MAX_UTILIZATION_BP, Window,
};
use fleet_proto::pool::{wire_reason, wire_source, wire_status, wire_window};
use fleet_proto::v1::CredentialLimitObservation;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

/// Most bytes of one provider header value a parser reads.
pub const MAX_HEADER_VALUE_BYTES: usize = 256;

/// Most bytes of one JSON line a parser reads, newline excluded.
pub const MAX_JSON_LINE_BYTES: usize = 64 * 1024;

/// Most bytes [`read_json_line`] discards from the rest of an over-long line.
pub const MAX_SKIP_BYTES: usize = 16 * 1024 * 1024;

/// Most bytes [`parse_u64`] accepts: the digits of `u64::MAX`.
pub const MAX_INTEGER_BYTES: usize = 20;

/// Most bytes [`parse_rfc3339_ms`] accepts: nanosecond fraction and a numeric offset.
pub const MAX_RFC3339_BYTES: usize = 35;

/// Most bytes [`parse_go_duration`] accepts.
pub const MAX_DURATION_BYTES: usize = 64;

/// Why [`check_header_value`] dropped a header value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderDrop {
    /// More bytes than the cap.
    TooLong,
    /// A byte outside visible ASCII, space and tab, or a read error.
    Hostile,
}

/// Reads one header value of at most `cap` bytes from `reader`.
///
/// Leading and trailing spaces and tabs are trimmed. Any control byte or non-ASCII byte drops
/// the value.
///
/// # Errors
///
/// [`HeaderDrop::TooLong`] past `cap` bytes, [`HeaderDrop::Hostile`] otherwise.
pub fn check_header_value(reader: impl Read, cap: usize) -> Result<String, HeaderDrop> {
    let mut buf = Vec::new();
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    reader
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|_| HeaderDrop::Hostile)?;
    if buf.len() > cap {
        return Err(HeaderDrop::TooLong);
    }
    let ows = |byte: &u8| *byte == b' ' || *byte == b'\t';
    let start = buf.iter().position(|b| !ows(b)).unwrap_or(buf.len());
    let end = buf.iter().rposition(|b| !ows(b)).map_or(start, |i| i + 1);
    let value = buf.get(start..end).unwrap_or_default();
    if value
        .iter()
        .any(|&b| !(b == b' ' || b == b'\t' || (0x21..=0x7e).contains(&b)))
    {
        return Err(HeaderDrop::Hostile);
    }
    String::from_utf8(value.to_vec()).map_err(|_| HeaderDrop::Hostile)
}

/// [`check_header_value`] capped at [`MAX_HEADER_VALUE_BYTES`], `None` on any drop.
#[must_use]
pub fn read_header_value(reader: impl Read) -> Option<String> {
    check_header_value(reader, MAX_HEADER_VALUE_BYTES).ok()
}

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

fn digits(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    bytes.iter().try_fold(0_u32, |acc, &b| {
        acc.checked_mul(10)?.checked_add(u32::from(ascii_digit(b)?))
    })
}

const fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

const fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month as i64;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parses an RFC 3339 date-time into Unix milliseconds.
///
/// Grammar: `YYYY-MM-DDTHH:MM:SS[.fraction](Z|+HH:MM|-HH:MM)`, `T` and `Z` in either case. A
/// leap second, a time before 1970 and any other byte drop the value.
#[must_use]
pub fn parse_rfc3339_ms(text: &str) -> Option<u64> {
    let b = text.as_bytes();
    if b.len() > MAX_RFC3339_BYTES {
        return None;
    }
    let (head, rest) = b.split_at_checked(19)?;
    let [
        y1,
        y2,
        y3,
        y4,
        b'-',
        mo1,
        mo2,
        b'-',
        d1,
        d2,
        b'T' | b't',
        h1,
        h2,
        b':',
        mi1,
        mi2,
        b':',
        s1,
        s2,
    ] = <[u8; 19]>::try_from(head).ok()?
    else {
        return None;
    };
    let year = i64::from(digits(&[y1, y2, y3, y4])?);
    let month = digits(&[mo1, mo2])?;
    let day = digits(&[d1, d2])?;
    let hour = digits(&[h1, h2])?;
    let minute = digits(&[mi1, mi2])?;
    let second = digits(&[s1, s2])?;
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let (millis, zone) = match rest.split_first() {
        Some((b'.', tail)) => {
            let len = tail.iter().take_while(|c| c.is_ascii_digit()).count();
            if len == 0 || len > 9 {
                return None;
            }
            let (frac, zone) = tail.split_at_checked(len)?;
            let mut padded = [b'0'; 3];
            for (slot, digit) in padded.iter_mut().zip(frac) {
                *slot = *digit;
            }
            (digits(&padded)?, zone)
        }
        _ => (0, rest),
    };
    let offset_minutes: i64 = match *zone {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let oh = digits(&[h1, h2])?;
            let om = digits(&[m1, m2])?;
            if oh > 23 || om > 59 {
                return None;
            }
            let total = i64::from(oh * 60 + om);
            if sign == b'-' { -total } else { total }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    let seconds =
        days * 86_400 + i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second)
            - offset_minutes * 60;
    let seconds = u64::try_from(seconds).ok()?;
    seconds.checked_mul(1_000)?.checked_add(u64::from(millis))
}

/// Parses a Go `time.Duration` string such as `6m0s`, `1h30m` or `250ms`.
///
/// Units are `ns`, `us`, `ms`, `s`, `m` and `h`, ASCII only, each at most once and from the
/// largest to the smallest, as Go's `Duration.String` writes them. A sign, a repeated or
/// out-of-order unit, a value past `i64::MAX` nanoseconds and any other byte drop the value. A
/// bare `0` is zero.
#[must_use]
pub fn parse_go_duration(text: &str) -> Option<Duration> {
    let b = text.as_bytes();
    if b.is_empty() || b.len() > MAX_DURATION_BYTES {
        return None;
    }
    if b == b"0" {
        return Some(Duration::ZERO);
    }
    let max = u128::from(i64::MAX.unsigned_abs());
    let mut total: u128 = 0;
    let mut last_unit = u128::MAX;
    let mut rest = b;
    while !rest.is_empty() {
        let int_len = rest.iter().take_while(|c| c.is_ascii_digit()).count();
        let (int_part, tail) = rest.split_at_checked(int_len)?;
        let int = int_part.iter().try_fold(0_u128, |acc, &d| {
            let next = acc
                .checked_mul(10)?
                .checked_add(u128::from(ascii_digit(d)?))?;
            (next <= max).then_some(next)
        })?;
        let (frac_part, tail) = match tail.split_first() {
            Some((b'.', after)) => {
                let len = after.iter().take_while(|c| c.is_ascii_digit()).count();
                after.split_at_checked(len)?
            }
            _ => (&[][..], tail),
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return None;
        }
        let (frac, scale) = frac_part
            .iter()
            .take(18)
            .try_fold((0_u128, 1_u128), |(f, sc), &d| {
                Some((f * 10 + u128::from(ascii_digit(d)?), sc * 10))
            })?;
        let unit_len = tail
            .iter()
            .take_while(|c| **c != b'.' && !c.is_ascii_digit())
            .count();
        let (unit_part, tail) = tail.split_at_checked(unit_len)?;
        let unit: u128 = match unit_part {
            b"ns" => 1,
            b"us" => 1_000,
            b"ms" => 1_000_000,
            b"s" => 1_000_000_000,
            b"m" => 60_000_000_000,
            b"h" => 3_600_000_000_000,
            _ => return None,
        };
        if unit >= last_unit {
            return None;
        }
        last_unit = unit;
        total = total
            .checked_add(int.checked_mul(unit)?)?
            .checked_add(frac.checked_mul(unit)? / scale)?;
        if total > max {
            return None;
        }
        rest = tail;
    }
    Some(Duration::from_nanos(u64::try_from(total).ok()?))
}

/// What an HTTP status from a model API says about the Credential, if anything.
///
/// 429 is `exhausted` with `rate_limited`, 401 and 403 are `disabled` with `auth_failed`. 529,
/// every other 5xx and every other status say nothing about the Credential.
#[must_use]
pub const fn status_signal(code: u16) -> Option<(LimitStatus, LimitReason)> {
    match code {
        429 => Some((LimitStatus::Exhausted, LimitReason::RateLimited)),
        401 | 403 => Some((LimitStatus::Disabled, LimitReason::AuthFailed)),
        _ => None,
    }
}

fn header(headers: &[(&str, &[u8])], name: &str) -> Option<String> {
    let mut found = headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name));
    let (_, value) = found.next()?;
    if found.next().is_some() {
        return None;
    }
    check_header_value(*value, MAX_HEADER_VALUE_BYTES).ok()
}

const fn header_signal(
    window: Window,
    status: LimitStatus,
    reason: LimitReason,
    reset_at_ms: Option<u64>,
    now_ms: u64,
) -> Signal {
    Signal {
        window,
        status,
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms,
        observed_at_ms: now_ms,
        source: LimitSource::Header,
        reason,
    }
}

/// One parsed provider limit signal for the agent Credential, before range checks.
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

/// Observations of one Job attempt for the agent Credential kind, newest per window.
///
/// A non-blocking signal never replaces a blocking one held for the same window, so a later
/// `allowed` line cannot clear a limit seen in the same attempt. One entry per window keeps a drain under [`MAX_LIMIT_OBSERVATIONS`]; `cap` shrinks it in tests.
#[derive(Debug)]
pub(crate) struct Collector {
    kind: Option<CredentialKind>,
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
            kind: None,
            cap,
            exited: false,
            held: BTreeMap::new(),
        }
    }

    pub(crate) const fn bind(&mut self, kind: CredentialKind) {
        self.kind = Some(kind);
    }

    pub(crate) fn observe(&mut self, signal: Signal, now_ms: u64) -> bool {
        if self.kind.is_none() || self.cap == 0 || !signal.admissible(now_ms) {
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

    pub(crate) fn blocked(&self) -> bool {
        self.held
            .values()
            .any(|held| held.before_exit && held.signal.blocks())
    }

    pub(crate) fn drain(&mut self) -> Drained {
        let blocked = self.blocked();
        let Some(kind) = self.kind else {
            return Drained::default();
        };
        let limits = std::mem::take(&mut self.held)
            .into_values()
            .map(|held| wire(kind, &held.signal))
            .collect();
        Drained { limits, blocked }
    }
}

fn wire(kind: CredentialKind, signal: &Signal) -> CredentialLimitObservation {
    CredentialLimitObservation {
        kind: kind.wire_name().to_owned(),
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
/// The runner binds the kind of the model Credential it gave the agent, marks the agent exit,
/// and drains the sink into the terminal `ReportJob`. Parsers call [`LimitSink::observe`].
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

    /// Sets the Credential kind every observation is reported under.
    pub fn bind(&self, kind: CredentialKind) {
        self.lock().bind(kind);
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
    /// The runner calls it once per Job attempt, after setup and before launch. The finish
    /// step never relaunches the agent. Observations kept earlier keep their own mark.
    pub fn reopen(&self) {
        self.lock().reopen();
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

pub mod anthropic;
pub mod claude;
pub mod kimi;
pub mod openai;

#[cfg(test)]
mod tests;
