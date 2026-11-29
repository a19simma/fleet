//! Runs `fleet box logins`, `remove`, `set-mode` and `fanout status` against an in-process `FleetLogins`
//! stub: the usage columns follow the four old ones, a removal prints how to delete the files,
//! and a refused or invalid name ends with fixed text.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use clap::Parser;
use fleet_cli::{Cli, CliError, run_with};
use fleet_proto::v1::fleet_logins_server::{FleetLogins, FleetLoginsServer};
use fleet_proto::v1::{
    ClaudeLoginInfo, FanoutMode, FanoutTargetInfo, ListLoginFanoutReply, ListLoginFanoutRequest,
    ListLoginsReply, ListLoginsRequest, LoginFanoutInfo, LoginState, PlanLoginRemovalReply,
    PlanLoginRemovalRequest, RemoveLoginReply, RemoveLoginRequest, ReportLoginRequest,
    SetLoginModeRequest, SyncLoginsReply, SyncLoginsRequest,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

const API_TOKEN: &str = "user-api-token-0123456789";

#[derive(Clone, Default)]
struct Stub {
    removed: Arc<Mutex<Vec<String>>>,
    planned: Arc<Mutex<Vec<String>>>,
    kept: Vec<String>,
    old_server: bool,
    forced: Arc<Mutex<Vec<bool>>>,
    modes: Arc<Mutex<Vec<(String, i32)>>>,
    refuse: Option<tonic::Code>,
    refuse_text: Option<&'static str>,
}

#[tonic::async_trait]
impl FleetLogins for Stub {
    async fn report_login(
        &self,
        _: Request<ReportLoginRequest>,
    ) -> Result<Response<ClaudeLoginInfo>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn list_logins(
        &self,
        _: Request<ListLoginsRequest>,
    ) -> Result<Response<ListLoginsReply>, Status> {
        Ok(Response::new(ListLoginsReply {
            logins: vec![ClaudeLoginInfo {
                name: "work".to_owned(),
                state: LoginState::Ready.into(),
                created_at_ms: 1,
                active_jobs: 2,
                jobs_24h: 7,
                tokens_24h: 12_345,
                cost_24h_usd: 1.5,
                ..ClaudeLoginInfo::default()
            }],
            default_login: "work".to_owned(),
        }))
    }

    async fn sync_logins(
        &self,
        _: Request<SyncLoginsRequest>,
    ) -> Result<Response<SyncLoginsReply>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn remove_login(
        &self,
        request: Request<RemoveLoginRequest>,
    ) -> Result<Response<RemoveLoginReply>, Status> {
        if let Some(code) = self.refuse {
            return Err(Status::new(
                code,
                self.refuse_text
                    .unwrap_or("client-visible text that must not be echoed"),
            ));
        }
        let request = request.into_inner();
        assert!(request.confirm, "the CLI never removes without confirm");
        self.removed.lock().unwrap().push(request.name);
        self.forced.lock().unwrap().push(request.force);
        Ok(Response::new(if self.kept.is_empty() {
            RemoveLoginReply {
                boxes: vec!["sbx-1".to_owned(), "sbx-2".to_owned()],
                kept: Vec::new(),
                removed: true,
            }
        } else {
            RemoveLoginReply {
                boxes: vec!["sbx-1".to_owned()],
                kept: self.kept.clone(),
                removed: request.force,
            }
        }))
    }

    async fn plan_login_removal(
        &self,
        request: Request<PlanLoginRemovalRequest>,
    ) -> Result<Response<PlanLoginRemovalReply>, Status> {
        if self.old_server {
            return Err(Status::unimplemented("unknown method"));
        }
        if let Some(code) = self.refuse {
            return Err(Status::new(
                code,
                self.refuse_text
                    .unwrap_or("client-visible text that must not be echoed"),
            ));
        }
        self.planned.lock().unwrap().push(request.into_inner().name);
        Ok(Response::new(PlanLoginRemovalReply {
            boxes: vec!["sbx-1".to_owned(), "sbx-2".to_owned()],
        }))
    }

    async fn set_login_cap(
        &self,
        _: Request<fleet_proto::v1::SetLoginCapRequest>,
    ) -> Result<Response<ClaudeLoginInfo>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn set_login_mode(
        &self,
        request: Request<SetLoginModeRequest>,
    ) -> Result<Response<ClaudeLoginInfo>, Status> {
        if let Some(code) = self.refuse {
            return Err(Status::new(
                code,
                self.refuse_text
                    .unwrap_or("client-visible text that must not be echoed"),
            ));
        }
        let request = request.into_inner();
        self.modes
            .lock()
            .unwrap()
            .push((request.name, request.mode));
        Ok(Response::new(ClaudeLoginInfo::default()))
    }

    async fn list_login_fanout(
        &self,
        _: Request<ListLoginFanoutRequest>,
    ) -> Result<Response<ListLoginFanoutReply>, Status> {
        Ok(Response::new(ListLoginFanoutReply {
            logins: vec![
                LoginFanoutInfo {
                    name: "work".to_owned(),
                    mode: FanoutMode::InteractiveFanout.into(),
                    login_box: "sbx-aaaaaa".to_owned(),
                    expires_at_ms: Some(1_700_000_000_000),
                    derive_failures: 1,
                    targets: vec![FanoutTargetInfo {
                        r#box: "sbx-bbbbbb".to_owned(),
                        expires_at_ms: 1_700_000_000_000,
                        pushed_at_ms: 1_699_990_000_000,
                    }],
                },
                LoginFanoutInfo {
                    name: "plain".to_owned(),
                    mode: FanoutMode::SetupToken.into(),
                    ..LoginFanoutInfo::default()
                },
            ],
        }))
    }
}

async fn run_box(
    stub: Stub,
    extra: &[&str],
) -> Result<(Result<(), CliError>, String), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetLoginsServer::new(stub))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let mut argv = vec!["fleet", "--server", &url, "box", "logins"];
    argv.extend_from_slice(extra);
    let parsed = Cli::try_parse_from(argv)?;
    let env: HashMap<String, String> =
        HashMap::from([("FLEET_CLIENT_TOKEN".to_owned(), API_TOKEN.to_owned())]);
    let mut out = Vec::new();
    let result = run_with(
        parsed,
        move |var| env.get(var).cloned(),
        false,
        &mut b"".as_slice(),
        &mut out,
    )
    .await;
    Ok((result, String::from_utf8_lossy(&out).into_owned()))
}

#[tokio::test]
async fn the_list_keeps_the_four_old_columns_and_adds_the_usage_after_them()
-> Result<(), Box<dyn std::error::Error>> {
    let (result, out) = run_box(Stub::default(), &[]).await?;
    result.unwrap();
    let mut lines = out.lines();
    assert_eq!(
        lines.next(),
        Some("name\tstate\tchecked\texpires\tactive\tjobs_24h\ttokens_24h\tcost_24h_usd")
    );
    assert_eq!(lines.next(), Some("work\tready\t-\t-\t2\t7\t12345\t1.50"));
    Ok(())
}

#[tokio::test]
async fn remove_with_yes_deletes_on_every_box_and_names_them()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub::default();
    let (result, out) = run_box(stub.clone(), &["remove", "work", "--yes"]).await?;
    result.unwrap();
    assert_eq!(*stub.removed.lock().unwrap(), vec!["work".to_owned()]);
    assert!(out.contains("on sbx-1, sbx-2"), "{out}");
    assert!(out.contains("removed login work"), "{out}");
    assert!(!out.contains("files stay"), "{out}");
    assert!(out.contains("revoke the token at the provider"), "{out}");
    assert!(out.contains("not a secure erase"), "{out}");
    assert_eq!(*stub.forced.lock().unwrap(), vec![false]);
    Ok(())
}

#[tokio::test]
async fn remove_against_an_old_server_refuses_before_any_removal_call()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub {
        old_server: true,
        ..Stub::default()
    };
    let (result, out) = run_box(stub.clone(), &["remove", "work", "--yes"]).await?;
    let text = result.unwrap_err().to_string();
    assert!(text.contains("server too old, upgrade"), "{text}");
    assert!(!out.contains("removed login"), "{out}");
    assert_eq!(stub.planned.lock().unwrap().len(), 0);
    assert_eq!(stub.removed.lock().unwrap().len(), 0);
    Ok(())
}

#[tokio::test]
async fn remove_with_force_removes_the_row_and_says_the_files_stay()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub {
        kept: vec!["own-1".to_owned()],
        ..Stub::default()
    };
    let (result, out) = run_box(stub.clone(), &["remove", "work", "--yes", "--force"]).await?;
    result.unwrap();
    assert!(out.contains("kept the files on own-1"), "{out}");
    assert!(out.contains("removed login work"), "{out}");
    assert!(
        out.contains("the files stay on the boxes listed above"),
        "{out}"
    );
    assert_eq!(*stub.forced.lock().unwrap(), vec![true]);
    Ok(())
}

#[tokio::test]
async fn remove_with_force_but_no_yes_is_a_usage_error_before_any_request()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub::default();
    let parsed = run_box(stub.clone(), &["remove", "work", "--force"]).await;
    assert!(parsed.is_err());
    assert_eq!(stub.planned.lock().unwrap().len(), 0);
    Ok(())
}

#[tokio::test]
async fn remove_maps_a_late_job_and_a_late_store_failure_to_fixed_text()
-> Result<(), Box<dyn std::error::Error>> {
    for (code, needle) in [
        (tonic::Code::Aborted, "files may already be deleted"),
        (tonic::Code::DataLoss, "files may already be deleted"),
    ] {
        let stub = Stub {
            refuse: Some(code),
            ..Stub::default()
        };
        let (result, _) = run_box(stub, &["remove", "work", "--yes"]).await?;
        let text = result.unwrap_err().to_string();
        assert!(text.contains(needle), "{text}");
        assert!(!text.contains("client-visible"), "{text}");
    }
    Ok(())
}

#[tokio::test]
async fn remove_without_yes_lists_the_boxes_and_deletes_nothing()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub::default();
    let (result, out) = run_box(stub.clone(), &["remove", "work"]).await?;
    let text = result.unwrap_err().to_string();
    assert!(text.contains("run again with --yes"), "{text}");
    assert!(out.contains("login work: delete"), "{out}");
    assert!(out.contains("sbx-1, sbx-2"), "{out}");
    assert_eq!(stub.planned.lock().unwrap().len(), 1);
    assert_eq!(stub.removed.lock().unwrap().len(), 0);
    Ok(())
}

#[tokio::test]
async fn remove_reports_the_boxes_that_kept_their_files_and_fails()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub {
        kept: vec!["own-1".to_owned()],
        ..Stub::default()
    };
    let (result, out) = run_box(stub, &["remove", "work", "--yes"]).await?;
    let text = result.unwrap_err().to_string();
    assert!(text.contains("login kept"), "{text}");
    assert!(out.contains("kept the files on own-1"), "{out}");
    assert!(!out.contains("removed login"), "{out}");
    Ok(())
}

#[tokio::test]
async fn remove_of_a_login_with_active_jobs_ends_with_fixed_text()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub {
        refuse: Some(tonic::Code::FailedPrecondition),
        ..Stub::default()
    };
    let (result, _) = run_box(stub.clone(), &["remove", "work", "--yes"]).await?;
    let text = result.unwrap_err().to_string();
    assert!(text.contains("queued or running jobs"), "{text}");
    assert!(!text.contains("client-visible"), "{text}");
    assert_eq!(stub.removed.lock().unwrap().len(), 0);
    Ok(())
}

#[tokio::test]
async fn remove_of_an_unknown_or_foreign_login_ends_with_fixed_text()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub {
        refuse: Some(tonic::Code::NotFound),
        ..Stub::default()
    };
    let (result, out) = run_box(stub, &["remove", "other"]).await?;
    let text = result.unwrap_err().to_string();
    assert!(text.contains("you have no login of that name"), "{text}");
    assert!(!text.contains("client-visible"), "{text}");
    assert_eq!(out.len(), 0);
    Ok(())
}

#[tokio::test]
async fn remove_refuses_a_name_that_is_not_a_login_name_before_any_request()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub::default();
    let (result, _) = run_box(stub.clone(), &["remove", "Bad/Name"]).await?;
    assert!(matches!(result, Err(CliError::Usage(_))));
    assert_eq!(stub.removed.lock().unwrap().len(), 0);
    Ok(())
}

#[tokio::test]
async fn set_mode_sends_the_name_and_the_mode() -> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub::default();
    let (result, out) = run_box(
        stub.clone(),
        &["set-mode", "work", "--mode", "interactive-fanout"],
    )
    .await?;
    result.unwrap();
    assert_eq!(
        *stub.modes.lock().unwrap(),
        vec![("work".to_owned(), i32::from(FanoutMode::InteractiveFanout))]
    );
    assert!(
        out.contains("login work is in interactive-fanout mode"),
        "{out}"
    );
    Ok(())
}

#[tokio::test]
async fn set_mode_refusal_ends_with_fixed_text() -> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub {
        refuse: Some(tonic::Code::FailedPrecondition),
        ..Stub::default()
    };
    let (result, out) =
        run_box(stub, &["set-mode", "work", "--mode", "interactive-fanout"]).await?;
    let text = result.unwrap_err().to_string();
    assert!(text.contains("interactive fan-out is off"), "{text}");
    assert!(!text.contains("client-visible"), "{text}");
    assert_eq!(out.len(), 0);
    Ok(())
}

#[tokio::test]
async fn fanout_status_prints_mode_expiry_last_push_and_failures_per_login()
-> Result<(), Box<dyn std::error::Error>> {
    let (result, out) = run_box(Stub::default(), &["fanout", "status"]).await?;
    result.unwrap();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "login\tmode\tlogin_box\texpires\tfailures");
    assert!(
        lines[1].starts_with("work\tinteractive-fanout\tsbx-aaaaaa\t2023-11-14"),
        "{out}"
    );
    assert!(lines[1].ends_with("\t1"), "{out}");
    assert_eq!(lines[2], "  box\texpires\tlast_push");
    assert!(lines[3].starts_with("  sbx-bbbbbb\t2023-11-14"), "{out}");
    assert_eq!(lines[4], "plain\tsetup-token\t-\t-\t0");
    Ok(())
}

#[tokio::test]
async fn remove_names_an_old_cli_when_the_server_wants_confirm()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub {
        refuse: Some(tonic::Code::InvalidArgument),
        refuse_text: Some(fleet_proto::ERR_LOGIN_CONFIRM_NEEDED),
        ..Stub::default()
    };
    let (result, _) = run_box(stub, &["remove", "work", "--yes"]).await?;
    let text = result.unwrap_err().to_string();
    assert!(text.contains("upgrade the CLI"), "{text}");
    assert!(!text.contains("login name"), "{text}");
    Ok(())
}

#[tokio::test]
async fn remove_keeps_the_login_name_text_for_any_other_invalid_argument()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub {
        refuse: Some(tonic::Code::InvalidArgument),
        ..Stub::default()
    };
    let (result, _) = run_box(stub, &["remove", "work", "--yes"]).await?;
    let text = result.unwrap_err().to_string();
    assert!(text.contains("refused the login name"), "{text}");
    Ok(())
}
