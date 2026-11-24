//! Job id case at the CLI boundary.
//!
//! Job ids are 26 character Crockford base32 ULIDs that the server stores and compares in
//! uppercase. The CLI shows them in lowercase and accepts either case, so input is uppercased
//! before any RPC and output is lowercased on display.

use std::convert::Infallible;

const ULID_LEN: usize = 26;

fn is_ulid(text: &str) -> bool {
    text.len() == ULID_LEN
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_alphabetic())
}

/// Clap value parser: the stored (uppercase) form of a job id typed in either case. Text that
/// is not ULID shaped passes through unchanged for the server to refuse.
///
/// # Errors
/// Never fails.
pub fn parse(input: &str) -> Result<String, Infallible> {
    Ok(if is_ulid(input) {
        input.to_ascii_uppercase()
    } else {
        input.to_owned()
    })
}

/// The display form of a stored job id: lowercase when ULID shaped, else unchanged.
#[must_use]
pub fn display(id: &str) -> String {
    if is_ulid(id) {
        id.to_ascii_lowercase()
    } else {
        id.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORED: &str = "01M87MW1X95M926MZH88JX80P0";
    const SHOWN: &str = "01m87mw1x95m926mzh88jx80p0";

    #[test]
    fn a_stored_id_displays_in_lowercase() {
        assert_eq!(display(STORED), SHOWN);
    }

    #[test]
    fn either_case_parses_to_the_stored_id() {
        assert_eq!(parse(SHOWN), Ok(STORED.to_owned()));
        assert_eq!(parse(STORED), Ok(STORED.to_owned()));
        assert_eq!(parse("01m87MW1x95M926mzh88JX80p0"), Ok(STORED.to_owned()));
    }

    #[test]
    fn text_that_is_not_an_id_is_left_alone() {
        assert_eq!(parse("Job-9"), Ok("Job-9".to_owned()));
        assert_eq!(display("Job-9"), "Job-9");
    }
}
