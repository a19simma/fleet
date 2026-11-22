//! Startup configuration through `Config::from_lookup`, the one function `from_env` calls: the
//! defaults and overrides that reach the config, the refusals that name a variable and hold a
//! fixed reason, the credentials startup decision and the internal, enrol and box listener
//! settings.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use fleet_core::credential::BotIdentity;
use fleet_proto::MAX_CI_RETRIES;
use fleet_server::config::{
    BOXES_IMAGE_VAR, BOXES_NAMESPACE_VAR, BOXES_SCRATCH_STORAGE_CLASS_VAR, BOXES_STORAGE_CLASS_VAR,
    Config, ConfigError, CredentialsStartError, CredentialsState, DEFAULT_CA_FILE,
    DEFAULT_JWKS_URL, DEFAULT_TOKEN_FILE, ENROL_LISTEN_VAR, Forge, GithubAppConfig,
    INTERNAL_AUDIENCE, INTERNAL_CA_FILE_VAR, INTERNAL_CLIENTS_VAR, INTERNAL_ISSUER_VAR,
    INTERNAL_JWKS_URL_VAR, INTERNAL_TOKEN_FILE_VAR, InternalClientError, RepoHosts, UpdateRepo,
};
use fleet_server::cred::KeyRingError;
use fleet_server::cred::app_jwt::AppKeyError;
use fleet_server::cred::app_policy::AppPolicy;
use fleet_server::retention::Policy;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const BOT_NAME: &str = "fleet-bot[bot]";
const BOT_EMAIL: &str = "12345+fleet-bot[bot]@users.noreply.github.com";
const LISTEN_VAR: &str = "FLEET_INTERNAL_LISTEN";
const INTERNAL_LISTEN: &str = "0.0.0.0:7071";
const ENROL_LISTEN: &str = "0.0.0.0:7073";
const CLIENT: &str = "system:serviceaccount:fleet-poc:fleet-poc";
const ISSUER: &str = "https://kubernetes.default.svc.cluster.local";

type Vars<'a> = &'a [(&'a str, &'a str)];

fn load_without(drop: &[&str], extra: Vars<'_>) -> Result<Config, ConfigError> {
    let mut map: HashMap<String, String> = HashMap::from([
        (
            "FLEET_DATABASE_URL".to_owned(),
            "postgres://h/db".to_owned(),
        ),
        ("FLEET_TOKEN".to_owned(), TOKEN.to_owned()),
    ]);
    for var in drop {
        map.remove(*var);
    }
    for (var, value) in extra {
        map.insert((*var).to_owned(), (*value).to_owned());
    }
    Config::from_lookup(move |var| map.get(var).cloned())
}

fn load(extra: Vars<'_>) -> Result<Config, ConfigError> {
    load_without(&[], extra)
}

fn scratch(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("fleet-config-startup-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn defaults_reach_the_config_and_an_empty_value_means_unset() {
    for empty in [false, true] {
        let extra: Vec<(&str, &str)> = if empty {
            [
                "FLEET_CLIENT_TOKEN",
                "FLEET_MASTER_KEY_FILE",
                "FLEET_UPDATE_MANIFEST",
                "FLEET_UPDATE_HOST",
                "FLEET_UPDATE_REPO",
                "FLEET_MAX_CI_RETRIES",
                "FLEET_EVENTS_RETENTION_DAYS",
                "FLEET_GITHUB_APP_ID",
                "FLEET_GITHUB_APP_KEY_FILE",
                LISTEN_VAR,
                ENROL_LISTEN_VAR,
                BOXES_IMAGE_VAR,
            ]
            .map(|var| (var, ""))
            .to_vec()
        } else {
            Vec::new()
        };
        let config = load(&extra).unwrap();
        assert_eq!(config.listen.to_string(), "127.0.0.1:7070");
        assert_eq!(config.health_listen.to_string(), "0.0.0.0:7072");
        assert_eq!(config.internal_listen, None);
        assert_eq!(config.enrol_listen, None);
        assert_eq!(config.internal_client, None);
        assert!(config.boxes.is_none());
        assert_eq!(config.token.expose(), TOKEN);
        assert!(config.client_token.is_none());
        assert_eq!(config.model_allowlist, None);
        assert_eq!(config.master_key_file, None);
        assert_eq!(config.update_manifest, None);
        assert_eq!(config.update_source, None);
        assert_eq!(config.update_poll, Duration::from_mins(15));
        assert_eq!(config.max_ci_retries, 0);
        assert_eq!(config.retention, Policy::default());
        assert_eq!(config.retention.events_days(), 90);
        assert_eq!(config.retention_interval, Duration::from_hours(1));
        assert_eq!(config.github_app, None);
        assert_eq!(config.repo_hosts.len(), 1);
        let github = config.repo_hosts.lookup("github.com").unwrap();
        assert_eq!(github.forge, Forge::Github);
        assert_eq!(github.api_base, "https://api.github.com");
        assert!(!github.allow_private);
        assert_eq!(config.repo_hosts, RepoHosts::default());
        assert!(!config.repo_hosts.is_non_default());
    }
    let none = load(&[("FLEET_REPO_HOSTS", "")]).unwrap();
    assert!(none.repo_hosts.is_empty());
    assert_eq!(none.repo_hosts, RepoHosts::none());
    assert!(none.repo_hosts.is_non_default());
}

#[test]
fn overrides_reach_the_config() {
    let other = "fedcba9876543210fedcba9876543210";
    let config = load(&[
        ("FLEET_LISTEN", "127.0.0.1:9000"),
        ("FLEET_HEALTH_LISTEN", "127.0.0.1:9001"),
        ("FLEET_CLIENT_TOKEN", other),
        ("FLEET_MODEL_ALLOWLIST", "claude-opus-4-1,claude-sonnet-4-5"),
        ("FLEET_MASTER_KEY_FILE", "keys/master"),
        ("FLEET_UPDATE_MANIFEST", "/etc/fleet/manifest.json"),
        ("FLEET_MAX_CI_RETRIES", "5"),
        ("FLEET_EVENTS_RETENTION_DAYS", "7"),
        ("FLEET_SUMMARIES_RETENTION_DAYS", "30"),
        ("FLEET_RETENTION_INTERVAL_SECS", "60"),
    ])
    .unwrap();
    assert_eq!(config.listen.port(), 9000);
    assert_eq!(config.health_listen.port(), 9001);
    assert_eq!(config.client_token.unwrap().expose(), other);
    let list = config.model_allowlist.unwrap();
    assert_eq!(list.entries(), ["claude-opus-4-1", "claude-sonnet-4-5"]);
    assert!(list.allows("claude-opus-4-1"));
    assert!(!list.allows("Claude-Opus-4-1"));
    assert_eq!(
        config.master_key_file,
        Some(std::path::absolute("keys/master").unwrap())
    );
    assert_eq!(
        config.update_manifest,
        Some(PathBuf::from("/etc/fleet/manifest.json"))
    );
    assert_eq!(config.max_ci_retries, MAX_CI_RETRIES);
    assert_eq!(config.retention.events_days(), 7);
    assert_eq!(config.retention.summaries_days(), 30);
    assert_eq!(config.retention_interval, Duration::from_mins(1));
    for retries in 0..=MAX_CI_RETRIES {
        let text = retries.to_string();
        let config = load(&[("FLEET_MAX_CI_RETRIES", &text)]).unwrap();
        assert_eq!(config.max_ci_retries, retries);
    }
    for (events, summaries) in [("100", "100"), ("3650", "3650")] {
        load(&[
            ("FLEET_EVENTS_RETENTION_DAYS", events),
            ("FLEET_SUMMARIES_RETENTION_DAYS", summaries),
        ])
        .unwrap();
    }

    let source = load(&[
        ("FLEET_UPDATE_HOST", "forge.example"),
        ("FLEET_UPDATE_REPO", "Acme/fleet"),
    ])
    .unwrap()
    .update_source
    .unwrap();
    assert_eq!(source.host().as_str(), "forge.example");
    assert_eq!(source.repo(), &UpdateRepo::parse("Acme/fleet").unwrap());
    for (value, ok) in [
        ("60", true),
        ("61", true),
        ("900", true),
        ("86399", true),
        ("86400", true),
    ] {
        let config = load(&[("FLEET_UPDATE_POLL_SECS", value)]);
        assert_eq!(config.is_ok(), ok, "{value}");
        assert_eq!(
            config.unwrap().update_poll,
            Duration::from_secs(value.parse().unwrap())
        );
    }

    let app = load(&[
        ("FLEET_GITHUB_APP_ID", "123456"),
        ("FLEET_GITHUB_APP_KEY_FILE", "keys/app.pem"),
        ("FLEET_MASTER_KEY_FILE", "/run/keys"),
        ("FLEET_GITHUB_APP_BOT_NAME", BOT_NAME),
        ("FLEET_GITHUB_APP_BOT_EMAIL", BOT_EMAIL),
        ("FLEET_GITHUB_APP_ACCOUNT", "Acme"),
        ("FLEET_GITHUB_APP_INSTALLATIONS", "4242,7"),
        ("FLEET_GITHUB_APP_REPOS", "acme/widget,ACME/*"),
    ])
    .unwrap()
    .github_app
    .unwrap();
    assert!(app.policy.installation_allowed(4242));
    assert!(app.policy.installation_allowed(7));
    assert!(!app.policy.installation_allowed(8));
    assert!(
        app.policy
            .repo_allowed("https://github.com/acme/anything.git")
    );
    assert!(!app.policy.repo_allowed("other/anything"));
    assert_eq!(app.bot.name(), BOT_NAME);
    assert_eq!(app.bot.email(), BOT_EMAIL);
    assert_eq!(app.app_id, 123_456);
    assert_eq!(app.app_id_text(), "123456");
    assert_eq!(app.key_file, std::path::absolute("keys/app.pem").unwrap());

    let denies_all = load(&[
        ("FLEET_GITHUB_APP_ID", "1"),
        ("FLEET_GITHUB_APP_KEY_FILE", "/k.pem"),
        ("FLEET_MASTER_KEY_FILE", "/run/keys"),
        ("FLEET_GITHUB_APP_BOT_NAME", BOT_NAME),
        ("FLEET_GITHUB_APP_BOT_EMAIL", BOT_EMAIL),
        ("FLEET_GITHUB_APP_ACCOUNT", "acme"),
    ])
    .unwrap()
    .github_app
    .unwrap()
    .policy;
    assert!(!denies_all.installation_allowed(1));
    assert!(!denies_all.repo_allowed("acme/widget"));
}

enum Want {
    Missing(&'static str),
    Var(&'static str, Option<&'static str>),
}

struct Row {
    label: String,
    drop: Vec<&'static str>,
    extra: Vec<(&'static str, &'static str)>,
    want: Want,
    hostile: &'static str,
}

fn row(
    label: &str,
    extra: &[(&'static str, &'static str)],
    var: &'static str,
    reason: Option<&'static str>,
) -> Row {
    Row {
        label: label.to_owned(),
        drop: Vec::new(),
        extra: extra.to_vec(),
        want: Want::Var(var, reason),
        hostile: "",
    }
}

fn app_vars(
    extra: &[(&'static str, &'static str)],
    drop: &[&str],
) -> Vec<(&'static str, &'static str)> {
    let mut vars = vec![
        ("FLEET_GITHUB_APP_ID", "1"),
        ("FLEET_GITHUB_APP_KEY_FILE", "/k.pem"),
        ("FLEET_MASTER_KEY_FILE", "/run/keys"),
        ("FLEET_GITHUB_APP_BOT_NAME", BOT_NAME),
        ("FLEET_GITHUB_APP_BOT_EMAIL", BOT_EMAIL),
        ("FLEET_GITHUB_APP_ACCOUNT", "acme"),
    ];
    vars.retain(|(var, _)| !drop.contains(var));
    vars.extend_from_slice(extra);
    vars
}

fn basic_rows() -> Vec<Row> {
    let rows = vec![
        Row {
            label: "no database url".into(),
            drop: vec!["FLEET_DATABASE_URL"],
            extra: vec![],
            want: Want::Missing("FLEET_DATABASE_URL"),
            hostile: "",
        },
        Row {
            label: "no token".into(),
            drop: vec!["FLEET_TOKEN"],
            extra: vec![],
            want: Want::Missing("FLEET_TOKEN"),
            hostile: "",
        },
        Row {
            label: "empty token".into(),
            drop: vec![],
            extra: vec![("FLEET_TOKEN", "")],
            want: Want::Missing("FLEET_TOKEN"),
            hostile: "",
        },
        row(
            "boxes without the enrol listener",
            &[(BOXES_IMAGE_VAR, IMAGE)],
            BOXES_IMAGE_VAR,
            Some("requires FLEET_ENROL_LISTEN"),
        ),
        row(
            "bad listen",
            &[("FLEET_LISTEN", "nope")],
            "FLEET_LISTEN",
            None,
        ),
        row(
            "bad internal listen",
            &[
                (LISTEN_VAR, "not an address"),
                (INTERNAL_CLIENTS_VAR, CLIENT),
                (INTERNAL_ISSUER_VAR, ISSUER),
            ],
            LISTEN_VAR,
            None,
        ),
        row(
            "summaries below events",
            &[
                ("FLEET_EVENTS_RETENTION_DAYS", "100"),
                ("FLEET_SUMMARIES_RETENTION_DAYS", "99"),
            ],
            "FLEET_SUMMARIES_RETENTION_DAYS",
            Some("at least the events retention days"),
        ),
    ];
    rows
}

fn update_rows() -> Vec<Row> {
    let rows = vec![
        row(
            "update host missing",
            &[("FLEET_UPDATE_REPO", "acme/fleet")],
            "FLEET_UPDATE_HOST",
            Some("required when FLEET_UPDATE_REPO is set"),
        ),
        row(
            "update repo missing",
            &[("FLEET_UPDATE_HOST", "forge.example")],
            "FLEET_UPDATE_REPO",
            Some("required when FLEET_UPDATE_HOST is set"),
        ),
        row(
            "update repo with manifest",
            &[
                ("FLEET_UPDATE_HOST", "forge.example"),
                ("FLEET_UPDATE_REPO", "acme/fleet"),
                ("FLEET_UPDATE_MANIFEST", "/etc/fleet/manifest.json"),
            ],
            "FLEET_UPDATE_REPO",
            Some("FLEET_UPDATE_MANIFEST"),
        ),
        row(
            "poll below the range",
            &[("FLEET_UPDATE_POLL_SECS", "59")],
            "FLEET_UPDATE_POLL_SECS",
            Some("between 60 and 86400"),
        ),
        row(
            "id without key file",
            &[("FLEET_GITHUB_APP_ID", "1")],
            "FLEET_GITHUB_APP_KEY_FILE",
            None,
        ),
        row(
            "empty key file",
            &[
                ("FLEET_GITHUB_APP_ID", "1"),
                ("FLEET_GITHUB_APP_KEY_FILE", ""),
            ],
            "FLEET_GITHUB_APP_KEY_FILE",
            None,
        ),
        row(
            "key file without id",
            &[("FLEET_GITHUB_APP_KEY_FILE", "/k.pem")],
            "FLEET_GITHUB_APP_ID",
            None,
        ),
        row(
            "empty id",
            &[
                ("FLEET_GITHUB_APP_KEY_FILE", "/k.pem"),
                ("FLEET_GITHUB_APP_ID", ""),
            ],
            "FLEET_GITHUB_APP_ID",
            None,
        ),
    ];
    rows
}

fn numeric_rows() -> Vec<Row> {
    let mut rows = Vec::new();
    for bad in ["short", " fedcba9876543210fedcba9876543210", TOKEN] {
        rows.push(row(
            "bad client token",
            &[("FLEET_CLIENT_TOKEN", bad)],
            "FLEET_CLIENT_TOKEN",
            None,
        ));
    }
    for bad in ["6", "-1", "x", "99999999999"] {
        rows.push(row(
            "bad ci retries",
            &[("FLEET_MAX_CI_RETRIES", bad)],
            "FLEET_MAX_CI_RETRIES",
            None,
        ));
    }
    for bad in [
        "86401",
        "0",
        "-1",
        "x",
        "1e3",
        " 900",
        "18446744073709551616",
    ] {
        rows.push(row(
            "bad poll",
            &[("FLEET_UPDATE_POLL_SECS", bad)],
            "FLEET_UPDATE_POLL_SECS",
            None,
        ));
    }
    for value in ["true", "false", "", "1", "zzz-echo-probe"] {
        let mut removed = row(
            "removed profile tools switch",
            &[("FLEET_ALLOW_PROFILE_TOOLS", value)],
            "FLEET_ALLOW_PROFILE_TOOLS",
            Some("ADR-0054"),
        );
        removed.hostile = value;
        rows.push(removed);
    }
    rows
}

fn app_rows() -> Vec<Row> {
    let mut rows = Vec::new();
    for (name, email, want) in [
        (None, Some(BOT_EMAIL), "FLEET_GITHUB_APP_BOT_NAME"),
        (Some(BOT_NAME), None, "FLEET_GITHUB_APP_BOT_EMAIL"),
        (Some(""), Some(BOT_EMAIL), "FLEET_GITHUB_APP_BOT_NAME"),
        (Some(BOT_NAME), Some(""), "FLEET_GITHUB_APP_BOT_EMAIL"),
    ] {
        let mut extra = Vec::new();
        let mut drop = vec!["FLEET_GITHUB_APP_BOT_NAME", "FLEET_GITHUB_APP_BOT_EMAIL"];
        extra.extend(name.map(|n| ("FLEET_GITHUB_APP_BOT_NAME", n)));
        extra.extend(email.map(|e| ("FLEET_GITHUB_APP_BOT_EMAIL", e)));
        let vars = app_vars(&extra, &drop);
        drop.clear();
        rows.push(row("bot identity", &vars, want, None));
    }
    for account in [None, Some("")] {
        let extra: Vec<_> = account
            .map(|a| ("FLEET_GITHUB_APP_ACCOUNT", a))
            .into_iter()
            .collect();
        let vars = app_vars(&extra, &["FLEET_GITHUB_APP_ACCOUNT"]);
        rows.push(row("app account", &vars, "FLEET_GITHUB_APP_ACCOUNT", None));
    }
    for master in [None, Some("")] {
        let extra: Vec<_> = master
            .map(|m| ("FLEET_MASTER_KEY_FILE", m))
            .into_iter()
            .collect();
        let vars = app_vars(&extra, &["FLEET_MASTER_KEY_FILE"]);
        rows.push(row(
            "app without master key",
            &vars,
            "FLEET_MASTER_KEY_FILE",
            None,
        ));
    }
    for (var, value) in [
        ("FLEET_GITHUB_APP_ACCOUNT", "ac me"),
        ("FLEET_GITHUB_APP_INSTALLATIONS", "01"),
        ("FLEET_GITHUB_APP_INSTALLATIONS", "1,"),
        ("FLEET_GITHUB_APP_REPOS", "acme/wid*"),
        ("FLEET_GITHUB_APP_REPOS", "other/widget"),
        ("FLEET_GITHUB_APP_REPOS", "acme/widget\n"),
    ] {
        let vars = app_vars(&[(var, value)], &[var]);
        let mut hostile = row("app allowlist", &vars, var, None);
        hostile.hostile = value;
        rows.push(hostile);
    }
    rows
}

fn refusal_rows() -> Vec<Row> {
    let mut rows = basic_rows();
    rows.extend(update_rows());
    rows.extend(numeric_rows());
    rows.extend(app_rows());
    rows
}

#[test]
fn startup_refusals_name_the_variable_and_never_echo_the_value() {
    let mut problems = Vec::new();
    for case in refusal_rows() {
        let label = &case.label;
        let Err(err) = load_without(&case.drop, &case.extra) else {
            problems.push(format!("{label}: accepted {:?}", case.extra));
            continue;
        };
        let right = match (&case.want, &err) {
            (Want::Missing(want) | Want::Var(want, None), ConfigError::Missing(got)) => got == want,
            (Want::Var(want, reason), ConfigError::Invalid { var, reason: got }) => {
                var == want && reason.is_none_or(|reason| got.contains(reason))
            }
            _ => false,
        };
        if !right {
            problems.push(format!("{label}: refused as {err}"));
        }
        if !case.hostile.is_empty() && err.to_string().contains(case.hostile) {
            problems.push(format!("{label}: echoed the value in {err}"));
        }
    }
    assert_eq!(problems, Vec::<String>::new());
}

#[test]
fn the_credentials_decision_needs_a_key_ring_whenever_rows_exist() {
    assert!(!CredentialsState::resolve(None, false).unwrap().is_enabled());
    let err = CredentialsState::resolve(None, true).unwrap_err();
    assert_eq!(err, CredentialsStartError::RowsWithoutKey);
    assert_eq!(
        err.to_string(),
        "credentials are stored but FLEET_MASTER_KEY_FILE is not set"
    );

    let dir = scratch("keys");
    let good = dir.join("good");
    std::fs::write(&good, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    for rows in [false, true] {
        assert!(
            CredentialsState::resolve(Some(&good), rows)
                .unwrap()
                .is_enabled()
        );
    }
    let missing = CredentialsState::resolve(Some(&dir.join("absent")), false).unwrap_err();
    assert_eq!(
        missing,
        CredentialsStartError::KeyRing(KeyRingError::Missing)
    );
    let secret = "ab".repeat(31);
    let bad = dir.join("bad");
    std::fs::write(&bad, format!("k1:{secret}\n")).unwrap();
    let err = CredentialsState::resolve(Some(&bad), false).unwrap_err();
    assert!(matches!(
        err,
        CredentialsStartError::KeyRing(KeyRingError::BadKeyLength(1))
    ));
    assert!(!err.to_string().contains(&secret));
    assert!(!format!("{err:?}").contains(&secret));
    std::fs::remove_file(&good).unwrap();
    std::fs::remove_file(&bad).unwrap();

    let app = GithubAppConfig {
        app_id: 1,
        key_file: PathBuf::from("/nonexistent/fleet-app-key.pem"),
        bot: BotIdentity::new(BOT_NAME, BOT_EMAIL).unwrap(),
        policy: AppPolicy::parse("acme", None, None).unwrap(),
    };
    assert_eq!(app.load_key().unwrap_err(), AppKeyError::Read);
}

fn full() -> Vec<(&'static str, &'static str)> {
    vec![
        (LISTEN_VAR, INTERNAL_LISTEN),
        (INTERNAL_CLIENTS_VAR, CLIENT),
        (INTERNAL_ISSUER_VAR, ISSUER),
    ]
}

fn full_minus(var: &str) -> Vec<(&'static str, &'static str)> {
    full().into_iter().filter(|(k, _)| *k != var).collect()
}

fn enrol_only() -> Vec<(&'static str, &'static str)> {
    vec![
        (ENROL_LISTEN_VAR, ENROL_LISTEN),
        (INTERNAL_ISSUER_VAR, ISSUER),
    ]
}

#[test]
fn the_internal_and_enrol_listeners_accept_their_identity_group() {
    let config = load(&[]).unwrap();
    assert_eq!(
        (config.internal_listen, config.internal_client),
        (None, None)
    );

    let identity = load(&full()).unwrap().internal_client.unwrap();
    assert_eq!(identity.clients().len(), 1);
    assert!(identity.allows(CLIENT));
    assert_eq!(identity.issuer(), ISSUER);
    assert_eq!(identity.audience(), INTERNAL_AUDIENCE);
    assert_eq!(identity.audience(), "fleet-server");
    assert_eq!(identity.jwks_url().as_str(), DEFAULT_JWKS_URL);
    assert_eq!(identity.ca_file(), PathBuf::from(DEFAULT_CA_FILE));
    assert_eq!(identity.token_file(), PathBuf::from(DEFAULT_TOKEN_FILE));

    let mut paths = full();
    paths.push((INTERNAL_CA_FILE_VAR, "certs/ca.crt"));
    paths.push((INTERNAL_TOKEN_FILE_VAR, "run/token"));
    let identity = load(&paths).unwrap().internal_client.unwrap();
    assert_eq!(
        identity.ca_file(),
        std::path::absolute("certs/ca.crt").unwrap()
    );
    assert_eq!(
        identity.token_file(),
        std::path::absolute("run/token").unwrap()
    );
    let mut empty = full();
    empty.push((INTERNAL_CA_FILE_VAR, ""));
    empty.push((INTERNAL_TOKEN_FILE_VAR, ""));
    let identity = load(&empty).unwrap().internal_client.unwrap();
    assert_eq!(identity.ca_file(), PathBuf::from(DEFAULT_CA_FILE));
    assert_eq!(identity.token_file(), PathBuf::from(DEFAULT_TOKEN_FILE));

    let config = load(&enrol_only()).unwrap();
    assert_eq!(config.internal_listen, None);
    assert_eq!(config.enrol_listen, Some(ENROL_LISTEN.parse().unwrap()));
    let identity = config.internal_client.unwrap();
    assert_eq!(identity.clients().len(), 0);
    assert_eq!(identity.issuer(), ISSUER);
    assert_eq!(identity.jwks_url().as_str(), DEFAULT_JWKS_URL);

    let mut both = full();
    both.push((ENROL_LISTEN_VAR, ENROL_LISTEN));
    let config = load(&both).unwrap();
    assert!(config.internal_listen.is_some());
    assert!(config.enrol_listen.is_some());
    assert_eq!(config.internal_client.unwrap().clients().len(), 1);
}

#[test]
fn an_incomplete_listener_identity_group_is_refused() {
    let no_listener = InternalClientError::NoListener.reason().to_owned();
    let invalid = |var: &'static str, reason: &str| ConfigError::Invalid {
        var,
        reason: reason.to_owned(),
    };
    for (var, value) in [
        (INTERNAL_CLIENTS_VAR, CLIENT),
        (INTERNAL_ISSUER_VAR, ISSUER),
        (INTERNAL_JWKS_URL_VAR, DEFAULT_JWKS_URL),
        (INTERNAL_CA_FILE_VAR, DEFAULT_CA_FILE),
        (INTERNAL_TOKEN_FILE_VAR, DEFAULT_TOKEN_FILE),
    ] {
        assert_eq!(
            load(&[(var, value)]).unwrap_err(),
            invalid(var, &no_listener),
            "{var}"
        );
    }
    assert_eq!(
        load(&full_minus(LISTEN_VAR)).unwrap_err(),
        invalid(INTERNAL_CLIENTS_VAR, &no_listener)
    );
    assert_eq!(
        load(&full_minus(INTERNAL_CLIENTS_VAR)).unwrap_err(),
        ConfigError::Missing(INTERNAL_CLIENTS_VAR)
    );
    assert_eq!(
        load(&full_minus(INTERNAL_ISSUER_VAR)).unwrap_err(),
        ConfigError::Missing(INTERNAL_ISSUER_VAR)
    );
    assert_eq!(
        load(&[(ENROL_LISTEN_VAR, ENROL_LISTEN)]).unwrap_err(),
        ConfigError::Missing(INTERNAL_ISSUER_VAR)
    );
    let mut with_clients = enrol_only();
    with_clients.push((INTERNAL_CLIENTS_VAR, CLIENT));
    assert_eq!(
        load(&with_clients).unwrap_err(),
        invalid(INTERNAL_CLIENTS_VAR, &no_listener)
    );
    assert!(matches!(
        load(&[(INTERNAL_ISSUER_VAR, ISSUER)]).unwrap_err(),
        ConfigError::Invalid {
            var: INTERNAL_ISSUER_VAR,
            ..
        }
    ));
    assert!(
        load(&[
            (ENROL_LISTEN_VAR, "not-an-address"),
            (INTERNAL_ISSUER_VAR, ISSUER)
        ])
        .is_err()
    );
}

const IMAGE: &str = "registry.example.org/fleet/box@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn box_settings_reach_the_config_and_an_override_needs_the_image() {
    let enrol = enrol_only();
    let boxed = |extra: Vars<'_>| {
        let mut vars = enrol.clone();
        vars.extend_from_slice(extra);
        load(&vars)
    };
    assert!(boxed(&[]).unwrap().boxes.is_none());
    let image = IMAGE;
    let on = boxed(&[(BOXES_IMAGE_VAR, image)]).unwrap().boxes.unwrap();
    assert_eq!(on.image().as_str(), image);
    assert_eq!(on.namespace(), "fleet-boxes");
    assert_eq!(on.home_storage_class(), "fleet-box-home");
    assert_eq!(on.scratch_storage_class(), "fleet-box-scratch");

    let set = boxed(&[
        (BOXES_IMAGE_VAR, image),
        (BOXES_NAMESPACE_VAR, "other-boxes"),
        (BOXES_STORAGE_CLASS_VAR, "home-class"),
        (BOXES_SCRATCH_STORAGE_CLASS_VAR, "scratch-class"),
    ])
    .unwrap()
    .boxes
    .unwrap();
    assert_eq!(set.namespace(), "other-boxes");
    assert_eq!(set.home_storage_class(), "home-class");
    assert_eq!(set.scratch_storage_class(), "scratch-class");

    let blank = boxed(&[
        (BOXES_IMAGE_VAR, image),
        (BOXES_NAMESPACE_VAR, ""),
        (BOXES_STORAGE_CLASS_VAR, ""),
        (BOXES_SCRATCH_STORAGE_CLASS_VAR, ""),
    ])
    .unwrap()
    .boxes
    .unwrap();
    assert_eq!(blank.namespace(), "fleet-boxes");
    assert_eq!(blank.home_storage_class(), "fleet-box-home");
    assert_eq!(blank.scratch_storage_class(), "fleet-box-scratch");

    for var in [
        BOXES_NAMESPACE_VAR,
        BOXES_STORAGE_CLASS_VAR,
        BOXES_SCRATCH_STORAGE_CLASS_VAR,
    ] {
        assert_eq!(
            boxed(&[(var, "x")]).unwrap_err(),
            ConfigError::Invalid {
                var,
                reason: "requires FLEET_BOXES_IMAGE".to_owned(),
            }
        );
    }
}
