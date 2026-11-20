//! Refusal tables for the internal client identity settings.

use std::collections::HashMap;
use std::path::PathBuf;

use super::*;
use crate::config::{Config, ConfigError};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const LISTEN: &str = "0.0.0.0:7071";
const CLIENT: &str = "system:serviceaccount:fleet-poc:fleet-poc";
const ISSUER: &str = "https://kubernetes.default.svc.cluster.local";
const LISTEN_VAR: &str = "FLEET_INTERNAL_LISTEN";

fn load(pairs: &[(&str, &str)]) -> Result<Config, ConfigError> {
    let mut map: HashMap<String, String> = HashMap::new();
    map.insert(
        "FLEET_DATABASE_URL".to_owned(),
        "postgres://h/db".to_owned(),
    );
    map.insert("FLEET_TOKEN".to_owned(), TOKEN.to_owned());
    for (k, v) in pairs {
        map.insert((*k).to_owned(), (*v).to_owned());
    }
    Config::from_lookup(move |var| map.get(var).cloned())
}

fn full() -> Vec<(&'static str, &'static str)> {
    vec![
        (LISTEN_VAR, LISTEN),
        (INTERNAL_CLIENTS_VAR, CLIENT),
        (INTERNAL_ISSUER_VAR, ISSUER),
    ]
}

fn with(var: &'static str, value: &'static str) -> Vec<(&'static str, &'static str)> {
    let mut pairs: Vec<_> = full().into_iter().filter(|(k, _)| *k != var).collect();
    pairs.push((var, value));
    pairs
}

fn without(var: &str) -> Vec<(&'static str, &'static str)> {
    full().into_iter().filter(|(k, _)| *k != var).collect()
}

fn identity(pairs: &[(&str, &str)]) -> InternalClientConfig {
    let config = load(pairs).unwrap_or_else(|err| panic!("refused a valid config: {err}"));
    config
        .internal_client
        .unwrap_or_else(|| panic!("listener on but no internal client identity"))
}

fn assert_refused(pairs: &[(&str, &str)], var: &'static str, want: InternalClientError) {
    let Err(err) = load(pairs) else {
        panic!("config load accepted a value it must refuse");
    };
    assert_eq!(
        err,
        ConfigError::Invalid {
            var,
            reason: want.reason().to_owned(),
        }
    );
}

#[test]
fn internal_listen_without_identity_refuses() {
    assert_eq!(
        load(&[(LISTEN_VAR, LISTEN)]).err(),
        Some(ConfigError::Missing(INTERNAL_CLIENTS_VAR))
    );
}

#[test]
fn empty_client_allowlist_refuses() {
    assert_refused(
        &with(INTERNAL_CLIENTS_VAR, ""),
        INTERNAL_CLIENTS_VAR,
        InternalClientError::EmptyAllowlist,
    );
}

fn character_rows() -> Vec<(&'static str, String, InternalClientError)> {
    use InternalClientError as E;
    vec![
        ("cr", format!("{CLIENT}\r"), E::BadCharacter),
        ("crlf", format!("{CLIENT}\r\n"), E::BadCharacter),
        ("lf", format!("{CLIENT}\n"), E::BadCharacter),
        ("nel", format!("{CLIENT}\u{85}"), E::BadCharacter),
        (
            "line separator",
            format!("{CLIENT}\u{2028}"),
            E::BadCharacter,
        ),
        ("leading space", format!(" {CLIENT}"), E::BadCharacter),
        (
            "space after comma",
            format!("{CLIENT}, system:serviceaccount:a:b"),
            E::BadCharacter,
        ),
        ("tab", format!("{CLIENT}\t"), E::BadCharacter),
        (
            "non-ascii",
            "system:serviceaccount:fleet-pöc:sa".to_owned(),
            E::BadCharacter,
        ),
        (
            "uppercase",
            "system:serviceaccount:Fleet:sa".to_owned(),
            E::BadCharacter,
        ),
        (
            "uppercase prefix",
            "System:serviceaccount:ns:sa".to_owned(),
            E::BadCharacter,
        ),
        (
            "wildcard",
            "system:serviceaccount:ns:*".to_owned(),
            E::BadCharacter,
        ),
        (
            "trailing dot",
            "system:serviceaccount:ns:sa.".to_owned(),
            E::BadCharacter,
        ),
        (
            "dotted name",
            "system:serviceaccount:ns:a.b".to_owned(),
            E::BadCharacter,
        ),
        (
            "underscore",
            "system:serviceaccount:ns:a_b".to_owned(),
            E::BadCharacter,
        ),
        (
            "slash",
            "system:serviceaccount:ns/sa".to_owned(),
            E::BadCharacter,
        ),
        (
            "at sign",
            "system:serviceaccount:ns:sa@x".to_owned(),
            E::BadCharacter,
        ),
        (
            "backslash",
            "system:serviceaccount:ns:sa\\".to_owned(),
            E::BadCharacter,
        ),
        (
            "nul",
            "system:serviceaccount:ns:sa\0".to_owned(),
            E::BadCharacter,
        ),
    ]
}

fn grammar_rows() -> Vec<(&'static str, String, InternalClientError)> {
    use InternalClientError as E;
    let long = "a".repeat(MAX_SUBJECT_LABEL_LEN + 1);
    let over_ns = format!("system:serviceaccount:{long}:sa");
    let over_sa = format!("system:serviceaccount:ns:{long}");
    let many = std::iter::once(CLIENT.to_owned())
        .chain((0..MAX_INTERNAL_CLIENTS).map(|n| format!("system:serviceaccount:ns:sa{n}")))
        .collect::<Vec<_>>()
        .join(",");
    let huge = format!("{CLIENT},{}", "x".repeat(MAX_INTERNAL_CLIENTS_VALUE_LEN));
    vec![
        (
            "user subject",
            "system:node:ns:sa".to_owned(),
            E::NotServiceAccount,
        ),
        ("bare name", "fleet-poc".to_owned(), E::NotServiceAccount),
        (
            "group",
            "system:serviceaccounts:ns".to_owned(),
            E::NotServiceAccount,
        ),
        (
            "one segment",
            "system:serviceaccount:ns".to_owned(),
            E::Segments,
        ),
        (
            "extra colon",
            "system:serviceaccount:ns:sa:x".to_owned(),
            E::Segments,
        ),
        (
            "trailing colon",
            "system:serviceaccount:ns:sa:".to_owned(),
            E::Segments,
        ),
        (
            "empty namespace",
            "system:serviceaccount::sa".to_owned(),
            E::EmptySegment,
        ),
        (
            "empty name",
            "system:serviceaccount:ns:".to_owned(),
            E::EmptySegment,
        ),
        (
            "prefix only",
            "system:serviceaccount:".to_owned(),
            E::Segments,
        ),
        ("long namespace", over_ns, E::SegmentTooLong),
        ("long name", over_sa, E::SegmentTooLong),
        (
            "leading hyphen",
            "system:serviceaccount:-ns:sa".to_owned(),
            E::HyphenEdge,
        ),
        (
            "trailing hyphen",
            "system:serviceaccount:ns:sa-".to_owned(),
            E::HyphenEdge,
        ),
        ("empty entry", format!("{CLIENT},"), E::EmptyEntry),
        ("leading comma", format!(",{CLIENT}"), E::EmptyEntry),
        ("duplicate", format!("{CLIENT},{CLIENT}"), E::Duplicate),
        ("too many", many, E::TooMany),
        ("list too long", huge, E::ListTooLong),
    ]
}

#[test]
fn client_subject_hostile_table() {
    let at_cap = "a".repeat(MAX_SUBJECT_LABEL_LEN);
    let cap_ok = format!("system:serviceaccount:{at_cap}:{at_cap}");
    for (name, raw, want) in character_rows().into_iter().chain(grammar_rows()) {
        let leaked: &'static str = Box::leak(raw.clone().into_boxed_str());
        let Err(err) = load(&with(INTERNAL_CLIENTS_VAR, leaked)) else {
            panic!("{name}: accepted");
        };
        assert_eq!(
            err,
            ConfigError::Invalid {
                var: INTERNAL_CLIENTS_VAR,
                reason: want.reason().to_owned(),
            },
            "{name}"
        );
    }
    let leaked: &'static str = Box::leak(cap_ok.clone().into_boxed_str());
    assert_eq!(
        identity(&with(INTERNAL_CLIENTS_VAR, leaked)).clients()[0].as_str(),
        cap_ok
    );
}

#[test]
fn client_allowlist_accepts_the_limits() {
    let list = (0..MAX_INTERNAL_CLIENTS)
        .map(|n| format!("system:serviceaccount:ns:sa{n}"))
        .collect::<Vec<_>>()
        .join(",");
    let leaked: &'static str = Box::leak(list.into_boxed_str());
    let got = identity(&with(INTERNAL_CLIENTS_VAR, leaked));
    assert_eq!(got.clients().len(), MAX_INTERNAL_CLIENTS);
    assert!(got.allows("system:serviceaccount:ns:sa0"));
    assert!(!got.allows("system:serviceaccount:ns:sa"));
}

#[test]
fn jwks_url_must_be_https() {
    use InternalClientError as E;
    let long = format!("https://k/{}", "a".repeat(MAX_URL_LEN));
    let long: &'static str = Box::leak(long.into_boxed_str());
    let table: [(&str, E); 9] = [
        ("http://kubernetes.default.svc/openid/v1/jwks", E::NotHttps),
        ("file:///etc/jwks", E::NotUrl),
        ("kubernetes.default.svc/openid/v1/jwks", E::NotUrl),
        ("https://user@kubernetes.default.svc/jwks", E::UrlExtras),
        ("https://kubernetes.default.svc/jwks?x=1", E::UrlExtras),
        ("https://kubernetes.default.svc/jwks#k", E::UrlExtras),
        ("https://kubernetes.default.svc/jwks\r\n", E::UrlCharacter),
        (" https://kubernetes.default.svc/jwks", E::UrlCharacter),
        (long, E::UrlTooLong),
    ];
    for (raw, want) in table {
        assert_refused(
            &with(INTERNAL_JWKS_URL_VAR, raw),
            INTERNAL_JWKS_URL_VAR,
            want,
        );
    }
    let got = identity(&with(
        INTERNAL_JWKS_URL_VAR,
        "https://api.example.com:6443/jwks",
    ));
    assert_eq!(got.jwks_url().as_str(), "https://api.example.com:6443/jwks");
}

#[test]
fn issuer_must_be_https() {
    use InternalClientError as E;
    let table: [(&str, E); 4] = [
        ("http://kubernetes.default.svc", E::NotHttps),
        ("kubernetes", E::NotUrl),
        ("https://kubernetes.default.svc?x", E::UrlExtras),
        ("https://kubernetes.default.svc\u{2028}", E::UrlCharacter),
    ];
    for (raw, want) in table {
        assert_refused(&with(INTERNAL_ISSUER_VAR, raw), INTERNAL_ISSUER_VAR, want);
    }
    assert_eq!(identity(&full()).issuer(), ISSUER);
}

#[test]
fn identity_without_listener_refuses() {
    let vars: [(&str, &str); 5] = [
        (INTERNAL_CLIENTS_VAR, CLIENT),
        (INTERNAL_ISSUER_VAR, ISSUER),
        (INTERNAL_JWKS_URL_VAR, DEFAULT_JWKS_URL),
        (INTERNAL_CA_FILE_VAR, DEFAULT_CA_FILE),
        (INTERNAL_TOKEN_FILE_VAR, DEFAULT_TOKEN_FILE),
    ];
    for (var, value) in vars {
        let Err(err) = load(&[(var, value)]) else {
            panic!("{var} accepted without the listener");
        };
        assert_eq!(
            err,
            ConfigError::Invalid {
                var,
                reason: InternalClientError::NoListener.reason().to_owned(),
            }
        );
    }
    let Err(err) = load(&without(LISTEN_VAR)) else {
        panic!("identity accepted without the listener");
    };
    assert_eq!(
        err,
        ConfigError::Invalid {
            var: INTERNAL_CLIENTS_VAR,
            reason: InternalClientError::NoListener.reason().to_owned(),
        }
    );
}

const ENROL_LISTEN: &str = "0.0.0.0:7073";

fn enrol_only() -> Vec<(&'static str, &'static str)> {
    vec![
        (ENROL_LISTEN_VAR, ENROL_LISTEN),
        (INTERNAL_ISSUER_VAR, ISSUER),
    ]
}

#[test]
fn enrol_listener_alone_needs_the_issuer_and_no_allowlist() {
    let config = load(&enrol_only()).unwrap();
    assert_eq!(config.internal_listen, None);
    assert_eq!(config.enrol_listen, Some(ENROL_LISTEN.parse().unwrap()));
    let identity = config.internal_client.unwrap();
    assert_eq!(identity.clients().len(), 0);
    assert_eq!(identity.issuer(), ISSUER);
    assert_eq!(identity.jwks_url().as_str(), DEFAULT_JWKS_URL);
}

#[test]
fn enrol_listener_without_the_issuer_refuses() {
    assert_eq!(
        load(&[(ENROL_LISTEN_VAR, ENROL_LISTEN)]).unwrap_err(),
        ConfigError::Missing(INTERNAL_ISSUER_VAR)
    );
}

#[test]
fn an_allowlist_without_the_internal_listener_refuses_even_with_enrol_on() {
    let mut pairs = enrol_only();
    pairs.push((INTERNAL_CLIENTS_VAR, CLIENT));
    assert_eq!(
        load(&pairs).unwrap_err(),
        ConfigError::Invalid {
            var: INTERNAL_CLIENTS_VAR,
            reason: InternalClientError::NoListener.reason().to_owned(),
        }
    );
}

#[test]
fn both_listeners_share_one_identity() {
    let mut pairs = full();
    pairs.push((ENROL_LISTEN_VAR, ENROL_LISTEN));
    let config = load(&pairs).unwrap();
    assert!(config.internal_listen.is_some());
    assert!(config.enrol_listen.is_some());
    assert_eq!(config.internal_client.unwrap().clients().len(), 1);
}

#[test]
fn the_enrol_listener_is_off_when_unset_or_empty_and_refuses_a_bad_address() {
    assert_eq!(load(&[]).unwrap().enrol_listen, None);
    assert_eq!(load(&[(ENROL_LISTEN_VAR, "")]).unwrap().enrol_listen, None);
    assert!(
        load(&[
            (ENROL_LISTEN_VAR, "not-an-address"),
            (INTERNAL_ISSUER_VAR, ISSUER)
        ])
        .is_err()
    );
    assert!(matches!(
        load(&[(INTERNAL_ISSUER_VAR, ISSUER)]).unwrap_err(),
        ConfigError::Invalid {
            var: INTERNAL_ISSUER_VAR,
            ..
        }
    ));
}

#[test]
fn identity_group_all_set_accepts() {
    let got = identity(&full());
    assert_eq!(got.clients().len(), 1);
    assert!(got.allows(CLIENT));
    assert_eq!(got.issuer(), ISSUER);
    assert_eq!(got.audience(), INTERNAL_AUDIENCE);
    assert_eq!(got.audience(), "fleet-server");
}

#[test]
fn identity_group_none_set_accepts() {
    match load(&[]) {
        Ok(config) => {
            assert_eq!(config.internal_listen, None);
            assert_eq!(config.internal_client, None);
        }
        Err(err) => panic!("refused an empty config: {err}"),
    }
}

#[test]
fn identity_group_missing_listener_refuses() {
    assert_refused(
        &without(LISTEN_VAR),
        INTERNAL_CLIENTS_VAR,
        InternalClientError::NoListener,
    );
}

#[test]
fn identity_group_missing_clients_refuses() {
    assert_eq!(
        load(&without(INTERNAL_CLIENTS_VAR)).err(),
        Some(ConfigError::Missing(INTERNAL_CLIENTS_VAR))
    );
}

#[test]
fn identity_group_missing_issuer_refuses() {
    assert_eq!(
        load(&without(INTERNAL_ISSUER_VAR)).err(),
        Some(ConfigError::Missing(INTERNAL_ISSUER_VAR))
    );
}

#[test]
fn ca_and_token_default_to_in_cluster_paths() {
    let got = identity(&full());
    assert_eq!(got.ca_file(), PathBuf::from(DEFAULT_CA_FILE));
    assert_eq!(got.token_file(), PathBuf::from(DEFAULT_TOKEN_FILE));
    assert_eq!(got.jwks_url().as_str(), DEFAULT_JWKS_URL);
    let mut pairs = full();
    pairs.push((INTERNAL_CA_FILE_VAR, "certs/ca.crt"));
    pairs.push((INTERNAL_TOKEN_FILE_VAR, "run/token"));
    let got = identity(&pairs);
    assert!(got.ca_file().is_absolute());
    assert!(got.token_file().is_absolute());
    assert_eq!(
        got.ca_file(),
        std::path::absolute("certs/ca.crt").unwrap_or_default()
    );
    assert_eq!(
        got.token_file(),
        std::path::absolute("run/token").unwrap_or_default()
    );
    let mut empty = full();
    empty.push((INTERNAL_CA_FILE_VAR, ""));
    empty.push((INTERNAL_TOKEN_FILE_VAR, ""));
    let got = identity(&empty);
    assert_eq!(got.ca_file(), PathBuf::from(DEFAULT_CA_FILE));
    assert_eq!(got.token_file(), PathBuf::from(DEFAULT_TOKEN_FILE));
}
