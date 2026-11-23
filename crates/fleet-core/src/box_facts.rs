//! Limits of a box facts snapshot (ADR-0110), shared by the fleetd collector that stays inside
//! them and the server that refuses a report outside them.

/// Longest text field of a snapshot, in bytes.
pub const MAX_FACT_TEXT: usize = 256;

/// Most tools one snapshot lists.
pub const MAX_FACT_TOOLS: usize = 32;

/// Largest encoded snapshot the server accepts, in bytes.
pub const MAX_FACTS_BYTES: usize = 16 * 1024;

/// Whether `text` fits [`MAX_FACT_TEXT`] and holds no control character.
#[must_use]
pub fn fact_text_ok(text: &str) -> bool {
    text.len() <= MAX_FACT_TEXT && !text.chars().any(char::is_control)
}

/// Cuts `text` to its first line, drops control characters and keeps at most [`MAX_FACT_TEXT`]
/// bytes on a character boundary.
#[must_use]
pub fn clean_fact_text(text: &str) -> String {
    let mut out = String::new();
    for ch in text.lines().next().unwrap_or_default().chars() {
        if ch.is_control() {
            continue;
        }
        if out.len() + ch.len_utf8() > MAX_FACT_TEXT {
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_text_keeps_the_first_line_and_the_cap() {
        assert_eq!(clean_fact_text("cargo 1.90\nsecond"), "cargo 1.90");
        assert_eq!(clean_fact_text("a\u{1b}b"), "ab");
        let long = "é".repeat(MAX_FACT_TEXT);
        let cut = clean_fact_text(&long);
        assert!(cut.len() <= MAX_FACT_TEXT);
        assert!(fact_text_ok(&cut));
    }

    #[test]
    fn a_control_character_or_long_text_is_not_ok() {
        assert!(!fact_text_ok("a\nb"));
        assert!(!fact_text_ok(&"x".repeat(MAX_FACT_TEXT + 1)));
        assert!(fact_text_ok(""));
    }
}
