//! Runs the fake and passes its output through the real fleetd parsers, so a parser change fails here.

#[cfg(test)]
mod tests {
    use std::io::{self, BufReader, Cursor};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use fake_claude::{Config, McpPipe, McpServer, McpSpawn, run};
    use fleetd::ask::init_reports_failure;
    use fleetd::ask_mcp::{AskTransport, ExchangeFuture, serve};
    use fleetd::auth_signal::{AuthSignal, classify};
    use fleetd::login::{Check, classify as login_classify};
    use serde_json::{Value, json};

    type Log = Arc<Mutex<Vec<String>>>;

    struct Transport(Log);

    impl AskTransport for Transport {
        fn call(&self, request: Vec<u8>) -> ExchangeFuture<'_> {
            let text = String::from_utf8_lossy(&request).into_owned();
            let reply = if text.contains("\"op\":\"submit\"") {
                json!({"status": "ok", "ask_id": "ask-1"})
            } else {
                json!({"status": "done", "text": "the user chose a"})
            };
            self.0.lock().expect("log").push(text);
            Box::pin(std::future::ready(Ok(
                serde_json::to_vec(&reply).expect("json")
            )))
        }
    }

    struct PeerSpawn(Log);

    impl McpSpawn for PeerSpawn {
        fn open(&self, _server: &McpServer) -> io::Result<McpPipe> {
            let (client, server) = UnixStream::pair()?;
            let reader = BufReader::new(client.try_clone()?);
            let log = Arc::clone(&self.0);
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                runtime.block_on(async {
                    server.set_nonblocking(true).expect("nonblocking");
                    let stream = tokio::net::UnixStream::from_std(server).expect("stream");
                    let (read, write) = stream.into_split();
                    let _ = serve(
                        tokio::io::BufReader::new(read),
                        write,
                        &Transport(log),
                        Duration::from_secs(30),
                    )
                    .await;
                });
            });
            Ok(McpPipe {
                reader: Box::new(reader),
                writer: Box::new(client),
                child: None,
            })
        }
    }

    struct Rig {
        dir: tempfile::TempDir,
        asks: Log,
        config: Config,
    }

    impl Rig {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let work = dir.path().join("work");
            std::fs::create_dir_all(&work).expect("work dir");
            let hook = dir.path().join("hook.sh");
            std::fs::write(
                &hook,
                format!(
                    "#!/bin/sh\necho \"$2\" >> {0}/hooks.log\ncat >> {0}/hooks.log\n",
                    dir.path().display()
                ),
            )
            .expect("hook script");
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            let asks = Log::default();
            let config = Config {
                scenario_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scenarios"),
                hook_program: hook,
                config_dir: dir.path().join("claude"),
                cwd: work,
                env_token: false,
                login_ttl_ms: 3_600_000,
                poll_every: Duration::from_millis(10),
                wait_limit: Duration::from_secs(5),
                spawn: Box::new(PeerSpawn(Arc::clone(&asks))),
            };
            Self { dir, asks, config }
        }

        fn run(&self, args: &[&str], stdin: &str) -> (i32, String, String) {
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run(
                &self.config,
                &args,
                &mut Cursor::new(stdin.to_owned()),
                &mut out,
                &mut err,
            );
            (
                code,
                String::from_utf8(out).expect("utf8"),
                String::from_utf8(err).expect("utf8"),
            )
        }

        fn print(&self, prompt: &str, extra: &[&str]) -> (i32, Vec<String>) {
            let mut args = vec!["-p", prompt, "--output-format", "stream-json", "--verbose"];
            args.extend_from_slice(extra);
            let (code, out, _) = self.run(&args, "");
            (code, out.lines().map(str::to_owned).collect())
        }

        fn hooks_log(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("hooks.log")).unwrap_or_default()
        }
    }

    fn now_ms() -> u64 {
        let elapsed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock");
        u64::try_from(elapsed.as_millis()).expect("ms")
    }

    fn session_of(lines: &[String]) -> String {
        let init: Value = serde_json::from_str(lines.first().expect("init")).expect("json");
        init["session_id"].as_str().expect("session").to_owned()
    }

    #[test]
    fn a_login_then_status_ready_and_a_scenario_run_pass_the_fleetd_parsers() {
        let rig = Rig::new();
        let (code, version, _) = rig.run(&["--version"], "");
        assert_eq!(
            (code, version.lines().next()),
            (0, Some("2.1.289 (Claude Code)"))
        );

        let (code, out, _) = rig.run(&["auth", "login"], "pasted-code\n");
        assert_eq!(code, 0, "{out}");
        let creds: Value = serde_json::from_slice(
            &std::fs::read(rig.config.config_dir.join(".credentials.json")).expect("credentials"),
        )
        .expect("json");
        let oauth = &creds["claudeAiOauth"];
        assert!(oauth["accessToken"].is_string() && oauth["expiresAt"].is_u64());
        assert_eq!(oauth["subscriptionType"], "max");
        assert!(oauth["scopes"].as_array().is_some_and(|s| !s.is_empty()));
        let (code, status, _) = rig.run(&["auth", "status"], "");
        assert!(matches!(
            login_classify(Some(code), status.as_bytes(), now_ms()),
            Check::Ready {
                expires_at_ms: Some(_)
            }
        ));

        let (code, lines) = rig.print("hello [[fake:smoke-success]]", &[]);
        assert_eq!(code, 0);
        assert!(lines.iter().all(|line| classify(line.as_bytes()).is_none()));
        let hooks = rig.hooks_log();
        for event in ["SessionStart", "UserPromptSubmit", "Stop", "SessionEnd"] {
            assert!(hooks.contains(event), "{event} in {hooks}");
        }
    }

    #[test]
    fn the_ask_scenario_drives_the_real_mcp_server_and_reports_it_connected() {
        let rig = Rig::new();
        let config = r#"{"mcpServers":{"fleet_ask":{"type":"stdio","command":"fleetd","args":["ask-mcp"],"env":{"FLEET_JOB_ID":"j1"}}}}"#;
        let (code, lines) = rig.print(
            "ask [[fake:ask]]",
            &[
                "--mcp-config",
                config,
                "--strict-mcp-config",
                "--allowedTools",
                "mcp__fleet_ask",
            ],
        );
        assert_eq!(code, 0, "{lines:?}");
        let init: Value = serde_json::from_str(&lines[0]).expect("json");
        assert_eq!(init["mcp_servers"][0]["status"], "connected");
        assert!(!init_reports_failure(lines[0].as_bytes()));
        let answer = lines
            .iter()
            .find(|line| line.contains("tool_result"))
            .expect("tool result");
        assert!(answer.contains("the user chose a"), "{answer}");
        let asks = rig.asks.lock().expect("log").join("\n");
        assert!(asks.contains("\"kind\":\"decision\""), "{asks}");
        assert!(rig.hooks_log().contains("PostToolUse"));
    }

    #[test]
    fn a_401_run_is_classified_unauthorized_and_resumes_after_a_new_login() {
        let rig = Rig::new();
        let (code, lines) = rig.print("go [[fake:401]]", &[]);
        assert_eq!(code, 1);
        let signals: Vec<_> = lines.iter().map(|line| classify(line.as_bytes())).collect();
        assert_eq!(signals.last(), Some(&Some(AuthSignal::Unauthorized)));
        assert!(signals.contains(&Some(AuthSignal::Hint)));
        let session = session_of(&lines);

        let (code, _, _) = rig.run(&["auth", "login"], "again\n");
        assert_eq!(code, 0);
        let (code, resumed) = rig.print("continue", &["--resume", &session]);
        assert_eq!(code, 0, "{resumed:?}");
        assert_eq!(session_of(&resumed), session);
        assert!(
            resumed
                .iter()
                .all(|line| classify(line.as_bytes()) != Some(AuthSignal::Unauthorized))
        );
    }

    #[test]
    fn an_unknown_flag_is_refused_with_no_output() {
        let rig = Rig::new();
        let (code, out, err) = rig.run(
            &["-p", "x", "--output-format", "stream-json", "--bogus"],
            "",
        );
        assert_eq!((code, out.len()), (2, 0));
        assert!(err.contains("unknown option '--bogus'"), "{err}");
    }

    #[test]
    fn an_expired_login_reads_as_auth_failed() {
        let mut rig = Rig::new();
        rig.config.login_ttl_ms = 0;
        assert_eq!(rig.run(&["auth", "login"], "code\n").0, 0);
        let (code, status, _) = rig.run(&["auth", "status"], "");
        assert_eq!(
            login_classify(Some(code), status.as_bytes(), now_ms() + 1000),
            Check::AuthFailed
        );
        assert!(
            Path::new(&rig.config.config_dir)
                .join(".credentials.json")
                .exists()
        );
    }
}
