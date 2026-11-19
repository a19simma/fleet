//! `fleet credential add`, `pools`, `enable` and `rm`: agent Credential pools (ADR-0086).
//!
//! A member is named by kind and label. The label is checked with [`CredentialLabel`] before
//! any request, and `enable` and `rm` resolve it to an id from `ListCredentialPools`. `add`
//! refuses a new label when the pool already holds [`MAX_POOL_SIZE`] members, before the put.
//! The server stays the authority and checks both again. No secret is ever printed.

use std::io::Write;

use clap::Subcommand;
use fleet_core::MAX_POOL_SIZE;
use fleet_core::credential::CredentialKind;
use fleet_core::pool::{CredentialLabel, LimitReason, LimitStatus, Window};
use fleet_proto::CredentialNotice;
use fleet_proto::pool::{core_reason, core_status, core_window};
use fleet_proto::v1::fleet_credential_pools_client::FleetCredentialPoolsClient;
use fleet_proto::v1::{
    CredentialInfo, CredentialPoolMember, CredentialWindowState, DeleteCredentialRequest,
    EnableCredentialRequest, ListCredentialPoolsReply, ListCredentialPoolsRequest,
    PutCredentialRequest,
};
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use zeroize::Zeroizing;

use super::credential::{CredentialsClient, put_host};
use super::{Bearer, CliError, Scrub};

/// A `FleetCredentialPools` client carrying the bearer token.
pub(crate) type PoolsClient = FleetCredentialPoolsClient<InterceptedService<Channel, Bearer>>;

const STATIC_SECRET: &str = "static_secret";
const NO_POOL: &str = "this kind has no pool; use fleet credential put";
const DEFAULT_LABEL: &str = "default";
const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
const DAY_MS: u64 = 24 * HOUR_MS;

/// Parses an agent kind. Forge kinds keep one Credential per host and have no pool.
///
/// # Errors
///
/// Returns [`CliError::Credential`] with [`CredentialNotice::Invalid`] for an unknown kind and
/// [`CliError::Usage`] for a forge kind.
pub(crate) fn parse_pool_kind(text: &str) -> Result<CredentialKind, CliError> {
    let kind = super::credential::parse_kind(text)?;
    if kind.is_agent() {
        Ok(kind)
    } else {
        Err(CliError::Usage(NO_POOL.into()))
    }
}

/// Parses a label with [`CredentialLabel`].
///
/// # Errors
///
/// Returns [`CliError::Usage`] with the fixed [`fleet_core::pool::LabelError`] text, which
/// never repeats the value.
pub(crate) fn parse_label(text: &str) -> Result<CredentialLabel, CliError> {
    CredentialLabel::new(text).map_err(|err| CliError::Usage(err.to_string()))
}

fn pool_full() -> String {
    format!("credential pool is full: {MAX_POOL_SIZE} of {MAX_POOL_SIZE}")
}

fn notice(status: &tonic::Status) -> CliError {
    CliError::Credential(CredentialNotice::for_status(status))
}

/// The label of `info`, or [`DEFAULT_LABEL`] when the reply carries none.
///
/// The server sets the label on every Credential; only a server older than the label field
/// leaves it out, and its one Credential per kind is the `default` member.
fn label_of(info: &CredentialInfo) -> &str {
    info.label.as_deref().unwrap_or(DEFAULT_LABEL)
}

fn members_of(reply: &ListCredentialPoolsReply, kind: CredentialKind) -> &[CredentialPoolMember] {
    reply
        .pools
        .iter()
        .find(|pool| pool.kind == kind.wire_name())
        .map_or(&[], |pool| pool.members.as_slice())
}

async fn fetch(pools: &mut PoolsClient) -> Result<ListCredentialPoolsReply, CliError> {
    Ok(pools
        .list_credential_pools(ListCredentialPoolsRequest {})
        .await
        .map_err(|s| notice(&s))?
        .into_inner())
}

async fn resolve(
    pools: &mut PoolsClient,
    kind: CredentialKind,
    label: &CredentialLabel,
) -> Result<u64, CliError> {
    let reply = fetch(pools).await?;
    members_of(&reply, kind)
        .iter()
        .filter_map(|m| m.credential.as_ref())
        .find(|info| label_of(info) == label.as_str())
        .map(|info| info.id)
        .ok_or(CliError::Credential(CredentialNotice::NotFound))
}

/// One `fleet credential add` request, validated at the argument boundary.
pub(crate) struct Add {
    /// Agent kind of the pool.
    pub(crate) kind: CredentialKind,
    /// Member label; an existing label is replaced.
    pub(crate) label: CredentialLabel,
    /// Priority, lower first. `None` lets the server keep or default it.
    pub(crate) priority: Option<u32>,
}

/// Adds or replaces the member `add.label` of the `add.kind` pool and prints its row.
///
/// A new label in a pool already at [`MAX_POOL_SIZE`] is refused before the put.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for a full pool, [`CliError::Credential`] for any server
/// refusal and [`CliError::Io`] when writing fails.
pub(crate) async fn add(
    pools: &mut PoolsClient,
    credentials: &mut CredentialsClient,
    scrub: &Scrub,
    add: Add,
    mut value: Zeroizing<String>,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = fetch(pools).await?;
    let members = members_of(&reply, add.kind);
    let replaces = members
        .iter()
        .filter_map(|m| m.credential.as_ref())
        .any(|info| label_of(info) == add.label.as_str());
    if !replaces && members.len() >= MAX_POOL_SIZE {
        return Err(CliError::Usage(pool_full()));
    }
    let host = put_host(add.kind, None)?;
    let info = credentials
        .put_credential(PutCredentialRequest {
            kind: add.kind.wire_name().to_owned(),
            shape: STATIC_SECRET.to_owned(),
            value: std::mem::take(&mut *value),
            expires_at_ms: None,
            host: host.as_str().to_owned(),
            label: Some(add.label.as_str().to_owned()),
            priority: add.priority,
        })
        .await
        .map_err(|s| notice(&s))?
        .into_inner();
    writeln!(
        out,
        "{}\t{}\t{}\t{}\t{}",
        info.id,
        scrub.ident(&info.kind),
        scrub.ident(label_of(&info)),
        info.priority
            .map_or_else(|| "-".to_owned(), |p| p.to_string()),
        scrub.ident(&info.fingerprint),
    )?;
    Ok(())
}

/// Clears `disabled` on the member `label` of the `kind` pool and prints its row.
///
/// # Errors
///
/// Returns [`CliError::Credential`] with [`CredentialNotice::NotFound`] for an unknown label,
/// any other server refusal as a notice, and [`CliError::Io`] when writing fails.
pub(crate) async fn enable(
    pools: &mut PoolsClient,
    scrub: &Scrub,
    kind: CredentialKind,
    label: &CredentialLabel,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let id = resolve(pools, kind, label).await?;
    let reply = pools
        .enable_credential(EnableCredentialRequest { id })
        .await
        .map_err(|s| notice(&s))?
        .into_inner();
    if let Some(member) = &reply.member {
        let now = server_now(std::slice::from_ref(member));
        write_member(out, scrub, member, now, false)?;
    }
    Ok(())
}

/// Deletes the member `label` of the `kind` pool.
///
/// # Errors
///
/// Returns [`CliError::Credential`] with [`CredentialNotice::NotFound`] for an unknown label,
/// any other server refusal as a notice, and [`CliError::Io`] when writing fails.
pub(crate) async fn remove(
    pools: &mut PoolsClient,
    credentials: &mut CredentialsClient,
    kind: CredentialKind,
    label: &CredentialLabel,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let id = resolve(pools, kind, label).await?;
    credentials
        .delete_credential(DeleteCredentialRequest {
            id,
            host: String::new(),
        })
        .await
        .map_err(|s| notice(&s))?;
    writeln!(out, "{}", CredentialNotice::Deleted.text())?;
    Ok(())
}

/// Prints every pool: a heading with the member count, one row per member, one row per window.
///
/// Reset times are shown against the server clock, taken as the newest `observed_at_ms +
/// age_ms` in the reply, so the local clock never skews them.
///
/// # Errors
///
/// Returns [`CliError::Credential`] for any server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn list(
    pools: &mut PoolsClient,
    scrub: &Scrub,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = fetch(pools).await?;
    let all: Vec<CredentialPoolMember> = reply
        .pools
        .iter()
        .flat_map(|p| p.members.iter().cloned())
        .collect();
    render(out, scrub, &reply, server_now(&all))
}

/// The server clock in ms: the newest `observed_at_ms + age_ms` across every window.
///
/// Returns 0 when no member has a window. [`render`] reads the clock only per window, so
/// that 0 is never used.
fn server_now(members: &[CredentialPoolMember]) -> u64 {
    members
        .iter()
        .flat_map(|m| m.windows.iter())
        .map(|w| w.observed_at_ms.saturating_add(w.age_ms))
        .max()
        .unwrap_or(0)
}

/// Writes `reply` as text, with reset countdowns measured from `now_ms`.
///
/// # Errors
///
/// Returns [`CliError::Io`] when writing fails.
pub(crate) fn render(
    out: &mut impl Write,
    scrub: &Scrub,
    reply: &ListCredentialPoolsReply,
    now_ms: u64,
) -> Result<(), CliError> {
    for pool in &reply.pools {
        let count = pool.members.len();
        let full = if count >= MAX_POOL_SIZE { ", full" } else { "" };
        writeln!(
            out,
            "{}\t{count} of {MAX_POOL_SIZE}{full}",
            scrub.ident(&pool.kind)
        )?;
        for member in &pool.members {
            write_member(out, scrub, member, now_ms, true)?;
        }
    }
    Ok(())
}

fn write_member(
    out: &mut impl Write,
    scrub: &Scrub,
    member: &CredentialPoolMember,
    now_ms: u64,
    windows: bool,
) -> Result<(), CliError> {
    let (label, priority, fingerprint) = member.credential.as_ref().map_or_else(
        || ("-".to_owned(), "-".to_owned(), "-".to_owned()),
        |info| {
            (
                scrub.ident(label_of(info)),
                info.priority
                    .map_or_else(|| "-".to_owned(), |p| p.to_string()),
                scrub.ident(&info.fingerprint),
            )
        },
    );
    let observed = member.windows.iter().map(|w| w.age_ms).min().map_or_else(
        || "never observed".to_owned(),
        |age| format!("{} ago", duration(age)),
    );
    let status = member
        .windows
        .iter()
        .map(|w| rank(effective(w, now_ms)))
        .max()
        .map_or("No data", status_text);
    writeln!(
        out,
        "\t{label}\t{priority}\t{status}\t{fingerprint}\t{observed}"
    )?;
    if windows {
        for w in &member.windows {
            writeln!(
                out,
                "\t\t{}\t{}\t{}\t{}\t{}",
                core_window(w.window).map_or("Other", window_text),
                status_text(rank(effective(w, now_ms))),
                remaining(w),
                reset(w, now_ms),
                core_reason(w.reason).map_or("-", reason_text),
            )?;
        }
    }
    Ok(())
}

fn effective(w: &CredentialWindowState, now_ms: u64) -> Option<LimitStatus> {
    match core_status(w.status).ok()? {
        LimitStatus::Exhausted if w.reset_at_ms.is_some_and(|at| at <= now_ms) => {
            Some(LimitStatus::Ok)
        }
        status => Some(status),
    }
}

const fn rank(status: Option<LimitStatus>) -> u8 {
    match status {
        None => 0,
        Some(LimitStatus::Ok) => 1,
        Some(LimitStatus::Warning) => 2,
        Some(LimitStatus::Exhausted) => 3,
        Some(LimitStatus::Disabled) => 4,
    }
}

const fn status_text(rank: u8) -> &'static str {
    match rank {
        0 => "Unknown",
        1 => "OK",
        2 => "Near limit",
        3 => "Exhausted",
        _ => "Disabled",
    }
}

fn remaining(w: &CredentialWindowState) -> String {
    match (w.remaining, w.utilization_bp) {
        (Some(left), _) => format!("{left} left"),
        (None, Some(bp)) => format!("{}% used", bp / 100),
        (None, None) => "-".to_owned(),
    }
}

fn reset(w: &CredentialWindowState, now_ms: u64) -> String {
    match w.reset_at_ms {
        None => "no reset".to_owned(),
        Some(at) if at > now_ms => format!("in {}", duration(at - now_ms)),
        Some(at) => format!("reset {} ago", duration(now_ms - at)),
    }
}

/// Formats a span as the pool page does: "under 1m", "Xm", "Xh Ym" or "Xd Yh".
pub(crate) fn duration(ms: u64) -> String {
    if ms < MINUTE_MS {
        "under 1m".to_owned()
    } else if ms < HOUR_MS {
        format!("{}m", ms / MINUTE_MS)
    } else if ms < DAY_MS {
        format!("{}h {}m", ms / HOUR_MS, ms % HOUR_MS / MINUTE_MS)
    } else {
        format!("{}d {}h", ms / DAY_MS, ms % DAY_MS / HOUR_MS)
    }
}

const fn window_text(window: Window) -> &'static str {
    match window {
        Window::FiveHour => "5-hour",
        Window::SevenDay => "Weekly",
        Window::SevenDayOpus => "Weekly Opus",
        Window::SevenDaySonnet => "Weekly Sonnet",
        Window::Requests => "Requests",
        Window::Tokens => "Tokens",
        Window::InputTokens => "Input tokens",
        Window::OutputTokens => "Output tokens",
        Window::Primary => "Primary",
        Window::Secondary => "Secondary",
        Window::Balance => "Balance",
        Window::Unknown => "Other",
    }
}

const fn reason_text(reason: LimitReason) -> &'static str {
    match reason {
        LimitReason::RateLimited => "Rate limited",
        LimitReason::UsageLimit => "Usage limit reached",
        LimitReason::SpendLimit => "Spend limit reached",
        LimitReason::InsufficientQuota => "Out of quota",
        LimitReason::AuthFailed => "Provider refused the key",
        LimitReason::Cooldown => "Cooling down",
        LimitReason::None => "-",
    }
}

/// A `fleet credential` pool action.
#[derive(Debug, Subcommand)]
pub enum PoolAction {
    /// Add an agent credential to its kind's pool, or replace the one with the same label.
    /// The secret is read from stdin.
    Add {
        /// Agent credential kind, such as `claude_subscription_token`.
        #[arg(allow_hyphen_values = true)]
        kind: String,
        /// Member label, 1 to 64 bytes of printable ASCII.
        #[arg(long, allow_hyphen_values = true)]
        label: String,
        /// Priority, lower first. The server keeps or defaults it when absent.
        #[arg(long)]
        priority: Option<u32>,
    },
    /// List every pool with each member's status, remaining, reset and observation age.
    Pools,
    /// Clear `disabled` on a pool member.
    Enable {
        /// Agent credential kind.
        #[arg(allow_hyphen_values = true)]
        kind: String,
        /// Member label.
        #[arg(allow_hyphen_values = true)]
        label: String,
    },
    /// Remove a pool member.
    Rm {
        /// Agent credential kind.
        #[arg(allow_hyphen_values = true)]
        kind: String,
        /// Member label.
        #[arg(allow_hyphen_values = true)]
        label: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label_err(text: &str) -> Option<String> {
        match parse_label(text) {
            Err(CliError::Usage(msg)) => Some(msg),
            _ => None,
        }
    }

    #[test]
    fn a_hostile_label_is_refused_with_fixed_text() {
        let long = "a".repeat(65);
        let cases = [
            ("", "credential label is empty"),
            (long.as_str(), "credential label is longer than 64 bytes"),
            (
                " work",
                "credential label must not start or end with a space",
            ),
            (
                "work ",
                "credential label must not start or end with a space",
            ),
            (
                "wo\trk",
                "credential label contains a control or invisible character",
            ),
            (
                "work\r",
                "credential label contains a control or invisible character",
            ),
            (
                "work\n",
                "credential label contains a control or invisible character",
            ),
            (
                "work\r\nx",
                "credential label contains a control or invisible character",
            ),
            (
                "wo\u{85}rk",
                "credential label contains a control or invisible character",
            ),
            (
                "wo\u{2028}rk",
                "credential label contains a control or invisible character",
            ),
            ("wörk", "credential label must be printable ASCII"),
        ];
        for (text, want) in cases {
            assert_eq!(label_err(text).as_deref(), Some(want), "{text:?}");
        }
        for ok in ["work", "a/b", "a\\b", "my key 2", &"a".repeat(64)] {
            assert!(parse_label(ok).is_ok(), "{ok:?}");
        }
    }

    #[test]
    fn one_generated_char_per_invisible_class_is_refused() {
        use unicode_general_category::{GeneralCategory, get_general_category};
        let unprintable = "credential label contains a control or invisible character";
        let non_ascii = "credential label must be printable ASCII";
        let first = |want: &dyn Fn(char) -> bool| {
            (0..=u32::from(char::MAX))
                .filter_map(char::from_u32)
                .find(|&c| want(c))
        };
        let cat = |g: GeneralCategory| move |c: char| get_general_category(c) == g;
        let classes = [
            ("Cc", first(&cat(GeneralCategory::Control)), unprintable),
            ("Cf", first(&cat(GeneralCategory::Format)), unprintable),
            (
                "Zl",
                first(&cat(GeneralCategory::LineSeparator)),
                unprintable,
            ),
            (
                "Zp",
                first(&cat(GeneralCategory::ParagraphSeparator)),
                unprintable,
            ),
            (
                "Zs non-ASCII",
                first(&|c: char| {
                    !c.is_ascii() && get_general_category(c) == GeneralCategory::SpaceSeparator
                }),
                non_ascii,
            ),
            (
                "noncharacter",
                first(&|c: char| (0xFDD0..=0xFDEF).contains(&u32::from(c))),
                non_ascii,
            ),
        ];
        for (class, c, want) in classes {
            let Some(c) = c else {
                panic!("{class} generated no characters");
            };
            assert_eq!(
                label_err(&format!("wo{c}rk")).as_deref(),
                Some(want),
                "{class}"
            );
        }
    }

    #[test]
    fn durations_follow_the_page_buckets() {
        let cases = [
            (0, "under 1m"),
            (MINUTE_MS - 1, "under 1m"),
            (MINUTE_MS, "1m"),
            (HOUR_MS - 1, "59m"),
            (HOUR_MS, "1h 0m"),
            (2 * HOUR_MS + 14 * MINUTE_MS, "2h 14m"),
            (DAY_MS - 1, "23h 59m"),
            (DAY_MS, "1d 0h"),
            (2 * DAY_MS + 3 * HOUR_MS, "2d 3h"),
        ];
        for (ms, want) in cases {
            assert_eq!(duration(ms), want, "{ms}");
        }
    }

    fn state(status: LimitStatus, reset_at_ms: Option<u64>) -> CredentialWindowState {
        CredentialWindowState {
            status: fleet_proto::pool::wire_status(status).into(),
            reset_at_ms,
            ..CredentialWindowState::default()
        }
    }

    #[test]
    fn reset_reads_against_the_injected_clock() {
        let now = 10 * HOUR_MS;
        assert_eq!(reset(&state(LimitStatus::Ok, None), now), "no reset");
        assert_eq!(
            reset(&state(LimitStatus::Ok, Some(now + 5 * MINUTE_MS)), now),
            "in 5m"
        );
        assert_eq!(
            reset(&state(LimitStatus::Ok, Some(now)), now),
            "reset under 1m ago"
        );
        assert_eq!(
            reset(&state(LimitStatus::Ok, Some(now - HOUR_MS)), now),
            "reset 1h 0m ago"
        );
    }

    #[test]
    fn an_exhausted_window_reads_ok_once_its_reset_is_reached() {
        let now = HOUR_MS;
        let cases = [
            (state(LimitStatus::Exhausted, Some(now + 1)), "Exhausted"),
            (state(LimitStatus::Exhausted, Some(now)), "OK"),
            (state(LimitStatus::Exhausted, None), "Exhausted"),
            (state(LimitStatus::Disabled, Some(now - 1)), "Disabled"),
            (state(LimitStatus::Warning, None), "Near limit"),
            (CredentialWindowState::default(), "Unknown"),
        ];
        for (w, want) in cases {
            assert_eq!(status_text(rank(effective(&w, now))), want, "{w:?}");
        }
    }

    #[test]
    fn remaining_prefers_the_count_then_utilization() {
        let mut w = CredentialWindowState {
            utilization_bp: Some(4150),
            ..CredentialWindowState::default()
        };
        assert_eq!(remaining(&w), "41% used");
        w.remaining = Some(3);
        assert_eq!(remaining(&w), "3 left");
        assert_eq!(remaining(&CredentialWindowState::default()), "-");
    }

    #[test]
    fn the_server_clock_is_the_newest_observation_plus_its_age() {
        let w = |observed_at_ms, age_ms| CredentialWindowState {
            observed_at_ms,
            age_ms,
            ..CredentialWindowState::default()
        };
        let members = [
            CredentialPoolMember {
                credential: None,
                windows: vec![w(100, 50), w(10, 400)],
            },
            CredentialPoolMember::default(),
        ];
        assert_eq!(server_now(&members), 410);
        assert_eq!(server_now(&[]), 0);
    }
}
