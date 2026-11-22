//! fleet-server refuses to start when the internal listener is on without a client allowlist
//! (ADR-0082), selects the Catalog conversion dry run only for its one exact form and warns about
//! a set `FLEET_REPO_HOSTS` before it reaches the database, all through the real binary. No test
//! needs Postgres: the database URL points at a closed port, and the positive controls fail only
//! there.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code asserts by panicking"
)]

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(60);

fn start(clients: Option<&str>) -> (bool, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fleet-server"));
    command
        .env_clear()
        .env("RUST_LOG", "info")
        .env("FLEET_DATABASE_URL", "postgres://127.0.0.1:1/db")
        .env("FLEET_TOKEN", "0123456789abcdef0123456789abcdef")
        .env("FLEET_LISTEN", "127.0.0.1:0")
        .env("FLEET_HEALTH_LISTEN", "127.0.0.1:0")
        .env("FLEET_INTERNAL_LISTEN", "127.0.0.1:0")
        .env(
            "FLEET_INTERNAL_ISSUER",
            "https://kubernetes.default.svc.cluster.local",
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(clients) = clients {
        command.env("FLEET_INTERNAL_CLIENTS", clients);
    }
    let mut child = command.spawn().unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > DEADLINE {
            child.kill().unwrap();
            panic!("fleet-server did not exit");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    let mut text = String::from_utf8(out.stdout).unwrap();
    text.push_str(&String::from_utf8(out.stderr).unwrap());
    (out.status.success(), text)
}

#[test]
fn startup_refuses_listener_with_empty_allowlist() {
    let (ok, empty) = start(Some(""));
    assert!(!ok, "{empty}");
    assert!(
        empty.contains(
            "FLEET_INTERNAL_CLIENTS is invalid: must list at least one client when \
             FLEET_INTERNAL_LISTEN is set"
        ),
        "{empty}"
    );
    assert!(!empty.contains("fleet-server started"), "{empty}");

    let (ok, unset) = start(None);
    assert!(!ok, "{unset}");
    assert!(
        unset.contains("FLEET_INTERNAL_CLIENTS is required and must not be empty"),
        "{unset}"
    );

    let (ok, control) = start(Some("system:serviceaccount:fleet:fleet-poc"));
    assert!(!ok, "{control}");
    assert!(control.contains("fleet-server failed"), "{control}");
    assert!(!control.contains("FLEET_INTERNAL_CLIENTS"), "{control}");
}

fn run_binary(args: &[&str], extra: &[(&str, &str)]) -> (Option<i32>, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fleet-server"));
    command
        .args(args)
        .env_clear()
        .env("RUST_LOG", "info")
        .env("FLEET_DATABASE_URL", "postgres://127.0.0.1:1/db")
        .env("FLEET_TOKEN", "0123456789abcdef0123456789abcdef")
        .env("FLEET_LISTEN", "127.0.0.1:0")
        .env("FLEET_HEALTH_LISTEN", "127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (var, value) in extra {
        command.env(var, value);
    }
    let mut child = command.spawn().unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > DEADLINE {
            child.kill().unwrap();
            panic!("fleet-server did not exit");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    let mut text = String::from_utf8(out.stdout).unwrap();
    text.push_str(&String::from_utf8(out.stderr).unwrap());
    (out.status.code(), text)
}

#[test]
fn only_the_exact_dry_run_form_of_catalog_convert_reaches_the_database() {
    for refused in [
        &["admin", "catalog-convert"][..],
        &["admin", "catalog-convert", "--apply"],
        &["admin", "catalog-convert", "--dry-run", "x"],
        &["admin", "--dry-run", "catalog-convert"],
        &["admin", "Catalog-Convert", "--dry-run"],
    ] {
        let (code, text) = run_binary(refused, &[]);
        assert_eq!(code, Some(2), "{refused:?}: {text}");
        assert!(
            text.contains("usage: fleet-server admin"),
            "{refused:?}: {text}"
        );
    }
    let (code, text) = run_binary(&["admin", "catalog-convert", "--dry-run"], &[]);
    assert_ne!(code, Some(2), "{text}");
    assert!(!text.contains("usage:"), "{text}");
}

#[test]
fn a_set_repo_hosts_variable_warns_once_before_the_database_is_reached() {
    let (code, set) = run_binary(&[], &[("FLEET_REPO_HOSTS", "")]);
    assert_ne!(code, Some(0), "{set}");
    assert_eq!(set.matches("FLEET_REPO_HOSTS is set").count(), 1, "{set}");
    assert!(set.contains("git_hosts rows replace it"), "{set}");
    let (_, unset) = run_binary(&[], &[]);
    assert_eq!(unset.matches("FLEET_REPO_HOSTS").count(), 0, "{unset}");
    assert!(unset.contains("fleet-server failed"), "{unset}");
}
