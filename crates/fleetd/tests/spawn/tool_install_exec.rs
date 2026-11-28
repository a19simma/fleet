//! The install unit wrapper: the in-namespace forwarder, the proxy environment of the install
//! child and the refusals before anything runs. The child is a shell script standing in for mise.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use fleetd::agent_exec::{
    TOOL_INSTALL_ARGS, TOOL_INSTALL_ARGS_UNLOCKED, ToolInstallError, apply_proxy_env,
    exec_tool_install, install_env, run_tool_install,
};
use fleetd::jobsock::{
    JobContext, JobSocket, Limits, Peer, PeerId, ServeFuture, Service, ServiceName, Services,
    TOOL_INSTALL_SLICE, socket_path,
};
use fleetd::tools::{MisePins, MisePinsConfig};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const ID: &str = "job_1";
const LOOPBACK: [u8; 4] = [127, 0, 0, 1];

struct InstallPeer;

impl Peer for InstallPeer {
    fn identity(&self, _: &UnixStream) -> std::io::Result<PeerId> {
        Ok(PeerId {
            pid: 1,
            cgroup: format!("0::/{TOOL_INSTALL_SLICE}/fleet-tool-install@{ID}.service\n"),
        })
    }
}

struct Echo;

impl Service for Echo {
    fn serve(&self, _: JobContext, mut stream: UnixStream) -> ServeFuture<'_> {
        Box::pin(async move {
            let mut buf = [0_u8; 4];
            if stream.read_exact(&mut buf).await.is_ok() {
                let _ = stream.write_all(&buf).await;
            }
        })
    }
}

fn run_dir() -> TempDir {
    let dir = TempDir::new().unwrap();
    fs::DirBuilder::new()
        .mode(0o750)
        .create(dir.path().join(ID))
        .unwrap();
    dir
}

fn script(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("fake-mise");
    fs::write(&path, format!("#!/bin/bash\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn ephemeral() -> SocketAddr {
    SocketAddr::from((LOOPBACK, 0))
}

#[test]
fn the_child_gets_install_without_locked_and_the_forwarder_proxy_env() {
    let dir = run_dir();
    let out = dir.path().join("seen");
    let program = script(
        dir.path(),
        &format!(
            "printf '%s|%s|%s|%s|%s|%s\\n' \"$*\" \"$HTTPS_PROXY\" \"$http_proxy\" \"${{NO_PROXY-unset}}\" \"${{ALL_PROXY-unset}}\" \"$https_proxy\" > {}\nexit 7",
            out.display()
        ),
    );
    let code = run_tool_install(dir.path(), ID, &program, ephemeral()).unwrap();
    assert_eq!(code, 7);
    let seen = fs::read_to_string(&out).unwrap();
    let fields: Vec<&str> = seen.trim_end().split('|').collect();
    assert_eq!(fields[0], TOOL_INSTALL_ARGS_UNLOCKED.join(" "));
    assert_eq!(TOOL_INSTALL_ARGS_UNLOCKED, ["install"]);
    assert!(fields[1].starts_with("http://127.0.0.1:"), "{seen}");
    assert_eq!(fields[1], fields[2]);
    assert_eq!(fields[1], fields[5]);
    assert_eq!(&fields[3..5], ["unset", "unset"]);
}

#[test]
fn a_lockfile_in_the_job_directory_turns_locked_on() {
    let dir = run_dir();
    fs::write(dir.path().join(ID).join("mise.lock"), "").unwrap();
    let out = dir.path().join("seen");
    let program = script(
        dir.path(),
        &format!("printf '%s' \"$*\" > {}", out.display()),
    );
    assert_eq!(
        run_tool_install(dir.path(), ID, &program, ephemeral()).unwrap(),
        0
    );
    assert_eq!(
        fs::read_to_string(&out).unwrap(),
        TOOL_INSTALL_ARGS.join(" ")
    );
    assert_eq!(TOOL_INSTALL_ARGS, ["install", "--locked"]);
}

#[test]
fn the_proxy_env_overrides_the_four_urls_and_removes_the_bypass_variables() {
    let mut command = Command::new("true");
    for name in [
        "HTTPS_PROXY",
        "http_proxy",
        "NO_PROXY",
        "ALL_PROXY",
        "all_proxy",
    ] {
        command.env(name, "stale");
    }
    apply_proxy_env(&mut command, "http://127.0.0.1:9");
    let env: std::collections::BTreeMap<String, Option<String>> = command
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|v| v.to_string_lossy().into_owned()),
            )
        })
        .collect();
    for name in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        assert_eq!(env[name].as_deref(), Some("http://127.0.0.1:9"), "{name}");
    }
    for name in ["NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy"] {
        assert_eq!(env.get(name), Some(&None), "{name}");
    }
}

#[test]
fn a_port_in_use_fails_before_the_child_runs() {
    let dir = run_dir();
    let taken = std::net::TcpListener::bind(ephemeral()).unwrap();
    let ran = dir.path().join("ran");
    let program = script(dir.path(), &format!("touch {}", ran.display()));
    let err = run_tool_install(dir.path(), ID, &program, taken.local_addr().unwrap()).unwrap_err();
    assert_eq!(err, ToolInstallError::Listen(std::io::ErrorKind::AddrInUse));
    assert!(!ran.exists());
}

#[test]
fn a_missing_program_reports_exec() {
    let dir = run_dir();
    let err =
        run_tool_install(dir.path(), ID, &dir.path().join("absent"), ephemeral()).unwrap_err();
    assert_eq!(err, ToolInstallError::Exec(std::io::ErrorKind::NotFound));
}

#[test]
fn a_bad_id_is_refused_before_any_listener() {
    let dir = run_dir();
    let program = script(dir.path(), "exit 0");
    for id in ["", "..", "a/b", "a b", "job\n1"] {
        let err = run_tool_install(dir.path(), id, &program, ephemeral()).unwrap_err();
        assert_eq!(err, ToolInstallError::InvalidId, "{id:?}");
    }
}

#[test]
fn no_pins_still_refuse_a_binary_owned_by_another_uid_and_start_nothing() {
    let dir = run_dir();
    let ran = dir.path().join("ran");
    let program = script(dir.path(), &format!("touch {}", ran.display()));
    let err = exec_tool_install(dir.path(), ID, &program, None, u32::MAX - 1);
    assert_eq!(err, ToolInstallError::Unverified);
    assert!(!ran.exists());
}

#[test]
fn an_unverifiable_binary_is_refused_and_never_run() {
    let dir = run_dir();
    let ran = dir.path().join("ran");
    let program = script(dir.path(), &format!("touch {}", ran.display()));
    let pins = MisePins::new(MisePinsConfig {
        version: Some("2025.1.1".to_owned()),
        sha256: Some("0".repeat(64)),
        signature_path: Some(dir.path().join("sig")),
        public_key_path: Some(dir.path().join("key")),
    })
    .unwrap();
    let err = exec_tool_install(dir.path(), ID, &program, Some(&pins), 0);
    assert_eq!(err, ToolInstallError::Unverified);
    assert_eq!(err.to_string(), "bundled mise failed verification");
    assert!(!ran.exists());
}

#[test]
fn an_invalid_id_beats_the_binary_check() {
    let dir = run_dir();
    let program = script(dir.path(), "exit 0");
    assert_eq!(
        exec_tool_install(dir.path(), "a/b", &program, None, 0),
        ToolInstallError::InvalidId
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_install_child_reaches_the_egress_proxy_through_the_forwarder() {
    let dir = run_dir();
    let mut services = Services::new();
    services.insert(ServiceName::EgressProxy, Arc::new(Echo));
    let socket = JobSocket::bind(
        &socket_path(dir.path(), ID).unwrap(),
        ID,
        services,
        Arc::new(InstallPeer),
        Limits::default(),
    )
    .unwrap();
    let out = dir.path().join("reply");
    let program = script(
        dir.path(),
        &format!(
            "hp=${{HTTPS_PROXY#http://}}\nexec 3<>/dev/tcp/${{hp%:*}}/${{hp##*:}}\nprintf ping >&3\nread -r -n 4 -t 10 reply <&3\nprintf '%s' \"$reply\" > {}",
            out.display()
        ),
    );
    let root = dir.path().to_path_buf();
    let code = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::task::spawn_blocking(move || run_tool_install(&root, ID, &program, ephemeral())),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(code, 0);
    assert_eq!(fs::read_to_string(&out).unwrap(), "ping");
    assert_eq!(socket.rejected(), 0);
}

fn run_binary(config: &str, id: &str) -> (Option<i32>, String, String) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, config).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fleetd"))
        .arg("--config")
        .arg(&path)
        .args(["tool-install-exec", id, "--run-dir"])
        .arg(dir.path())
        .env_clear()
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_missing_bundled_mise_is_unverified_with_a_fixed_message() {
    let dir = run_dir();
    let err = exec_tool_install(dir.path(), ID, &dir.path().join("absent"), None, 0);
    assert_eq!(err, ToolInstallError::Unverified);
    assert_eq!(err.to_string(), "bundled mise failed verification");
}

#[test]
fn the_install_env_keeps_only_what_mise_needs_and_pins_the_config_search() {
    let os = |text: &str| std::ffi::OsString::from(text);
    let vars = [
        ("HOME", "/h"),
        ("MISE_SAFE", "1"),
        ("MISE_DATA_DIR", "/d"),
        ("MISE_CONFIG_FILE", "/run/fleet/j/mise.toml"),
        ("PATH", "/evil"),
        ("LD_PRELOAD", "/x.so"),
        ("MISE_ENV", "evil"),
        ("MISE_GLOBAL_CONFIG_FILE", "/evil"),
    ]
    .map(|(name, value)| (os(name), os(value)));
    let job = Path::new("/run/fleet/j");
    let env = install_env(vars, job);
    let get = |name: &str| env.get(&os(name)).map(|v| v.to_string_lossy().into_owned());
    assert_eq!(get("HOME").as_deref(), Some("/h"));
    assert_eq!(get("MISE_SAFE").as_deref(), Some("1"));
    assert_eq!(get("MISE_DATA_DIR").as_deref(), Some("/d"));
    assert_eq!(get("PATH").as_deref(), Some("/usr/local/bin:/usr/bin:/bin"));
    assert_eq!(get("MISE_GLOBAL_CONFIG_FILE").as_deref(), Some("/dev/null"));
    assert_eq!(get("MISE_SYSTEM_CONFIG_FILE").as_deref(), Some("/dev/null"));
    assert_eq!(get("MISE_CEILING_PATHS").as_deref(), Some("/run/fleet/j"));
    assert_eq!(
        get("MISE_TRUSTED_CONFIG_PATHS").as_deref(),
        Some("/run/fleet/j/mise.toml")
    );
    assert_eq!(get("LD_PRELOAD"), None);
    assert_eq!(get("MISE_ENV"), None);
}

#[test]
fn the_child_runs_in_a_cleared_environment() {
    let dir = run_dir();
    let out = dir.path().join("seen");
    let program = script(
        dir.path(),
        &format!(
            "printf '%s|%s' \"${{CARGO_HOME-unset}}\" \"$MISE_CEILING_PATHS\" > {}",
            out.display()
        ),
    );
    assert_eq!(
        run_tool_install(dir.path(), ID, &program, ephemeral()).unwrap(),
        0
    );
    let seen = fs::read_to_string(&out).unwrap();
    assert!(seen.starts_with("unset|"), "{seen}");
    assert!(seen.ends_with(ID), "{seen}");
}

#[test]
fn a_symlinked_lockfile_does_not_turn_locked_on() {
    let dir = run_dir();
    let real = dir.path().join("real.lock");
    fs::write(&real, "").unwrap();
    std::os::unix::fs::symlink(&real, dir.path().join(ID).join("mise.lock")).unwrap();
    let out = dir.path().join("seen");
    let program = script(
        dir.path(),
        &format!("printf '%s' \"$*\" > {}", out.display()),
    );
    run_tool_install(dir.path(), ID, &program, ephemeral()).unwrap();
    assert_eq!(fs::read_to_string(&out).unwrap(), "install");
}

#[test]
fn the_subcommand_refuses_a_bad_id_and_a_partial_pin_table() {
    let (code, _, stderr) = run_binary("", "bad-id");
    assert_eq!(code, Some(2));
    assert_eq!(stderr, "fleetd tool-install-exec: job id is not valid\n");
    let (code, _, stderr) = run_binary("[mise]\nversion = \"2025.1.1\"\n", ID);
    assert_eq!(code, Some(2));
    assert_eq!(
        stderr,
        "fleetd tool-install-exec: mise pin sha256 is missing\n"
    );
}

#[test]
fn the_subcommand_refuses_pins_whose_binary_is_not_the_bundled_one() {
    let config = format!(
        "[mise]\nversion = \"2025.1.1\"\nsha256 = \"{}\"\nsignature_path = \"/nonexistent/sig\"\npublic_key_path = \"/nonexistent/key\"\n",
        "0".repeat(64)
    );
    let (code, _, stderr) = run_binary(&config, ID);
    assert_eq!(code, Some(2));
    assert_eq!(
        stderr,
        "fleetd tool-install-exec: bundled mise failed verification\n"
    );
}
