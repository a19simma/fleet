use super::*;
use crate::config::{Config, ConfigError};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const PRIMARY: &str = "https://fleet.example.com";

fn load(primary: Option<&str>, extra: Option<&str>) -> Result<Config, ConfigError> {
    let primary = primary.map(str::to_owned);
    let extra = extra.map(str::to_owned);
    Config::from_lookup(move |var| match var {
        "FLEET_DATABASE_URL" => Some("postgres://h/db".to_owned()),
        "FLEET_TOKEN" => Some(TOKEN.to_owned()),
        "FLEET_WEB_ORIGIN" => primary.clone(),
        EXTRA_ORIGINS_VAR => extra.clone(),
        _ => None,
    })
}

fn assert_refused(primary: Option<&str>, raw: &str, want: ExtraOriginsError) {
    let Err(err) = load(primary, Some(raw)) else {
        panic!("config load accepted a hostile value");
    };
    assert_eq!(
        err,
        ConfigError::Invalid {
            var: EXTRA_ORIGINS_VAR,
            reason: want.reason().to_owned(),
        }
    );
    let shown = err.to_string();
    for part in raw.split(',').filter(|p| p.len() > 3) {
        assert!(!shown.contains(part), "refusal echoes the input");
    }
}

macro_rules! refuses {
    ($($name:ident: $raw:expr => $want:ident;)*) => {
        $(
            #[test]
            fn $name() {
                assert_refused(Some(PRIMARY), $raw, ExtraOriginsError::$want);
            }
        )*
    };
}

refuses! {
    refuses_carriage_return: "https://a.example.com\r" => BadCharacter;
    refuses_crlf: "https://a.example.com\r\n" => BadCharacter;
    refuses_line_feed_inside_host: "https://a.exa\nmple.com" => BadCharacter;
    refuses_tab_inside_host: "https://a.exa\tmple.com" => BadCharacter;
    refuses_nel: "https://a.example.com\u{85}" => BadCharacter;
    refuses_line_separator: "https://a.example.com\u{2028}" => BadCharacter;
    refuses_leading_space: " https://a.example.com" => BadCharacter;
    refuses_trailing_space: "https://a.example.com " => BadCharacter;
    refuses_space_after_comma: "https://a.example.com, https://b.example.com" => BadCharacter;
    refuses_non_ascii_idn: "https://bücher.example.com" => BadCharacter;
    refuses_nul: "https://a.example.com\0" => BadCharacter;
    refuses_wildcard_label: "https://*.example.com" => Wildcard;
    refuses_bare_wildcard: "*" => Wildcard;
    refuses_userinfo: "https://user@a.example.com" => Userinfo;
    refuses_userinfo_with_password: "https://user:pw@a.example.com" => Userinfo;
    refuses_backslash: "https://a.example.com\\" => Backslash;
    refuses_backslash_as_slash: "https:\\\\a.example.com" => Backslash;
    refuses_query: "https://a.example.com?x=1" => QueryOrFragment;
    refuses_empty_query: "https://a.example.com?" => QueryOrFragment;
    refuses_fragment: "https://a.example.com#x" => QueryOrFragment;
    refuses_relative: "a.example.com" => NotUrl;
    refuses_empty_host: "https://" => NotUrl;
    refuses_bad_port: "https://a.example.com:99999" => NotUrl;
    refuses_http: "http://a.example.com" => NotHttps;
    refuses_other_scheme: "wss://a.example.com" => NotHttps;
    refuses_trailing_slash: "https://a.example.com/" => Path;
    refuses_path: "https://a.example.com/login" => Path;
    refuses_ipv6_literal: "https://[2001:db8::1]" => NotDomain;
    refuses_ipv4_literal: "https://192.0.2.1" => NotDomain;
    refuses_trailing_dot: "https://a.example.com." => TrailingDot;
    refuses_trailing_dot_with_port: "https://a.example.com.:8443" => TrailingDot;
    refuses_empty_label: "https://a..example.com" => EmptyLabel;
    refuses_leading_empty_label: "https://.example.com" => EmptyLabel;
    refuses_uppercase_scheme: "HTTPS://a.example.com" => NotCanonical;
    refuses_uppercase_host: "https://A.example.com" => NotCanonical;
    refuses_default_port: "https://a.example.com:443" => NotCanonical;
    refuses_percent_encoded_host: "https://a%2eexample.com" => NotCanonical;
    refuses_single_slash: "https:/a.example.com" => NotCanonical;
    refuses_zero_padded_default_port: "https://a.example.com:0443" => NotCanonical;
    refuses_empty_entry_between: "https://a.example.com,,https://b.example.com" => EmptyEntry;
    refuses_trailing_comma: "https://a.example.com," => EmptyEntry;
    refuses_lone_comma: "," => EmptyEntry;
    refuses_duplicate: "https://a.example.com,https://a.example.com" => Duplicate;
    refuses_duplicate_with_port: "https://a.example.com:8443,https://a.example.com:8443" => Duplicate;
    refuses_duplicate_of_primary: "https://fleet.example.com" => DuplicatePrimary;
}

#[test]
fn refuses_duplicate_of_primary_after_normalisation() {
    assert_refused(
        Some("HTTPS://Fleet.Example.com:443/"),
        "https://fleet.example.com",
        ExtraOriginsError::DuplicatePrimary,
    );
}

#[test]
fn refuses_list_without_primary() {
    assert_refused(None, "https://a.example.com", ExtraOriginsError::NoPrimary);
}

#[test]
fn refuses_list_with_empty_primary() {
    assert_refused(
        Some(""),
        "https://a.example.com",
        ExtraOriginsError::NoPrimary,
    );
}

#[test]
fn refuses_entry_over_the_real_cap() {
    let host = format!("{}.example.com", "a".repeat(MAX_EXTRA_ORIGIN_LEN));
    let raw = format!("https://{host}");
    assert_refused(Some(PRIMARY), &raw, ExtraOriginsError::EntryTooLong);
}

#[test]
fn refuses_value_over_the_real_cap() {
    let raw = vec!["https://a.example.com"; MAX_EXTRA_ORIGINS_VALUE_LEN / 21 + 1].join(",");
    assert!(raw.len() > MAX_EXTRA_ORIGINS_VALUE_LEN);
    assert_refused(Some(PRIMARY), &raw, ExtraOriginsError::ListTooLong);
}

const SHRUNK: Limits = Limits {
    entry: 21,
    list: 43,
};

#[test]
fn shrunk_entry_cap_accepts_an_entry_at_the_cap() {
    let raw = "https://a.example.com";
    assert_eq!(raw.len(), SHRUNK.entry);
    assert_eq!(
        parse_with(raw, Some(PRIMARY), SHRUNK).map(|o| o.urls().len()),
        Ok(1)
    );
}

#[test]
fn shrunk_entry_cap_refuses_one_byte_over() {
    let raw = "https://ab.example.com";
    assert_eq!(raw.len(), SHRUNK.entry + 1);
    assert_eq!(
        parse_with(raw, Some(PRIMARY), SHRUNK),
        Err(ExtraOriginsError::EntryTooLong)
    );
}

#[test]
fn shrunk_entry_cap_counts_bytes_not_chars() {
    let raw = "https://é.example.com";
    assert_eq!(raw.chars().count(), SHRUNK.entry);
    assert!(raw.len() > SHRUNK.entry);
    assert_eq!(
        parse_with(raw, Some(PRIMARY), SHRUNK),
        Err(ExtraOriginsError::EntryTooLong)
    );
}

#[test]
fn shrunk_list_cap_accepts_a_value_at_the_cap() {
    let raw = "https://a.example.com,https://b.example.com";
    assert_eq!(raw.len(), SHRUNK.list);
    assert_eq!(
        parse_with(raw, Some(PRIMARY), SHRUNK).map(|o| o.urls().len()),
        Ok(2)
    );
}

#[test]
fn shrunk_list_cap_refuses_one_byte_over() {
    let raw = "https://a.example.com,https://b.example.com,";
    assert_eq!(raw.len(), SHRUNK.list + 1);
    assert_eq!(
        parse_with(raw, Some(PRIMARY), SHRUNK),
        Err(ExtraOriginsError::ListTooLong)
    );
}

#[test]
fn unset_gives_an_empty_list() {
    let config = load(Some(PRIMARY), None);
    assert!(config.is_ok_and(|c| c.web_extra_origins.is_empty()));
}

#[test]
fn empty_gives_an_empty_list() {
    let config = load(Some(PRIMARY), Some(""));
    assert!(config.is_ok_and(|c| c.web_extra_origins.is_empty()));
}

#[test]
fn empty_without_primary_gives_an_empty_list() {
    let config = load(None, Some(""));
    assert!(config.is_ok_and(|c| c.web_extra_origins.is_empty()));
}

#[test]
fn accepts_two_origins_in_order() {
    let config = load(
        Some(PRIMARY),
        Some("https://a.example.com,https://b.example.com:8443"),
    );
    let urls: Vec<String> = config
        .map(|c| {
            c.web_extra_origins
                .urls()
                .iter()
                .map(|u| u.origin().ascii_serialization())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        urls,
        ["https://a.example.com", "https://b.example.com:8443"]
    );
}

#[test]
fn accepted_urls_carry_only_an_origin() {
    let origins = ExtraOrigins::parse("https://a.example.com", Some(PRIMARY));
    let url = origins.map(|o| o.urls()[0].as_str().to_owned());
    assert_eq!(url.as_deref(), Ok("https://a.example.com/"));
}
