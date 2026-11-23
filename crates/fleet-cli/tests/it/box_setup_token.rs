//! `fleet box setup` setup-token flags: the value never rides argv, a missing or empty variable
//! and a terminal stdin are refused with fixed text, and the two sources exclude each other.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::HashMap;

use clap::Parser;
use fleet_cli::{Cli, CliError, run_with_tty};

const CANARY: &str = "sk-ant-oat01-canary_argv_0123456789";
const API_TOKEN: &str = "user-api-token-0123456789";

async fn run_setup(
    extra: &[&str],
    vars: &[(&str, &str)],
    tty: bool,
    stdin: &[u8],
) -> (Result<(), CliError>, String) {
    let mut argv = vec![
        "fleet",
        "--server",
        "http://127.0.0.1:9",
        "box",
        "setup",
        "--login",
        "work",
    ];
    argv.extend_from_slice(extra);
    let parsed = Cli::try_parse_from(argv).unwrap();
    let mut env: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    env.insert("FLEET_CLIENT_TOKEN".to_owned(), API_TOKEN.to_owned());
    let mut out = Vec::new();
    let mut input = stdin;
    let result = run_with_tty(
        parsed,
        move |var| env.get(var).cloned(),
        false,
        false,
        tty,
        &mut input,
        &mut out,
    )
    .await;
    (result, String::from_utf8_lossy(&out).into_owned())
}

fn refusal(result: &Result<(), CliError>) -> String {
    result.as_ref().unwrap_err().to_string()
}

#[tokio::test]
async fn a_token_on_argv_is_refused_and_the_value_is_never_printed() {
    for form in [
        vec![format!("--token={CANARY}")],
        vec!["--token".to_owned(), CANARY.to_owned()],
    ] {
        let extra: Vec<&str> = form.iter().map(String::as_str).collect();
        let (result, out) = run_setup(&extra, &[], false, b"").await;
        let text = refusal(&result);
        assert!(text.contains("command line"), "{text}");
        assert!(!text.contains(CANARY), "{text}");
        assert!(!format!("{result:?}").contains(CANARY));
        assert!(!out.contains(CANARY), "{out}");
    }
}

#[test]
fn the_two_token_sources_exclude_each_other() {
    let err = Cli::try_parse_from([
        "fleet",
        "box",
        "setup",
        "--login",
        "work",
        "--token-env",
        "A",
        "--token-stdin",
    ])
    .map(|_| ())
    .unwrap_err();
    assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
}

#[tokio::test]
async fn an_unset_or_empty_variable_is_refused_without_naming_a_value() {
    for vars in [
        vec![],
        vec![("SETUP_TOKEN", "")],
        vec![("SETUP_TOKEN", "  ")],
    ] {
        let (result, out) = run_setup(&["--token-env", "SETUP_TOKEN"], &vars, false, b"").await;
        let text = refusal(&result);
        assert_ne!(text, "");
        assert!(out.is_empty(), "{out}");
    }
}

#[tokio::test]
async fn a_malformed_variable_value_is_refused_with_fixed_text() {
    let bad = format!("{CANARY} with spaces");
    let (result, out) = run_setup(
        &["--token-env", "SETUP_TOKEN"],
        &[("SETUP_TOKEN", &bad)],
        false,
        b"",
    )
    .await;
    let text = refusal(&result);
    assert!(!text.contains(CANARY), "{text}");
    assert!(!out.contains(CANARY), "{out}");
}

#[tokio::test]
async fn a_token_on_a_terminal_stdin_is_refused_before_reading() {
    let (result, out) = run_setup(&["--token-stdin"], &[], true, CANARY.as_bytes()).await;
    let text = refusal(&result);
    assert!(!text.contains(CANARY), "{text}");
    assert!(!out.contains(CANARY), "{out}");
}

#[test]
fn the_token_flags_need_a_login() {
    for flag in [vec!["--token-stdin"], vec!["--token-env", "A"]] {
        let mut argv = vec!["fleet", "box", "setup"];
        argv.extend(flag);
        let err = Cli::try_parse_from(argv).map(|_| ()).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }
}
