//! Runs `fleet box backup`, `backup list`, `backup purge` and `fleet box restore` against an
//! in-process `FleetBoxBackups` stub: each command prints the stored backup, and each refusal the
//! contract promises ends with fixed text that never echoes the server message.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use clap::Parser;
use fleet_cli::{Cli, CliError, run_with};
use fleet_core::box_backup::BOX_BACKUP_KEY_OFF_TEXT;
use fleet_proto::v1::fleet_box_backups_server::{FleetBoxBackups, FleetBoxBackupsServer};
use fleet_proto::v1::fleet_my_box_server::{FleetMyBox, FleetMyBoxServer};
use fleet_proto::v1::{
    AddMyBoxRequest, BoxBackupInfo, GetMyBoxRequest, ListBoxBackupsReply, ListBoxBackupsRequest,
    ListMyBoxesReply, ListMyBoxesRequest, MyBoxInfo, PurgeBoxBackupsReply, PurgeBoxBackupsRequest,
    RestoreBoxBackupRequest, StartBoxBackupRequest,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Code, Request, Response, Status};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const API_TOKEN: &str = "user-api-token-0123456789";
const LEAK: &str = "server text that must not be echoed";

fn stored(id: u64, size_bytes: u64) -> BoxBackupInfo {
    BoxBackupInfo {
        id,
        box_name: "work".to_owned(),
        created_at_ms: 1_700_000_000_000,
        size_bytes,
    }
}

#[derive(Clone, Default)]
struct Stub {
    refuse: Option<Status>,
    asked: Arc<Mutex<Vec<String>>>,
}

fn record(asked: &Mutex<Vec<String>>, line: String) {
    asked.lock().unwrap().push(line);
}

impl Stub {
    fn note(&self, line: String) -> Result<(), Status> {
        record(&self.asked, line);
        self.refuse.clone().map_or(Ok(()), Err)
    }
}

#[tonic::async_trait]
impl FleetBoxBackups for Stub {
    async fn start_box_backup(
        &self,
        request: Request<StartBoxBackupRequest>,
    ) -> Result<Response<BoxBackupInfo>, Status> {
        self.note(format!("start {}", request.into_inner().box_name))?;
        Ok(Response::new(stored(7, 2048)))
    }

    async fn list_box_backups(
        &self,
        request: Request<ListBoxBackupsRequest>,
    ) -> Result<Response<ListBoxBackupsReply>, Status> {
        self.note(format!("list {}", request.into_inner().box_name))?;
        Ok(Response::new(ListBoxBackupsReply {
            backups: vec![stored(7, 2048), stored(5, 900)],
        }))
    }

    async fn restore_box_backup(
        &self,
        request: Request<RestoreBoxBackupRequest>,
    ) -> Result<Response<BoxBackupInfo>, Status> {
        let request = request.into_inner();
        self.note(format!(
            "restore {} {:?}",
            request.box_name, request.backup_id
        ))?;
        Ok(Response::new(stored(request.backup_id.unwrap_or(7), 2048)))
    }

    async fn purge_box_backups(
        &self,
        request: Request<PurgeBoxBackupsRequest>,
    ) -> Result<Response<PurgeBoxBackupsReply>, Status> {
        self.note(format!("purge {}", request.into_inner().box_name))?;
        Ok(Response::new(PurgeBoxBackupsReply { removed: 3 }))
    }
}

#[tonic::async_trait]
impl FleetMyBox for Stub {
    async fn add_my_box(&self, _: Request<AddMyBoxRequest>) -> Result<Response<MyBoxInfo>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_my_box(&self, _: Request<GetMyBoxRequest>) -> Result<Response<MyBoxInfo>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn list_my_boxes(
        &self,
        _: Request<ListMyBoxesRequest>,
    ) -> Result<Response<ListMyBoxesReply>, Status> {
        Ok(Response::new(ListMyBoxesReply {
            boxes: vec![MyBoxInfo {
                name: "work".to_owned(),
                state: "ready".to_owned(),
                ..MyBoxInfo::default()
            }],
        }))
    }
}

async fn run_box(
    stub: Stub,
    tail: &[&str],
) -> Result<(Result<(), CliError>, String), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetBoxBackupsServer::new(stub.clone()))
            .add_service(FleetMyBoxServer::new(stub))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let mut argv = vec!["fleet", "--server", &url, "box"];
    argv.extend_from_slice(tail);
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

#[expect(clippy::panic, reason = "test code asserts by panicking")]
fn refused(result: Result<(), CliError>) -> &'static str {
    match result {
        Err(CliError::Refused(text)) => text,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn a_backup_of_the_only_box_prints_id_created_and_size() -> TestResult {
    let stub = Stub::default();
    let (result, out) = run_box(stub.clone(), &["backup"]).await?;
    result.unwrap();
    assert_eq!(*stub.asked.lock().unwrap(), vec!["start work"]);
    assert_eq!(
        out,
        "stored backup 7 of work, 2023-11-14 22:13 UTC, 2.0 KiB\n"
    );
    Ok(())
}

#[tokio::test]
async fn list_prints_one_row_per_backup_newest_first() -> TestResult {
    let stub = Stub::default();
    let (result, out) = run_box(stub.clone(), &["backup", "list", "work"]).await?;
    result.unwrap();
    assert_eq!(*stub.asked.lock().unwrap(), vec!["list work"]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "id\tcreated\tsize");
    assert!(lines[1].starts_with("7\t"), "{out}");
    assert!(lines[1].ends_with("\t2.0 KiB"), "{out}");
    assert!(lines[2].starts_with("5\t"), "{out}");
    assert!(lines[2].ends_with("\t900 B"), "{out}");
    Ok(())
}

#[tokio::test]
async fn restore_takes_the_latest_unless_an_id_is_named() -> TestResult {
    let stub = Stub::default();
    let (result, out) = run_box(stub.clone(), &["restore", "work"]).await?;
    result.unwrap();
    assert!(out.starts_with("restored backup 7 of work"), "{out}");
    let (result, out) = run_box(stub.clone(), &["restore", "work", "--from", "5"]).await?;
    result.unwrap();
    assert!(out.starts_with("restored backup 5 of work"), "{out}");
    assert_eq!(
        *stub.asked.lock().unwrap(),
        vec!["restore work None", "restore work Some(5)"]
    );
    Ok(())
}

#[tokio::test]
async fn purge_prints_how_many_backups_went() -> TestResult {
    let stub = Stub::default();
    let (result, out) = run_box(stub.clone(), &["backup", "purge", "old-box"]).await?;
    result.unwrap();
    assert_eq!(*stub.asked.lock().unwrap(), vec!["purge old-box"]);
    assert_eq!(out, "removed 3 backups of old-box\n");
    Ok(())
}

#[tokio::test]
async fn a_busy_box_refuses_the_backup_in_fixed_text() -> TestResult {
    let stub = Stub {
        refuse: Some(Status::new(Code::FailedPrecondition, LEAK)),
        ..Stub::default()
    };
    let (result, out) = run_box(stub, &["backup", "work"]).await?;
    let text = refused(result);
    assert!(
        text.starts_with("backup refused: the box is busy"),
        "{text}"
    );
    assert!(!text.contains(LEAK));
    assert_eq!(out.len(), 0);
    Ok(())
}

#[tokio::test]
async fn another_users_box_is_refused_like_an_unknown_one() -> TestResult {
    let stub = Stub {
        refuse: Some(Status::new(Code::NotFound, LEAK)),
        ..Stub::default()
    };
    let (result, _) = run_box(stub, &["backup", "someone-elses"]).await?;
    let text = refused(result);
    assert_eq!(text, "backup refused: you have no such box");
    assert!(!text.contains("someone-elses"));
    Ok(())
}

#[tokio::test]
async fn a_server_without_a_backup_key_says_so() -> TestResult {
    let stub = Stub {
        refuse: Some(Status::new(
            Code::FailedPrecondition,
            BOX_BACKUP_KEY_OFF_TEXT,
        )),
        ..Stub::default()
    };
    let (result, _) = run_box(stub, &["restore", "work"]).await?;
    assert_eq!(
        refused(result),
        "box backup is not configured on this server"
    );
    Ok(())
}
