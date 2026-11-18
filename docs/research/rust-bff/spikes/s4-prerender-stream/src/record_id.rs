//! The id of a job, user, API token or passkey as it appears in a request path.

/// A positive `i64` id written in canonical decimal: ASCII digits, no sign,
/// no leading zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RecordId(i64);

impl RecordId {
    /// Parse `raw`, or `None` when it breaks the fleet-ui id rule.
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let bytes = raw.as_bytes();
        let first = *bytes.first()?;
        let ok = (b'1'..=b'9').contains(&first) && bytes.iter().all(u8::is_ascii_digit);
        ok.then(|| raw.parse().ok().map(Self)).flatten()
    }

    /// The id as fleet-server's integer id fields carry it.
    pub(crate) const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for RecordId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::RecordId;

    #[test]
    fn id_rule_matches_the_pattern_and_i64() {
        assert_eq!(RecordId::parse("7").map(RecordId::get), Some(7));
        assert_eq!(
            RecordId::parse(&i64::MAX.to_string()).map(|id| id.to_string()),
            Some(i64::MAX.to_string())
        );
        assert_eq!(RecordId::parse("9223372036854775808"), None);
        assert_eq!(RecordId::parse("0"), None);
    }

    #[test]
    fn record_id_follows_the_fleet_ui_rule() {
        assert_eq!(RecordId::parse("1").map(RecordId::get), Some(1));
        assert_eq!(
            RecordId::parse("9223372036854775807").map(RecordId::get),
            Some(i64::MAX)
        );
        for raw in [
            "",
            "0",
            "01",
            "+1",
            "-1",
            " 1",
            "1 ",
            "9223372036854775808",
            "99999999999999999999",
            "1\r",
            "1\u{85}",
            "\u{661}",
        ] {
            assert_eq!(RecordId::parse(raw), None, "{raw:?}");
        }
    }
}
