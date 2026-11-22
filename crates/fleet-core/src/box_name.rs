use std::fmt;
use std::str::FromStr;

use crate::Error;

const PREFIX: &str = "box-";
const MANAGED_PREFIX: &str = "sbx-";
const OWN_PREFIX: &str = "own-";

/// Most digits after the prefix: the length of `u64::MAX`.
const MAX_DIGITS: usize = 20;

/// A validated box name: `box-` for a static box, `sbx-` for a Managed Box or `own-` for an Own
/// Box, followed by one to 20 ASCII digits.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BoxName(String);

impl BoxName {
    /// Validates and wraps a box name.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidBoxName`] when the name lacks the `box-`, `sbx-` or `own-`
    /// prefix, has no digits after it, holds anything but ASCII digits after it, or has more than
    /// 20 digits.
    pub fn new(raw: &str) -> Result<Self, Error> {
        let digits = raw
            .strip_prefix(PREFIX)
            .or_else(|| raw.strip_prefix(MANAGED_PREFIX))
            .or_else(|| raw.strip_prefix(OWN_PREFIX));
        match digits {
            Some(digits)
                if (1..=MAX_DIGITS).contains(&digits.len())
                    && digits.bytes().all(|b| b.is_ascii_digit()) =>
            {
                Ok(Self(raw.to_owned()))
            }
            _ => Err(Error::InvalidBoxName(raw.to_owned())),
        }
    }

    /// Whether the name is a Managed Box name (`sbx-<digits>`), issued by the server.
    pub fn is_managed(&self) -> bool {
        self.0.starts_with(MANAGED_PREFIX)
    }

    /// Whether the name is an Own Box name (`own-<digits>`), issued by the server to the owner
    /// of a box on their own hardware (ADR-0105).
    pub fn is_own(&self) -> bool {
        self.0.starts_with(OWN_PREFIX)
    }

    /// The name as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BoxName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for BoxName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for BoxName {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::new(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(suffix: &str) -> String {
        format!("{PREFIX}{suffix}")
    }

    #[test]
    fn accepts_prefix_and_digits() {
        let raw = name("12");
        let parsed = BoxName::new(&raw).unwrap();
        assert_eq!(parsed.as_str(), raw);
        assert_eq!(parsed.to_string(), raw);
        assert_eq!(raw.parse::<BoxName>().unwrap(), parsed);
    }

    #[test]
    fn rejects_other_shapes() {
        let cases = [
            String::new(),
            name(""),
            "box".to_owned(),
            "alpha".to_owned(),
            name("1a"),
            name("-1"),
            name("1 "),
            format!(" {}", name("1")),
            format!("x{}", name("1")),
            format!("B{}", name("1").trim_start_matches('b')),
        ];
        for raw in cases {
            assert_eq!(
                BoxName::new(&raw),
                Err(Error::InvalidBoxName(raw.clone())),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn rejects_non_ascii_digits() {
        for prefix in [PREFIX, MANAGED_PREFIX] {
            assert!(BoxName::new(&format!("{prefix}\u{0663}")).is_err());
        }
    }

    #[test]
    fn accepts_the_managed_prefix_and_marks_it() {
        let managed = BoxName::new(&format!("{MANAGED_PREFIX}42")).unwrap();
        assert_eq!(managed.as_str(), "sbx-42");
        assert!(managed.is_managed());
        assert!(!BoxName::new(&name("42")).unwrap().is_managed());
    }

    #[test]
    fn accepts_the_own_prefix_and_marks_it() {
        let own = BoxName::new(&format!("{OWN_PREFIX}7")).unwrap();
        assert_eq!(own.as_str(), "own-7");
        assert!(own.is_own());
        assert!(!own.is_managed());
        assert!(!BoxName::new(&name("7")).unwrap().is_own());
        assert!(!BoxName::new("sbx-7").unwrap().is_own());
    }

    #[test]
    fn rejects_hostile_own_names() {
        let cases = [
            "own-",
            "own",
            "own-1a",
            "own--1",
            "own-1 ",
            " own-1",
            "own-1\n",
            "own-1\u{85}",
            "own-1\0",
            "own-\u{0663}",
            "OWN-1",
            "Own-1",
            "xown-1",
            "own:1",
            "own-1/..",
            "own-\u{ff11}",
            "own-123456789012345678901",
        ];
        for raw in cases {
            assert!(BoxName::new(raw).is_err(), "{raw:?}");
        }
    }

    #[test]
    fn rejects_hostile_managed_names() {
        let cases = [
            "sbx-",
            "sbx",
            "sbx-1a",
            "sbx--1",
            "sbx-1 ",
            " sbx-1",
            "sbx-1\n",
            "sbx-1\r\n",
            "sbx-1\u{85}",
            "sbx-1\u{2028}",
            "sbx-1\0",
            "sbx-\u{0663}",
            "SBX-1",
            "Sbx-1",
            "xsbx-1",
            "sbx:1",
            "sbx-1/..",
            "sbx-1@host",
            "sbx-[::1]",
            "sbx-1\\",
            "sbx-\u{ff11}",
        ];
        for raw in cases {
            assert!(BoxName::new(raw).is_err(), "{raw:?}");
        }
        for stacked in [
            format!("{MANAGED_PREFIX}{PREFIX}1"),
            format!("{PREFIX}{MANAGED_PREFIX}1"),
            format!("sbx{PREFIX}1"),
        ] {
            assert!(BoxName::new(&stacked).is_err(), "{stacked:?}");
        }
        let long = format!("{MANAGED_PREFIX}{}", "1".repeat(80));
        assert!(BoxName::new(&long).is_err());
    }

    #[test]
    fn rejects_an_over_long_digit_run_in_either_class() {
        for prefix in [PREFIX, MANAGED_PREFIX] {
            let longest = format!("{prefix}{}", "7".repeat(MAX_DIGITS));
            assert!(BoxName::new(&longest).is_ok());
            assert!(BoxName::new(&format!("{longest}7")).is_err());
        }
    }
}
