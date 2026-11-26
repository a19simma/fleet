//! Limits of the box guest log a fleetd ships and the server stores (ADR-0128), shared by the
//! shipper that stays inside them and the server that refuses a report outside them.

/// Most bytes of line text one report holds. One constant bounds the report on both sides.
pub const MAX_BOX_LOG_REPORT_BYTES: usize = 64 * 1024;

/// Longest line, in bytes.
pub const MAX_BOX_LOG_LINE_BYTES: usize = 2048;

/// Most lines one report holds.
pub const MAX_BOX_LOG_LINES: usize = 500;

/// Most lines of the tail attached to a failed job report.
pub const MAX_JOB_TAIL_LINES: usize = 100;

/// Seconds a box's unattached lines are kept: 7 days.
pub const BOX_LOG_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;

/// Bytes of unattached line text kept per box: 5 MiB.
pub const BOX_LOG_MAX_BYTES_PER_BOX: u64 = 5 * 1024 * 1024;

/// Lines a read returns when the request names no limit.
pub const DEFAULT_BOX_LOG_READ_LINES: u32 = 200;

/// Most lines a read returns.
pub const MAX_BOX_LOG_READ_LINES: u32 = 1000;

/// Replaces every control character, tab included, with a space.
///
/// A journal line may carry terminal escapes. The result holds no control character.
#[must_use]
pub fn clean_log_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_become_spaces() {
        assert_eq!(clean_log_line("a\u{1b}[31mb\tc\nd"), "a [31mb c d");
    }
}
