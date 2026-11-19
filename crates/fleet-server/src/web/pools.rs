//! The pool view of the credentials page (ADR-0086, `docs/design/credential-pools.md`).
//!
//! [`sections`] turns a `ListCredentialPools` reply into one [`Section`] per agent kind, with
//! every string the page shows computed here: statuses, window values, countdowns and ages.
//! Times are relative to the store clock that produced the reply (`observed_at_ms + age_ms`),
//! never the browser clock. No string holds a secret, and every fixed text is a `match` arm.

use std::fmt::Write as _;

use fleet_core::credential::CredentialKind;
use fleet_core::pool::{LimitReason, LimitStatus, MAX_POOL_SIZE, Window};
use fleet_core::stamp::utc_stamp;
use fleet_proto::pool::{core_reason, core_status, core_window};
use fleet_proto::v1::{CredentialPoolMember, CredentialWindowState, ListCredentialPoolsReply};
use topcoat::{
    Result,
    view::{View, component, view},
};

const HOUR_MS: i64 = 3_600_000;

/// A member or window status, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum State {
    Disabled,
    Exhausted,
    Near,
    Ok,
    NoData,
}

impl State {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Disabled => "Disabled",
            Self::Exhausted => "Exhausted",
            Self::Near => "Near limit",
            Self::Ok => "OK",
            Self::NoData => "No data",
        }
    }

    const fn class(self) -> &'static str {
        match self {
            Self::Disabled => "status status-pool-disabled",
            Self::Exhausted => "status status-pool-exhausted",
            Self::Near => "status status-pool-near",
            Self::Ok => "status status-done",
            Self::NoData => "status status-inactive",
        }
    }

    pub(super) const fn usable(self) -> bool {
        !matches!(self, Self::Disabled | Self::Exhausted)
    }
}

/// The display name of an agent kind, `None` for a forge kind.
pub(super) const fn display_name(kind: CredentialKind) -> Option<&'static str> {
    match kind {
        CredentialKind::ClaudeSubscriptionToken => Some("Claude subscription"),
        CredentialKind::AnthropicApiKey => Some("Anthropic API key"),
        CredentialKind::CodexApiKey => Some("Codex API key"),
        CredentialKind::KimiMembershipKey => Some("Kimi membership key"),
        CredentialKind::KimiPlatformKey => Some("Kimi platform key"),
        CredentialKind::GithubPat | CredentialKind::GithubApp | CredentialKind::ForgejoPat => None,
    }
}

/// The display name of an agent kind, the wire name of a forge kind.
pub(super) fn kind_name(kind: CredentialKind) -> &'static str {
    display_name(kind).unwrap_or_else(|| kind.wire_name())
}

const fn empty_text(kind: CredentialKind) -> &'static str {
    match kind {
        CredentialKind::ClaudeSubscriptionToken => "No Claude subscriptions. Add one below.",
        CredentialKind::AnthropicApiKey => "No Anthropic API keys. Add one below.",
        CredentialKind::CodexApiKey => "No Codex API keys. Add one below.",
        CredentialKind::KimiMembershipKey => "No Kimi membership keys. Add one below.",
        CredentialKind::KimiPlatformKey => "No Kimi platform keys. Add one below.",
        CredentialKind::GithubPat | CredentialKind::GithubApp | CredentialKind::ForgejoPat => "",
    }
}

const fn window_name(window: Window) -> &'static str {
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

const fn reason_text(reason: LimitReason) -> Option<&'static str> {
    match reason {
        LimitReason::RateLimited => Some("Rate limited"),
        LimitReason::UsageLimit => Some("Usage limit reached"),
        LimitReason::SpendLimit => Some("Spend limit reached"),
        LimitReason::InsufficientQuota => Some("Out of quota"),
        LimitReason::AuthFailed => Some("Provider refused the key"),
        LimitReason::Cooldown => Some("Cooling down"),
        LimitReason::None => None,
    }
}

/// A duration as the page prints it: `under 1m`, `Xm`, `Xh Ym` or `Xd Yh`.
pub(super) fn duration(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    if secs < 60 {
        "under 1m".to_owned()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h {}m", secs / 3600, secs % 3600 / 60)
    } else {
        format!("{}d {}h", secs / 86_400, secs % 86_400 / 3600)
    }
}

fn stamp(ms: i64) -> String {
    utc_stamp(u64::try_from(ms).unwrap_or_default())
}

fn iso(ms: i64) -> String {
    let stamp = stamp(ms);
    let mut parts = stamp.split(' ');
    let date = parts.next().unwrap_or_default();
    let time = parts.next().unwrap_or_default();
    format!("{date}T{time}Z")
}

fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A future reset: `datetime` value, relative text and the absolute time for screen readers.
pub(super) struct Reset {
    iso: String,
    relative: String,
    absolute: String,
}

impl Reset {
    fn at(reset_ms: i64, now_ms: i64) -> Self {
        Self {
            iso: iso(reset_ms),
            relative: format!("in {}", duration(reset_ms - now_ms)),
            absolute: format!(" (at {})", stamp(reset_ms)),
        }
    }
}

/// One window cell of a member row.
pub(super) struct Cell {
    state: Option<State>,
    value: String,
    value_sr: Option<&'static str>,
    reset: Option<Reset>,
    meta: Vec<String>,
}

impl Cell {
    const fn missing() -> Self {
        Self {
            state: None,
            value: String::new(),
            value_sr: None,
            reset: None,
            meta: Vec::new(),
        }
    }
}

fn value_of(w: &CredentialWindowState) -> (String, Option<&'static str>) {
    match (w.remaining, w.limit, w.utilization_bp) {
        (Some(left), Some(limit), _) => (
            format!("{} of {} left", grouped(left), grouped(limit)),
            None,
        ),
        (Some(left), None, _) => (format!("{} left", grouped(left)), None),
        (None, _, Some(bp)) => (format!("{}% used", (bp / 100).min(100)), None),
        (None, _, None) => ("\u{2013}".to_owned(), Some(" not reported")),
    }
}

fn window_state(w: &CredentialWindowState, now_ms: i64) -> Option<State> {
    Some(match core_status(w.status).ok()? {
        LimitStatus::Disabled => State::Disabled,
        LimitStatus::Exhausted if reset_ms(w).is_some_and(|at| at <= now_ms) => State::Ok,
        LimitStatus::Exhausted => State::Exhausted,
        LimitStatus::Warning => State::Near,
        LimitStatus::Ok => State::Ok,
    })
}

fn reset_ms(w: &CredentialWindowState) -> Option<i64> {
    w.reset_at_ms.and_then(|ms| i64::try_from(ms).ok())
}

fn age_ms(w: &CredentialWindowState) -> i64 {
    i64::try_from(w.age_ms).unwrap_or(i64::MAX)
}

fn cell(w: &CredentialWindowState, now_ms: i64, newest_age: i64) -> Cell {
    let Some(state) = window_state(w, now_ms) else {
        return Cell::missing();
    };
    let (mut value, mut value_sr) = value_of(w);
    let future = reset_ms(w).filter(|&at| at > now_ms);
    let mut meta = Vec::new();
    if state == State::Disabled {
        State::Disabled.label().clone_into(&mut value);
        value_sr = None;
    }
    if matches!(state, State::Disabled | State::Exhausted)
        && let Some(text) = core_reason(w.reason).ok().and_then(reason_text)
    {
        meta.push(text.to_owned());
    }
    if let Some(past) = reset_ms(w).filter(|&at| at <= now_ms)
        && core_status(w.status) == Ok(LimitStatus::Exhausted)
    {
        meta.push(format!("reset {} ago", duration(now_ms - past)));
    }
    if age_ms(w) > newest_age.saturating_add(HOUR_MS) {
        meta.push(format!("seen {} ago", duration(age_ms(w))));
    }
    Cell {
        state: Some(state),
        value,
        value_sr,
        reset: if state == State::Disabled {
            None
        } else {
            future.map(|at| Reset::at(at, now_ms))
        },
        meta,
    }
}

/// One member row.
pub(super) struct Member {
    pub(super) id: u64,
    pub(super) label: String,
    pub(super) fingerprint: String,
    pub(super) priority: u32,
    pub(super) state: State,
    cells: Vec<Cell>,
    observed: Option<(String, String)>,
    enable: bool,
    next_reset_ms: Option<i64>,
}

impl Member {
    fn remove_href(&self) -> String {
        format!("/credentials/remove?id={}", self.id)
    }
}

fn member(m: &CredentialPoolMember, windows: &[Window], now_ms: i64) -> Option<Member> {
    let info = m.credential.as_ref()?;
    let newest = m.windows.iter().min_by_key(|w| age_ms(w));
    let newest_age = newest.map_or(0, age_ms);
    let state = m
        .windows
        .iter()
        .filter_map(|w| window_state(w, now_ms))
        .min()
        .unwrap_or(State::NoData);
    let cells = windows
        .iter()
        .map(|&window| {
            m.windows
                .iter()
                .find(|w| core_window(w.window).ok() == Some(window))
                .map_or_else(Cell::missing, |w| cell(w, now_ms, newest_age))
        })
        .collect();
    let next_reset_ms = m
        .windows
        .iter()
        .filter(|w| window_state(w, now_ms) == Some(State::Exhausted))
        .filter_map(reset_ms)
        .filter(|&at| at > now_ms)
        .min();
    Some(Member {
        id: info.id,
        label: info.label.clone().unwrap_or_default(),
        fingerprint: info.fingerprint.clone(),
        priority: info.priority.unwrap_or_default(),
        state,
        cells,
        observed: newest.map(|w| {
            let observed = i64::try_from(w.observed_at_ms).unwrap_or_default();
            (iso(observed), format!("{} ago", duration(age_ms(w))))
        }),
        enable: m
            .windows
            .iter()
            .any(|w| core_status(w.status) == Ok(LimitStatus::Disabled)),
        next_reset_ms,
    })
}

/// One agent kind's pool, ready to render.
pub(super) struct Section {
    pub(super) kind: CredentialKind,
    pub(super) members: Vec<Member>,
    windows: Vec<Window>,
    now_ms: i64,
}

impl Section {
    pub(super) fn full(&self) -> bool {
        self.members.len() >= MAX_POOL_SIZE
    }

    fn usable(&self) -> usize {
        self.members.iter().filter(|m| m.state.usable()).count()
    }

    fn disabled(&self) -> usize {
        self.members
            .iter()
            .filter(|m| m.state == State::Disabled)
            .count()
    }

    fn next_reset_ms(&self) -> Option<i64> {
        self.members.iter().filter_map(|m| m.next_reset_ms).min()
    }

    fn anchor(&self) -> String {
        format!("pool-{}", self.kind.wire_name())
    }

    fn count(&self) -> String {
        if self.full() {
            format!("{MAX_POOL_SIZE} of {MAX_POOL_SIZE}, full")
        } else {
            format!("{} of {MAX_POOL_SIZE}", self.members.len())
        }
    }

    fn summary(&self) -> String {
        let mut out = format!("{} of {} usable", self.usable(), self.members.len());
        if let Some(at) = self.next_reset_ms() {
            let _ = write!(out, " \u{b7} next reset in {}", duration(at - self.now_ms));
        }
        out
    }

    /// The warning or error notice of a pool with no usable member, `(is_error, text)`.
    fn notice(&self) -> Option<(bool, String)> {
        if self.members.is_empty() || self.usable() > 0 {
            return None;
        }
        let disabled = self.disabled();
        if disabled == self.members.len() {
            return Some((
                true,
                "Every credential in this pool needs you. Jobs of this kind fail until you enable or replace one.".to_owned(),
            ));
        }
        let mut text = self.next_reset_ms().map_or_else(
            || "No usable credential. Jobs of this kind wait for a reset.".to_owned(),
            |at| {
                format!(
                    "No usable credential. Jobs of this kind wait until {}, in {}.",
                    stamp(at),
                    duration(at - self.now_ms)
                )
            },
        );
        match disabled {
            0 => {}
            1 => text.push_str(" 1 credential is disabled and needs you."),
            n => {
                let _ = write!(text, " {n} credentials are disabled and need you.");
            }
        }
        Some((false, text))
    }

    /// Whether `id` is the only usable member of this pool.
    pub(super) fn last_usable(&self, id: u64) -> bool {
        self.usable() == 1 && self.members.iter().any(|m| m.id == id && m.state.usable())
    }
}

fn now_of(reply: &ListCredentialPoolsReply) -> i64 {
    reply
        .pools
        .iter()
        .flat_map(|p| &p.members)
        .flat_map(|m| &m.windows)
        .map(|w| {
            i64::try_from(w.observed_at_ms)
                .unwrap_or_default()
                .saturating_add(age_ms(w))
        })
        .max()
        .unwrap_or_default()
}

/// One [`Section`] per agent kind in `CredentialKind::ALL` order, empty pools included.
pub(super) fn sections(reply: &ListCredentialPoolsReply) -> Vec<Section> {
    let now_ms = now_of(reply);
    CredentialKind::ALL
        .into_iter()
        .filter(|kind| kind.is_agent())
        .map(|kind| {
            let pool = reply.pools.iter().find(|p| p.kind == kind.wire_name());
            let raw = pool.map_or(&[][..], |p| p.members.as_slice());
            let windows: Vec<Window> = Window::ALL
                .iter()
                .copied()
                .filter(|&window| {
                    raw.iter()
                        .flat_map(|m| &m.windows)
                        .any(|w| core_window(w.window).ok() == Some(window))
                })
                .collect();
            let mut members: Vec<Member> = raw
                .iter()
                .filter_map(|m| member(m, &windows, now_ms))
                .collect();
            members.sort_by(|a, b| {
                (a.state, a.priority, &a.label).cmp(&(b.state, b.priority, &b.label))
            });
            Section {
                kind,
                members,
                windows,
                now_ms,
            }
        })
        .collect()
}

#[component]
async fn window_cell(cell: &Cell, header: &'static str) -> Result<impl View> {
    Ok(view! {
        <td class="pool-window text-small tnum" role="cell" data-label=(header)>
            <div>
            if let Some(state) = cell.state {
                <span class=(state.class())>(cell.value.as_str())</span>
                if let Some(sr) = cell.value_sr {
                    <span class="sr-only">(sr)</span>
                }
                if let Some(reset) = &cell.reset {
                    " \u{b7} "
                    <time datetime=(reset.iso.as_str())>(reset.relative.as_str())</time>
                    <span class="sr-only">(reset.absolute.as_str())</span>
                }
                for line in &cell.meta {
                    <span class="text-meta block">(line.as_str())</span>
                }
            } else {
                <span class="text-muted">"\u{2013}"</span>
                <span class="sr-only">" no observation"</span>
            }
            </div>
        </td>
    })
}

#[component]
async fn member_row(
    row: &Member,
    kind: CredentialKind,
    windows: &[Window],
    csrf: &str,
) -> Result<impl View> {
    Ok(view! {
        <tr role="row" data-state=(row.state.label())>
            <td role="cell" data-label="Status"><span class=(row.state.class())>(row.state.label())</span></td>
            <th class="pool-credential" scope="row" role="rowheader" data-label="Credential">
                <div>
                    <span class="block">(row.label.as_str())</span>
                    <span class="text-meta block break-all font-mono">(row.fingerprint.as_str())</span>
                </div>
            </th>
            <td class="num" role="cell" data-label="Priority">(row.priority.to_string())</td>
            if windows.is_empty() {
                <td class="text-small" role="cell" data-label="Limits">"No observations yet"</td>
            }
            for (cell, window) in row.cells.iter().zip(windows) {
                window_cell(cell: cell, header: window_name(*window))
            }
            <td class="text-meta tnum" role="cell" data-label="Observed">
                if let Some((iso, ago)) = &row.observed {
                    <time datetime=(iso.as_str())>(ago.as_str())</time>
                } else {
                    "never"
                }
            </td>
            <td class="pool-actions text-right" role="cell" data-label="Actions">
                if row.enable {
                    <form class="inline" method="post" action="/credentials/enable">
                        <input type="hidden" name="csrf" value=(csrf)>
                        <input type="hidden" name="id" value=(row.id.to_string())>
                        <input type="hidden" name="kind" value=(kind.wire_name())>
                        <button class="btn btn-xs btn-outline" type="submit">"Enable"<span class="sr-only">(format!(" {}", row.label))</span></button>
                    </form>
                }
                <a class="btn btn-xs btn-outline btn-error" href=(row.remove_href())>"Remove"<span class="sr-only">(format!(" {}", row.label))</span></a>
            </td>
        </tr>
    })
}

/// One agent kind: heading, page outcome, summary, pool notice and member table, or the empty
/// line. `outcome` is the page notice as `(class, text)`; CSS shows this copy only in the
/// section that holds the redirect's `#pool-<kind>` target, so it is visible where the page lands.
#[component]
pub(super) async fn pool_section(
    section: &Section,
    csrf: &str,
    outcome: Option<(&'static str, &'static str)>,
) -> Result<impl View> {
    let name = display_name(section.kind).unwrap_or_default();
    let anchor = section.anchor();
    let notice = section.notice();
    Ok(view! {
        <section class="mt-6">
            <div class="flex flex-wrap items-baseline gap-2 border-b border-base-300 pb-1">
                <h2 class="text-sm font-bold" id=(anchor.as_str())>(name)</h2>
                <span class="text-meta font-mono">(section.kind.wire_name())</span>
                if section.full() {
                    <span class="text-meta tnum ml-auto text-warning">(section.count())</span>
                } else {
                    <span class="text-meta tnum ml-auto">(section.count())</span>
                }
            </div>
            if let Some((class, text)) = outcome {
                <p role="status" class=(format!("{class} pool-notice mt-2"))>(text)</p>
            }
            if section.members.is_empty() {
                <p class="empty-state mt-2">(empty_text(section.kind))</p>
            } else {
                <p class="text-small mt-1 text-muted">(section.summary())</p>
                if let Some((error, text)) = &notice {
                    if *error {
                        <p class="notice notice-error mt-2 text-small">(text.as_str())</p>
                    } else {
                        <p class="notice notice-warning mt-2 text-small">(text.as_str())</p>
                    }
                }
                <div class="mt-2 overflow-x-auto">
                    <table class="table pool-table" role="table" aria-labelledby=(anchor.as_str())>
                        <thead role="rowgroup">
                            <tr role="row">
                                <th scope="col" role="columnheader">"Status"</th>
                                <th scope="col" role="columnheader">"Credential"</th>
                                <th class="num" scope="col" role="columnheader">"Priority"<span class="sr-only">", lower first"</span></th>
                                if section.windows.is_empty() {
                                    <th scope="col" role="columnheader">"Limits"</th>
                                }
                                for window in &section.windows {
                                    <th scope="col" role="columnheader">(window_name(*window))</th>
                                }
                                <th scope="col" role="columnheader">"Observed"</th>
                                <th class="text-right" scope="col" role="columnheader">"Actions"</th>
                            </tr>
                        </thead>
                        <tbody role="rowgroup">
                            for row in &section.members {
                                member_row(row: row, kind: section.kind, windows: section.windows.as_slice(), csrf: csrf)
                            }
                        </tbody>
                    </table>
                </div>
            }
        </section>
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_follow_the_spec_bands() {
        assert_eq!(duration(-5), "under 1m");
        assert_eq!(duration(59_999), "under 1m");
        assert_eq!(duration(60_000), "1m");
        assert_eq!(duration(HOUR_MS - 1), "59m");
        assert_eq!(duration(HOUR_MS), "1h 0m");
        assert_eq!(duration(134 * 60_000), "2h 14m");
        assert_eq!(duration(24 * HOUR_MS - 1), "23h 59m");
        assert_eq!(duration(26 * HOUR_MS), "1d 2h");
    }

    #[test]
    fn counts_group_by_thousands() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_200), "1,200");
        assert_eq!(grouped(1_234_567), "1,234,567");
    }

    #[test]
    fn the_datetime_attribute_is_utc_to_the_minute() {
        assert_eq!(iso(1_794_000_000_000), "2026-11-06T21:20Z");
    }

    #[test]
    fn utilization_is_floored_and_clamped() {
        let w = |bp| CredentialWindowState {
            utilization_bp: Some(bp),
            ..CredentialWindowState::default()
        };
        assert_eq!(value_of(&w(6_299)).0, "62% used");
        assert_eq!(value_of(&w(20_000)).0, "100% used");
    }

    #[test]
    fn states_sort_most_urgent_first_and_only_two_block_use() {
        let all = [
            State::Disabled,
            State::Exhausted,
            State::Near,
            State::Ok,
            State::NoData,
        ];
        let mut sorted = all;
        sorted.sort();
        assert_eq!(sorted, all);
        let usable: Vec<bool> = all.iter().map(|s| s.usable()).collect();
        assert_eq!(usable, [false, false, true, true, true]);
    }
}
