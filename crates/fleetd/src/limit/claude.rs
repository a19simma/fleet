//! Claude Code subscription limit signals on the agent's stream-json stdout (ADR-0086, kept by ADR-0118).
//!
//! Field names and enums are read from the `rate_limit_event` and `result` schemas inside the
//! Claude Code binary of [`MODELED_VERSION`], the version `deploy/template/box/mise.toml` pins:
//!
//! - `rate_limit_event.rate_limit_info.status` is one of `allowed`, `allowed_warning`,
//!   `rejected`.
//! - `rate_limit_info.resetsAt` is an integer of Unix seconds; the CLI multiplies it by 1000.
//! - `rate_limit_info.rateLimitType` is one of `five_hour`, `seven_day`, `seven_day_opus`,
//!   `seven_day_sonnet`, `seven_day_overage_included`, `overage`.
//! - `rate_limit_info.utilization` is the used fraction of the window, above 1 when usage runs
//!   past the cap.
//! - `result.api_error_status` is an integer HTTP status or null; `result.result` holds the
//!   error text when `is_error` is true.
//! - The limit text starts with `You've hit your ` and names the limit.
//!
//! Inferred, not part of the design: that a `rejected` status means the subscription's usage
//! limit and not a transient rate limit, that the limit text reaches stdout inside an error
//! `result` or as a bare line, and that `seven_day_overage_included` and `overage` have no
//! matching [`Window`]. These are not stated by Claude Code 2.1.289 and are unverified.
//!
//! Every line passes [`MAX_JSON_LINE_BYTES`], a strict JSON parse that refuses duplicate keys at
//! every level, and exact enum matches. Any failure drops the line. A reset further ahead than
//! the window's own length from the observation is cut to that length, so a forged `resetsAt`
//! cannot hold a Credential past its window: [`FIVE_HOUR_CAP`] for `five_hour`, `overage` and a
//! missing type, [`SEVEN_DAY_CAP`] for the `seven_day` windows.

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use fleet_core::limit::{LimitReason, LimitSource, LimitStatus, MAX_UTILIZATION_BP, Window};
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

use super::{MAX_JSON_LINE_BYTES, Signal, parse_u64, status_signal};

/// The Claude Code version the field shapes below were read from.
pub const MODELED_VERSION: &str = "2.1.289";

/// The start of the CLI text that reports a used-up subscription limit.
pub const LIMIT_TEXT_PREFIX: &str = "You've hit your ";

/// Most bytes between [`LIMIT_TEXT_PREFIX`] and `limit` in the limit text.
pub const MAX_LIMIT_QUALIFIER_BYTES: usize = 32;

/// Furthest reset after the observation for the five-hour and [`Window::Unknown`] windows.
pub const FIVE_HOUR_CAP: Duration = Duration::from_hours(5);

/// Furthest reset after the observation for the seven-day windows.
pub const SEVEN_DAY_CAP: Duration = Duration::from_hours(7 * 24);

/// Parses one stdout line of a Claude Code run into a limit signal observed at `now_ms`.
///
/// A `rate_limit_event` maps its status, window, reset and utilization. A `result` with an
/// `api_error_status` maps through [`status_signal`], so 529 and other 5xx give nothing and
/// 401 or 403 give `disabled` with `auth_failed`, which never blocks the run. An
/// error `result` or a bare line carrying the limit text is `exhausted` with `usage_limit` and
/// no reset. Every other line gives `None`.
#[must_use]
pub fn parse_line(line: &[u8], now_ms: u64) -> Option<Signal> {
    if line.len() > MAX_JSON_LINE_BYTES {
        return None;
    }
    let text = std::str::from_utf8(line).ok()?;
    if !text.starts_with('{') {
        return limit_text(text).then(|| exhausted_text(now_ms));
    }
    let Strict(value) = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    match object.get("type")?.as_str()? {
        "rate_limit_event" => rate_limit_event(object.get("rate_limit_info")?, now_ms),
        "result" => result(object, now_ms),
        _ => None,
    }
}

fn rate_limit_event(info: &Value, now_ms: u64) -> Option<Signal> {
    let info = info.as_object()?;
    let (status, reason) = match info.get("status")?.as_str()? {
        "allowed" => (LimitStatus::Ok, LimitReason::None),
        "allowed_warning" => (LimitStatus::Warning, LimitReason::None),
        "rejected" => (LimitStatus::Exhausted, LimitReason::UsageLimit),
        _ => return None,
    };
    let window = match info.get("rateLimitType") {
        None => Window::Unknown,
        Some(value) => match value.as_str()? {
            "five_hour" => Window::FiveHour,
            "seven_day" => Window::SevenDay,
            "seven_day_opus" => Window::SevenDayOpus,
            "seven_day_sonnet" => Window::SevenDaySonnet,
            "seven_day_overage_included" | "overage" => Window::Unknown,
            _ => return None,
        },
    };
    let reset_at_ms = match info.get("resetsAt") {
        None => None,
        Some(value) => Some(
            integer(value)?
                .checked_mul(1_000)?
                .min(reset_cap(window, now_ms)),
        ),
    };
    let utilization_bp = match info.get("utilization") {
        None => None,
        Some(value) => Some(basis_points(value.as_number()?)?),
    };
    Some(Signal {
        window,
        status,
        remaining: None,
        limit: None,
        utilization_bp,
        reset_at_ms,
        observed_at_ms: now_ms,
        source: LimitSource::CliEvent,
        reason,
    })
}

fn result(object: &Map<String, Value>, now_ms: u64) -> Option<Signal> {
    match object.get("api_error_status") {
        None | Some(Value::Null) => {}
        Some(value) => {
            let code = u16::try_from(integer(value)?).ok()?;
            let (status, reason) = status_signal(code)?;
            return Some(Signal {
                status,
                reason,
                ..exhausted_text(now_ms)
            });
        }
    }
    let failed = object.get("is_error")?.as_bool()?;
    let text = object.get("result")?.as_str()?;
    (failed && limit_text(text)).then(|| exhausted_text(now_ms))
}

fn reset_cap(window: Window, now_ms: u64) -> u64 {
    let cap = match window {
        Window::SevenDay | Window::SevenDayOpus | Window::SevenDaySonnet => SEVEN_DAY_CAP,
        _ => FIVE_HOUR_CAP,
    };
    now_ms.saturating_add(u64::try_from(cap.as_millis()).unwrap_or(u64::MAX))
}

fn integer(value: &Value) -> Option<u64> {
    parse_u64(&value.as_number()?.to_string())
}

fn basis_points(number: &Number) -> Option<u32> {
    let fraction = number.as_f64().filter(|f| f.is_finite() && *f >= 0.0)?;
    let cap = f64::from(MAX_UTILIZATION_BP);
    let scaled = (fraction * cap).round().min(cap);
    (0..=MAX_UTILIZATION_BP).find(|bp| f64::from(*bp) >= scaled)
}

fn limit_text(text: &str) -> bool {
    let Some(rest) = text.strip_prefix(LIMIT_TEXT_PREFIX) else {
        return false;
    };
    let Some(at) = rest.find("limit") else {
        return false;
    };
    let (qualifier, tail) = rest.split_at(at);
    let after = tail.as_bytes().get("limit".len()).copied();
    qualifier.len() <= MAX_LIMIT_QUALIFIER_BYTES
        && qualifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b' ' || b == b'-' || b == b'\'')
        && (qualifier.is_empty() || qualifier.ends_with(' '))
        && after.is_none_or(|b| !b.is_ascii_alphanumeric())
}

const fn exhausted_text(now_ms: u64) -> Signal {
    Signal {
        window: Window::Unknown,
        status: LimitStatus::Exhausted,
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms: None,
        observed_at_ms: now_ms,
        source: LimitSource::CliEvent,
        reason: LimitReason::UsageLimit,
    }
}

pub(super) struct Strict(pub(super) Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(StrictVisitor).map(Strict)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON without duplicate keys")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom("number is not finite"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(Strict(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Value, A::Error> {
        let mut map = Map::new();
        let mut seen = BTreeSet::new();
        while let Some(key) = access.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(de::Error::custom("duplicate key"));
            }
            let Strict(value) = access.next_value()?;
            map.insert(key, value);
        }
        Ok(Value::Object(map))
    }
}

#[cfg(test)]
mod tests;
