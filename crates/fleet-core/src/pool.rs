//! Credential pool bounds, limit-state enums and the Credential label (ADR-0086).

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use crate::text::is_hostile;

/// Most live Credentials one User holds per agent kind. Shared by server and CLI.
pub const MAX_POOL_SIZE: usize = 8;

/// Most limit-hit requeues one Job gets before it fails with `credential limits exhausted`.
pub const MAX_CREDENTIAL_REQUEUES: u32 = 3;

/// Longest a Job waits when every Credential in its pool is exhausted.
pub const MAX_EXHAUSTED_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

/// Cooldown after the first `exhausted` signal with no known reset. Doubles per consecutive hit.
pub const COOLDOWN_BASE: Duration = Duration::from_secs(15 * 60);

/// Upper bound of the doubling cooldown.
pub const COOLDOWN_CAP: Duration = Duration::from_secs(6 * 60 * 60);

/// Most limit observations one `ReportJob` carries. Shared by server and fleetd.
pub const MAX_LIMIT_OBSERVATIONS: usize = 32;

/// Furthest past the server receive time a limit observation's `reset_at` may lie.
pub const MAX_RESET_AHEAD: Duration = Duration::from_secs(35 * 24 * 60 * 60);

/// Highest limit utilization, in basis points.
pub const MAX_UTILIZATION_BP: u32 = 10_000;

/// Most bytes in a [`CredentialLabel`].
pub const MAX_LABEL_BYTES: usize = 64;

macro_rules! wire_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $wire:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$vmeta])* $variant,)+
        }

        impl $name {
            /// Every variant, in declaration order.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// Stable wire and database name.
            pub const fn wire_name(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire,)+
                }
            }

            /// Parses a wire name. Matching is exact and case-sensitive.
            pub fn from_wire_name(name: &str) -> Option<Self> {
                match name {
                    $($wire => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.wire_name())
            }
        }
    };
}

wire_enum! {
    /// A provider limit window.
    Window {
        /// Claude five-hour window.
        FiveHour => "five_hour",
        /// Claude seven-day window.
        SevenDay => "seven_day",
        /// Claude seven-day Opus window.
        SevenDayOpus => "seven_day_opus",
        /// Claude seven-day Sonnet window.
        SevenDaySonnet => "seven_day_sonnet",
        /// Request-count limit.
        Requests => "requests",
        /// Token limit.
        Tokens => "tokens",
        /// Input-token limit.
        InputTokens => "input_tokens",
        /// Output-token limit.
        OutputTokens => "output_tokens",
        /// Primary window of a provider with two.
        Primary => "primary",
        /// Secondary window of a provider with two.
        Secondary => "secondary",
        /// Prepaid balance.
        Balance => "balance",
        /// A signal with no known window.
        Unknown => "unknown",
    }
}

wire_enum! {
    /// State of one Credential in one window.
    LimitStatus {
        /// Headroom left.
        Ok => "ok",
        /// Close to the limit.
        Warning => "warning",
        /// No headroom until `reset_at`.
        Exhausted => "exhausted",
        /// Needs a human: ends only through enable or replace.
        Disabled => "disabled",
    }
}

wire_enum! {
    /// Where a limit observation came from.
    LimitSource {
        /// A provider response header.
        Header => "header",
        /// An agent CLI event.
        CliEvent => "cli_event",
        /// A provider error body.
        ErrorBody => "error_body",
        /// A probe request.
        Probe => "probe",
        /// A human action: enable or replace.
        Manual => "manual",
    }
}

wire_enum! {
    /// Why a limit state holds. Never provider text.
    LimitReason {
        /// Provider rate limit.
        RateLimited => "rate_limited",
        /// Subscription usage limit.
        UsageLimit => "usage_limit",
        /// Spend cap.
        SpendLimit => "spend_limit",
        /// Quota or balance at zero.
        InsufficientQuota => "insufficient_quota",
        /// 401 or 403 from the provider.
        AuthFailed => "auth_failed",
        /// Exhausted with no known reset; the server set a cooldown.
        Cooldown => "cooldown",
        /// No limit reason.
        None => "none",
    }
}

/// Why a string is not a [`CredentialLabel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LabelError {
    /// The label is empty.
    Empty,
    /// The label is longer than [`MAX_LABEL_BYTES`] bytes.
    TooLong,
    /// The label holds a control or invisible character.
    Unprintable,
    /// The label holds a character outside printable ASCII.
    NonAscii,
    /// The label starts or ends with a space.
    EdgeSpace,
}

impl fmt::Display for LabelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "credential label is empty",
            Self::TooLong => "credential label is longer than 64 bytes",
            Self::Unprintable => "credential label contains a control or invisible character",
            Self::NonAscii => "credential label must be printable ASCII",
            Self::EdgeSpace => "credential label must not start or end with a space",
        })
    }
}

impl std::error::Error for LabelError {}

/// A User-chosen Credential label: 1 to 64 bytes of printable ASCII, no leading or trailing
/// space.
///
/// ADR-0086 says "printable"; this type takes the stricter reading and refuses every
/// non-ASCII character, so two labels never differ only by a confusable.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CredentialLabel(String);

impl CredentialLabel {
    /// Validates and wraps a label.
    ///
    /// # Errors
    ///
    /// Returns the first [`LabelError`] in this order: empty, over 64 bytes, a control or
    /// invisible character, a non-ASCII character, a leading or trailing space.
    pub fn new(raw: &str) -> Result<Self, LabelError> {
        if raw.is_empty() {
            return Err(LabelError::Empty);
        }
        if raw.len() > MAX_LABEL_BYTES {
            return Err(LabelError::TooLong);
        }
        if raw.chars().any(is_hostile) {
            return Err(LabelError::Unprintable);
        }
        if !raw.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
            return Err(LabelError::NonAscii);
        }
        if raw.starts_with(' ') || raw.ends_with(' ') {
            return Err(LabelError::EdgeSpace);
        }
        Ok(Self(raw.to_owned()))
    }

    /// The label as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CredentialLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for CredentialLabel {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for CredentialLabel {
    type Err = LabelError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::new(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T: Copy + PartialEq + fmt::Debug + fmt::Display>(
        all: &[T],
        table: &[(T, &str)],
        wire: fn(T) -> &'static str,
        parse: fn(&str) -> Option<T>,
    ) {
        assert_eq!(all.len(), table.len());
        for (i, &(v, name)) in table.iter().enumerate() {
            assert_eq!(all.get(i), Some(&v));
            assert_eq!(wire(v), name);
            assert_eq!(v.to_string(), name);
            assert_eq!(parse(name), Some(v));
            assert_eq!(parse(&name.to_uppercase()), None);
            assert_eq!(parse(&format!("{name} ")), None);
        }
        assert_eq!(parse(""), None);
    }

    #[test]
    fn pool_constants_match_adr() {
        assert_eq!(MAX_POOL_SIZE, 8);
        assert_eq!(MAX_CREDENTIAL_REQUEUES, 3);
        assert_eq!(MAX_EXHAUSTED_WAIT, Duration::from_secs(86_400));
        assert_eq!(COOLDOWN_BASE, Duration::from_secs(900));
        assert_eq!(COOLDOWN_CAP, Duration::from_secs(21_600));
        assert_eq!(MAX_LABEL_BYTES, 64);
    }

    #[test]
    fn window_round_trips_every_variant() {
        round_trip(
            Window::ALL,
            &[
                (Window::FiveHour, "five_hour"),
                (Window::SevenDay, "seven_day"),
                (Window::SevenDayOpus, "seven_day_opus"),
                (Window::SevenDaySonnet, "seven_day_sonnet"),
                (Window::Requests, "requests"),
                (Window::Tokens, "tokens"),
                (Window::InputTokens, "input_tokens"),
                (Window::OutputTokens, "output_tokens"),
                (Window::Primary, "primary"),
                (Window::Secondary, "secondary"),
                (Window::Balance, "balance"),
                (Window::Unknown, "unknown"),
            ],
            Window::wire_name,
            Window::from_wire_name,
        );
    }

    #[test]
    fn limit_status_round_trips_every_variant() {
        round_trip(
            LimitStatus::ALL,
            &[
                (LimitStatus::Ok, "ok"),
                (LimitStatus::Warning, "warning"),
                (LimitStatus::Exhausted, "exhausted"),
                (LimitStatus::Disabled, "disabled"),
            ],
            LimitStatus::wire_name,
            LimitStatus::from_wire_name,
        );
    }

    #[test]
    fn limit_source_round_trips_every_variant() {
        round_trip(
            LimitSource::ALL,
            &[
                (LimitSource::Header, "header"),
                (LimitSource::CliEvent, "cli_event"),
                (LimitSource::ErrorBody, "error_body"),
                (LimitSource::Probe, "probe"),
                (LimitSource::Manual, "manual"),
            ],
            LimitSource::wire_name,
            LimitSource::from_wire_name,
        );
    }

    #[test]
    fn limit_reason_round_trips_every_variant() {
        round_trip(
            LimitReason::ALL,
            &[
                (LimitReason::RateLimited, "rate_limited"),
                (LimitReason::UsageLimit, "usage_limit"),
                (LimitReason::SpendLimit, "spend_limit"),
                (LimitReason::InsufficientQuota, "insufficient_quota"),
                (LimitReason::AuthFailed, "auth_failed"),
                (LimitReason::Cooldown, "cooldown"),
                (LimitReason::None, "none"),
            ],
            LimitReason::wire_name,
            LimitReason::from_wire_name,
        );
    }

    #[test]
    fn label_accepts_printable_ascii_up_to_cap() {
        for raw in [
            "default",
            "a",
            "work laptop",
            "~!@#$%^&*()_+{}|:<>?",
            &"x".repeat(64),
        ] {
            assert_eq!(
                CredentialLabel::new(raw).map(|l| l.as_str().to_owned()),
                Ok(raw.to_owned())
            );
        }
        assert_eq!(
            "p".parse::<CredentialLabel>().map(|l| l.to_string()),
            Ok("p".to_owned())
        );
    }

    #[test]
    fn label_refuses_hostile_input() {
        let two_byte_33 = "é".repeat(33);
        assert_eq!(two_byte_33.chars().count(), 33);
        assert_eq!(two_byte_33.len(), 66);
        let table: &[(&str, &str, LabelError)] = &[
            ("empty", "", LabelError::Empty),
            ("65 bytes", &"x".repeat(65), LabelError::TooLong),
            ("33 chars 66 bytes", &two_byte_33, LabelError::TooLong),
            ("CR", "a\rb", LabelError::Unprintable),
            ("LF", "a\nb", LabelError::Unprintable),
            ("CRLF", "a\r\nb", LabelError::Unprintable),
            ("NUL", "a\0b", LabelError::Unprintable),
            ("NEL", "a\u{85}b", LabelError::Unprintable),
            ("U+2028", "a\u{2028}b", LabelError::Unprintable),
            ("tab", "a\tb", LabelError::Unprintable),
            ("DEL", "a\u{7f}b", LabelError::Unprintable),
            ("leading space", " a", LabelError::EdgeSpace),
            ("trailing space", "a ", LabelError::EdgeSpace),
            ("only space", " ", LabelError::EdgeSpace),
            ("non-ASCII", "caf\u{e9}", LabelError::NonAscii),
            ("fullwidth", "\u{ff41}", LabelError::NonAscii),
        ];
        for &(case, raw, want) in table {
            assert_eq!(CredentialLabel::new(raw), Err(want), "{case}");
        }
    }

    fn is_noncharacter(cp: u32) -> bool {
        (0xFDD0..=0xFDEF).contains(&cp) || (cp & 0xFFFE) == 0xFFFE
    }

    fn invisible_classes() -> Vec<(&'static str, LabelError, Vec<char>)> {
        use unicode_general_category::{GeneralCategory, get_general_category};
        let pick = |want: &dyn Fn(char) -> bool| -> Vec<char> {
            (0..=u32::from(char::MAX))
                .filter_map(char::from_u32)
                .filter(|&c| want(c))
                .collect()
        };
        let cat = |g: GeneralCategory| move |c: char| get_general_category(c) == g;
        vec![
            (
                "Cc",
                LabelError::Unprintable,
                pick(&cat(GeneralCategory::Control)),
            ),
            (
                "Cf",
                LabelError::Unprintable,
                pick(&cat(GeneralCategory::Format)),
            ),
            (
                "Zl",
                LabelError::Unprintable,
                pick(&cat(GeneralCategory::LineSeparator)),
            ),
            (
                "Zp",
                LabelError::Unprintable,
                pick(&cat(GeneralCategory::ParagraphSeparator)),
            ),
            (
                "Zs non-ASCII",
                LabelError::NonAscii,
                pick(&|c: char| {
                    !c.is_ascii() && get_general_category(c) == GeneralCategory::SpaceSeparator
                }),
            ),
            (
                "noncharacter",
                LabelError::NonAscii,
                pick(&|c: char| is_noncharacter(u32::from(c))),
            ),
        ]
    }

    #[test]
    fn label_refuses_every_invisible_unicode_class_member() {
        let classes = invisible_classes();
        for (class, _, chars) in &classes {
            assert_ne!(chars.len(), 0, "{class} generated no characters");
        }
        let has = |class: &str, cp: u32| {
            classes
                .iter()
                .any(|(k, _, cs)| *k == class && cs.contains(&char::from_u32(cp).unwrap_or('a')))
        };
        assert!(has("Cc", 0) && has("Cc", 0x7F) && has("Cc", 0x9F));
        for cp in [
            0xAD, 0x200B, 0x200C, 0x200D, 0x2060, 0xFEFF, 0x202A, 0x202E, 0x2066, 0x2069,
        ] {
            assert!(has("Cf", cp), "U+{cp:04X}");
        }
        assert!(has("Zl", 0x2028) && has("Zp", 0x2029));
        assert!(has("Zs non-ASCII", 0xA0) && has("Zs non-ASCII", 0x3000));
        assert!(has("noncharacter", 0xFDD0) && has("noncharacter", 0x0010_FFFF));
        assert_eq!(
            classes
                .iter()
                .find(|(k, ..)| *k == "noncharacter")
                .map(|(.., cs)| cs.len()),
            Some(66)
        );
        for (class, want, chars) in &classes {
            for &c in chars {
                let n = c.len_utf8();
                let cp = u32::from(c);
                for raw in [
                    format!("a{c}b"),
                    format!("{c}"),
                    format!("{}{c}", "x".repeat(64 - n)),
                ] {
                    assert!(raw.chars().count() <= MAX_LABEL_BYTES);
                    assert_eq!(CredentialLabel::new(&raw), Err(*want), "{class} U+{cp:04X}");
                }
                let over = format!("{}{c}", "x".repeat(64 - n + 1));
                assert_eq!(over.len(), MAX_LABEL_BYTES + 1);
                assert!(n == 1 || over.chars().count() <= MAX_LABEL_BYTES);
                assert_eq!(
                    CredentialLabel::new(&over),
                    Err(LabelError::TooLong),
                    "{class} U+{cp:04X} over cap"
                );
            }
        }
    }

    #[test]
    fn label_accepts_every_printable_ascii_char() {
        for b in 0x21_u8..=0x7E {
            let raw = char::from(b).to_string();
            assert_eq!(
                CredentialLabel::new(&raw).map(|l| l.as_str().to_owned()),
                Ok(raw.clone()),
                "0x{b:02X}"
            );
        }
    }

    #[test]
    fn label_error_messages_are_fixed() {
        let table = [
            (LabelError::Empty, "credential label is empty"),
            (
                LabelError::TooLong,
                "credential label is longer than 64 bytes",
            ),
            (
                LabelError::Unprintable,
                "credential label contains a control or invisible character",
            ),
            (
                LabelError::NonAscii,
                "credential label must be printable ASCII",
            ),
            (
                LabelError::EdgeSpace,
                "credential label must not start or end with a space",
            ),
        ];
        for (err, msg) in table {
            assert_eq!(err.to_string(), msg);
        }
    }
}
