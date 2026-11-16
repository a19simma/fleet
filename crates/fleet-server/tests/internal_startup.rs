//! fleet-server refuses to start when the internal listener is on without a client allowlist
//! (ADR-0073), through the real binary and its configuration path. No test needs Postgres: the
//! database URL points at a closed port, and the positive control fails only there.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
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
