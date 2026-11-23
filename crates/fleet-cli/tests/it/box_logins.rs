//! Runs `fleet box logins` and `fleet box logins remove` against an in-process `FleetLogins`
//! stub: the usage columns follow the four old ones, a removal prints how to delete the files,
//! and a refused or invalid name ends with fixed text.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use clap::Parser;
use fleet_cli::{Cli, CliError, run_with};
use fleet_proto::v1::fleet_logins_server::{FleetLogins, FleetLoginsServer};
use fleet_proto::v1::{
    ClaudeLoginInfo, ListLoginsReply, ListLoginsRequest, LoginState, RemoveLoginReply,
    RemoveLoginRequest, ReportLoginRequest, SyncLoginsReply, SyncLoginsRequest,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

const API_TOKEN: &str = "user-api-token-0123456789";

#[derive(Clone, Default)]
struct Stub {
    removed: Arc<Mutex<Vec<String>>>,
    refuse: Option<tonic::Code>,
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
                "client-visible text that must not be echoed",
            ));
        }
        self.removed.lock().unwrap().push(request.into_inner().name);
        Ok(Response::new(RemoveLoginReply {}))
    }

    async fn set_login_cap(
        &self,
        _: Request<fleet_proto::v1::SetLoginCapRequest>,
    ) -> Result<Response<ClaudeLoginInfo>, Status> {
        Err(Status::unimplemented("not used"))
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
async fn remove_sends_the_name_and_says_how_to_delete_the_files()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub::default();
    let (result, out) = run_box(stub.clone(), &["remove", "work"]).await?;
    result.unwrap();
    assert_eq!(*stub.removed.lock().unwrap(), vec!["work".to_owned()]);
    assert!(out.contains("removed login work"), "{out}");
    assert!(out.contains("rm -rf ~/.claude-logins/work"), "{out}");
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
