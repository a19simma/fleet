use std::fmt;
use std::str::FromStr;

use crate::Error;

const PREFIX: &str = "box-";
const MANAGED_PREFIX: &str = "sbx-";
const OWN_PREFIX: &str = "own-";

/// Most digits after the prefix: the length of `u64::MAX`.
const MAX_DIGITS: usize = 20;

/// Longest chosen Managed Box name, in bytes.
pub const MAX_CUSTOM_NAME_BYTES: usize = 24;

/// `INVALID_ARGUMENT` text when a chosen box name breaks the rule of [`BoxName::custom`].
pub const BAD_CUSTOM_NAME_TEXT: &str = "box name must be 1 to 24 characters of a-z, 0-9 and hyphen, start and end with a letter or digit, and not start with box-, sbx- or own-";

/// `ALREADY_EXISTS` text when a chosen box name is in use, whoever holds it.
pub const NAME_TAKEN_TEXT: &str = "that box name is not available";

/// Most live Managed Boxes one User owns (ADR-0119). Migration `0077` holds the same number.
pub const MAX_BOXES_PER_USER: usize = 3;

/// `ALREADY_EXISTS` text when the owner already has [`MAX_BOXES_PER_USER`] live boxes.
pub const BOX_CAP_TEXT: &str = "the user has the most boxes allowed (3)";

/// Start of the `INVALID_ARGUMENT` text that asks for a box name when the owner has several.
pub const BOX_NAME_REQUIRED_PREFIX: &str = "you have more than one box, name one of:";

/// The refusal text for an owner with several live boxes and no box named: the fixed prefix
/// and the owner's own box names.
pub fn box_name_required_text<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let names: Vec<&str> = names.into_iter().collect();
    format!("{BOX_NAME_REQUIRED_PREFIX} {}", names.join(", "))
}

/// A validated box name.
///
/// Four classes share the type: `box-<digits>` for a static box, `own-<digits>` for an Own Box,
/// `sbx-<hex>` for a generated Managed Box name (one to 20 lowercase hex digits, which includes
/// the older `sbx-<digits>` names), and a chosen Managed Box name (see [`BoxName::custom`]). The
/// classes are disjoint, since a chosen name never starts with `box-`, `sbx-` or `own-`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BoxName(String);

fn numeric_after(raw: &str, prefix: &str) -> bool {
    raw.strip_prefix(prefix).is_some_and(|digits| {
        (1..=MAX_DIGITS).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

fn generated(raw: &str) -> bool {
    raw.strip_prefix(MANAGED_PREFIX).is_some_and(|hex| {
        (1..=MAX_DIGITS).contains(&hex.len())
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn chosen(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let edge = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (1..=MAX_CUSTOM_NAME_BYTES).contains(&bytes.len())
        && bytes.iter().all(|b| edge(b) || *b == b'-')
        && bytes.first().is_some_and(edge)
        && bytes.last().is_some_and(edge)
        && ![PREFIX, MANAGED_PREFIX, OWN_PREFIX]
            .iter()
            .any(|prefix| raw.starts_with(prefix))
}

impl BoxName {
    /// Validates and wraps a box name of any class.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidBoxName`] when the name fits none of the four classes.
    pub fn new(raw: &str) -> Result<Self, Error> {
        if numeric_after(raw, PREFIX)
            || numeric_after(raw, OWN_PREFIX)
            || generated(raw)
            || chosen(raw)
        {
            Ok(Self(raw.to_owned()))
        } else {
            Err(Error::InvalidBoxName(raw.to_owned()))
        }
    }

    /// Validates a Managed Box name a user chose: 1 to [`MAX_CUSTOM_NAME_BYTES`] bytes of `a-z`,
    /// `0-9` and `-`, starting and ending with a letter or digit, and not starting with `box-`,
    /// `sbx-` or `own-`. The grammar is a DNS label, because the name is also the pod name.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidBoxName`] for anything else.
    pub fn custom(raw: &str) -> Result<Self, Error> {
        if chosen(raw) {
            Ok(Self(raw.to_owned()))
        } else {
            Err(Error::InvalidBoxName(raw.to_owned()))
        }
    }

    /// Builds the generated Managed Box name `sbx-<tail>` from the last three bytes of a
    /// 16-byte identifier, as six lowercase hex digits.
    pub fn generated(id: [u8; 16]) -> Self {
        let [.., a, b, c] = id;
        Self(format!("{MANAGED_PREFIX}{a:02x}{b:02x}{c:02x}"))
    }

    /// Whether the name is a Managed Box name: generated, older `sbx-<digits>` or chosen. The
    /// server issues generated names and checks chosen ones.
    pub fn is_managed(&self) -> bool {
        !self.0.starts_with(PREFIX) && !self.0.starts_with(OWN_PREFIX)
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

    const HOSTILE_SUFFIXES: [&str; 12] = [
        " ", "\n", "\r\n", "\u{85}", "\u{2028}", "\0", "/..", "@host", "\\", "\u{0663}",
        "\u{ff11}", "\u{202e}",
    ];

    #[test]
    fn accepts_each_class() {
        for raw in [
            concat!("box-", "12"),
            "own-7",
            "sbx-42",
            "sbx-0a1b2c",
            "dev",
            concat!("my-box", "-2"),
            "a",
        ] {
            let parsed = BoxName::new(raw).unwrap();
            assert_eq!(parsed.as_str(), raw);
            assert_eq!(parsed.to_string(), raw);
            assert_eq!(raw.parse::<BoxName>().unwrap(), parsed);
        }
    }

    #[test]
    fn marks_the_class() {
        for raw in ["sbx-42", "sbx-0a1b2c", "dev"] {
            let name = BoxName::new(raw).unwrap();
            assert!(name.is_managed() && !name.is_own(), "{raw}");
        }
        let own = BoxName::new("own-7").unwrap();
        assert!(own.is_own() && !own.is_managed());
        let static_box = BoxName::new(concat!("box-", "7")).unwrap();
        assert!(!static_box.is_own() && !static_box.is_managed());
    }

    #[test]
    fn refuses_each_malformed_name() {
        let long_digits = "7".repeat(MAX_DIGITS + 1);
        let long_custom = "a".repeat(MAX_CUSTOM_NAME_BYTES + 1);
        let cases = [
            String::new(),
            "box-".into(),
            concat!("box-", "1a").into(),
            "box--1".into(),
            "own-".into(),
            "own-1a".into(),
            "sbx-".into(),
            "sbx-xyz".into(),
            "sbx-0A".into(),
            "sbx--1".into(),
            format!("box-{long_digits}"),
            format!("own-{long_digits}"),
            format!("sbx-{long_digits}"),
            "-dev".into(),
            "dev-".into(),
            "Dev".into(),
            "my_box".into(),
            "my.box".into(),
            "box-dev".into(),
            "own-dev".into(),
            "sbx-dev".into(),
            "sbx-zz".into(),
            long_custom,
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
    fn refuses_hostile_bytes_after_every_class() {
        for base in [concat!("box-", "1"), "own-1", "sbx-1", "dev"] {
            for suffix in HOSTILE_SUFFIXES {
                let raw = format!("{base}{suffix}");
                assert!(BoxName::new(&raw).is_err(), "{raw:?}");
                let raw = format!("{suffix}{base}");
                assert!(BoxName::new(&raw).is_err(), "{raw:?}");
            }
        }
    }

    #[test]
    fn longest_names_pass_and_one_more_fails() {
        for prefix in [PREFIX, OWN_PREFIX] {
            assert!(BoxName::new(&format!("{prefix}{}", "7".repeat(MAX_DIGITS))).is_ok());
        }
        assert!(BoxName::new(&format!("sbx-{}", "f".repeat(MAX_DIGITS))).is_ok());
        assert!(BoxName::new(&"a".repeat(MAX_CUSTOM_NAME_BYTES)).is_ok());
    }

    #[test]
    fn custom_takes_only_the_chosen_class() {
        assert!(BoxName::custom("dev-2").is_ok());
        for raw in [
            concat!("box-", "1"),
            "own-1",
            "sbx-1",
            "sbx-0a1b2c",
            "Dev",
            "-a",
            "a-",
            "",
        ] {
            assert_eq!(
                BoxName::custom(raw),
                Err(Error::InvalidBoxName(raw.to_owned())),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn generated_uses_the_last_three_bytes() {
        let id = [
            0x01, 0x93, 0x4f, 0x00, 0x11, 0x22, 0x70, 0x00, 0x80, 0x00, 0xaa, 0xbb, 0xcc, 0x0d,
            0x0e, 0x0f,
        ];
        let name = BoxName::generated(id);
        assert_eq!(name.as_str(), "sbx-0d0e0f");
        assert_eq!(BoxName::new(name.as_str()).unwrap(), name);
    }
}
