//! Limit observation bounds and enums a Login Job reports (ADR-0116, ADR-0118).

use std::fmt;
use std::time::Duration;

/// Most limit-hit requeues one Login Job gets before it fails with `credential limits exhausted`.
pub const MAX_CREDENTIAL_REQUEUES: u32 = 3;

/// Longest a Login Job waits after a limit hit.
pub const MAX_EXHAUSTED_WAIT: Duration = Duration::from_hours(24);

/// Most limit observations one `ReportJob` carries. Shared by server and fleetd.
pub const MAX_LIMIT_OBSERVATIONS: usize = 32;

/// Furthest past the server receive time a limit observation's `reset_at` may lie.
pub const MAX_RESET_AHEAD: Duration = Duration::from_hours(35 * 24);

/// Highest limit utilization, in basis points.
pub const MAX_UTILIZATION_BP: u32 = 10_000;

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
