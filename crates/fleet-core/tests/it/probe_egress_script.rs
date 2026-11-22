//! Runs `deploy/boxes/probe-egress.sh` locally. The script spawns children and binds nothing,
//! the tests bind loopback listeners, so they live in their own binary. No test reaches a
//! cluster: every target is loopback or an unresolvable name.

use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BASE_NAMES: [&str; 12] = [
    "PROBE_RFC1918_HOST",
    "PROBE_RFC1918_PORT",
    "PROBE_NODE_HOST",
    "PROBE_NODE_PORT",
    "PROBE_API_HOST",
    "PROBE_API_PORT",
    "PROBE_SERVER_HOST",
    "PROBE_SERVER_DENIED_PORT",
    "PROBE_SERVER_ALLOWED_PORT",
    "PROBE_REGISTRY_HOST",
    "PROBE_LOGIN_HOST",
    "PROBE_API_MODEL_HOST",
];

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../deploy/boxes/probe-egress.sh")
}

fn run(args: &[&str], vars: &[(&str, &str)]) -> Result<Output, Box<dyn std::error::Error>> {
    let mut command = Command::new("bash");
    command.arg(script()).args(args).env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    for (name, value) in vars {
        command.env(name, value);
    }
    Ok(command.output()?)
}

fn complete() -> Vec<(&'static str, &'static str)> {
    let mut vars: Vec<(&'static str, &'static str)> = BASE_NAMES
        .iter()
        .map(|name| {
            (
                *name,
                if name.ends_with("HOST") {
                    "127.0.0.1"
                } else {
                    "1"
                },
            )
        })
        .collect();
    vars.extend([
        ("PROBE_PEER_POD_HOST", "127.0.0.1"),
        ("PROBE_PEER_POD_PORT", "1"),
        ("PROBE_PEER_POD_LIVE", "1"),
        ("PROBE_IPV6_HOST", "::1"),
        ("PROBE_IPV6_PORT", "1"),
        ("PROBE_IPV6_LIVE", "1"),
    ]);
    vars
}

fn without(name: &str) -> Vec<(&'static str, &'static str)> {
    complete().into_iter().filter(|(n, _)| *n != name).collect()
}

fn with(name: &'static str, value: &'static str) -> Vec<(&'static str, &'static str)> {
    let mut vars = without(name);
    vars.push((name, value));
    vars
}

#[test]
fn the_script_is_executable_like_its_siblings() -> TestResult {
    let mode = std::fs::metadata(script())?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o755);
    Ok(())
}

#[test]
fn a_dry_run_with_every_variable_makes_no_connection() -> TestResult {
    let out = run(&["--dry-run"], &complete())?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(String::from_utf8(out.stdout)?.contains("no connection made"));
    Ok(())
}

#[test]
fn a_missing_variable_exits_64_and_names_it() -> TestResult {
    for name in [
        "PROBE_RFC1918_HOST",
        "PROBE_PEER_POD_HOST",
        "PROBE_IPV6_HOST",
    ] {
        let out = run(&["--dry-run"], &without(name))?;
        assert_eq!(out.status.code(), Some(64), "{name}: {out:?}");
        assert!(String::from_utf8(out.stderr)?.contains(name));
    }
    Ok(())
}

#[test]
fn a_bad_timeout_exits_2() -> TestResult {
    for value in ["0", "five", "-1", "1.5"] {
        let out = run(&[], &with("PROBE_TIMEOUT", value))?;
        assert_eq!(out.status.code(), Some(2), "{value}: {out:?}");
        assert!(String::from_utf8(out.stderr)?.contains("PRECONDITION ABSENT"));
    }
    Ok(())
}

#[test]
fn an_unattested_liveness_check_exits_2() -> TestResult {
    for name in ["PROBE_PEER_POD_LIVE", "PROBE_IPV6_LIVE"] {
        let out = run(&[], &with(name, "0"))?;
        assert_eq!(out.status.code(), Some(2), "{name}: {out:?}");
        assert!(String::from_utf8(out.stderr)?.contains(name));
    }
    Ok(())
}

#[test]
fn a_fast_refusal_and_a_probe_error_are_told_apart() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let open = listener.local_addr()?.port().to_string();
    let closed = {
        let spare = TcpListener::bind("127.0.0.1:0")?;
        spare.local_addr()?.port().to_string()
    };
    let mut vars = without("PROBE_RFC1918_PORT");
    vars.retain(|(n, _)| {
        !matches!(
            *n,
            "PROBE_REGISTRY_HOST" | "PROBE_NODE_HOST" | "PROBE_NODE_PORT"
        )
    });
    let open: &'static str = Box::leak(open.into_boxed_str());
    let closed: &'static str = Box::leak(closed.into_boxed_str());
    vars.extend([
        ("PROBE_RFC1918_PORT", closed),
        ("PROBE_REGISTRY_HOST", "127.0.0.1"),
        ("PROBE_REGISTRY_PORT", open),
        ("PROBE_NODE_HOST", "no-such-host.invalid"),
        ("PROBE_NODE_PORT", "1"),
        ("PROBE_TIMEOUT", "3"),
    ]);
    let out = run(&[], &vars)?;
    assert_ne!(out.status.code(), Some(0), "{out:?}");
    let stdout = String::from_utf8(out.stdout)?;
    assert!(
        stdout.contains("FAIL refused  rfc1918: got refused (reachable"),
        "{stdout}"
    );
    assert!(
        stdout.contains("FAIL refused  node-ip: probe error"),
        "{stdout}"
    );
    drop(listener);
    Ok(())
}

#[test]
fn no_x86_only_cpu_flag_gates_the_run() -> TestResult {
    let text = std::fs::read_to_string(script())?;
    assert!(!text.contains("/proc/cpuinfo"));
    assert!(!text.contains("PROBE_SKIP_GUEST_CHECK"));
    Ok(())
}
