//! Limits of the Box shell (ADR-0090).

use std::time::Duration;

/// A shell session with no traffic in either direction for this long is ended.
pub const SHELL_IDLE_LIMIT: Duration = Duration::from_mins(15);

/// Longest data payload of one shell frame, in bytes. The server and fleetd both refuse a larger
/// frame.
pub const SHELL_FRAME_MAX: usize = 16 * 1024;

/// A shell session ends after this long, active or not.
pub const SHELL_HARD_LIMIT: Duration = Duration::from_hours(2);

/// Longest derived credential frame of the login fan-out, in bytes (ADR-0121). The server, fleetd
/// and the CLI all refuse a larger frame, and it is below [`SHELL_FRAME_MAX`] so one data frame
/// carries it.
pub const DERIVED_CREDENTIAL_MAX: usize = 4 * 1024;
