//! Runs `fleet box create|delete|list` against an in-process `FleetManagedBoxes` stub that
//! records every request and answers a scripted reply or status.
//!
//! A refusal, a hostile argument and a failed write each exit non-zero with fixed text and leave
//! stdout empty. A server message never reaches the terminal and a control character in a server
//! field is stripped.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use clap::Parser;
use fleet_cli::{Cli, CliError, run_with};
use fleet_proto::v1::fleet_managed_boxes_server::{FleetManagedBoxes, FleetManagedBoxesServer};
use fleet_proto::v1::{
    CreateManagedBoxRequest, DeleteManagedBoxRequest, ListManagedBoxesReply,
    ListManagedBoxesRequest, ManagedBoxInfo,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Code, Request, Response, Status};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Script<T> = Arc<Mutex<Option<Result<T, Status>>>>;

const API_TOKEN: &str = "user-api-token-0123456789";
const MARKER: &str = "zqxmark";

fn info(id: u64, user: u64, state: &str) -> ManagedBoxInfo {
    ManagedBoxInfo {
        id,
        owner_user_id: user,
        name: format!("sbx-{id}"),
        state: state.to_owned(),
        created_at: "2026-11-20 10:00:00+00".to_owned(),
        ready_at: None,
        last_activity_at: "2026-11-20 10:00:00+00".to_owned(),
        retire_reason: None,
    }
}

#[derive(Default, Clone)]
struct Stub {
    create: Script<ManagedBoxInfo>,
    delete: Script<ManagedBoxInfo>,
    list: Script<Vec<ManagedBoxInfo>>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Stub {
    fn note(&self, line: String) {
        self.seen.lock().unwrap().push(line);
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

fn check(request: &Request<impl Sized>) -> Result<(), Status> {
    let expected = format!("Bearer {API_TOKEN}");
    match request.metadata().get("authorization") {
        Some(v) if v.as_bytes() == expected.as_bytes() => Ok(()),
        _ => Err(Status::unauthenticated("bad token")),
    }
}

fn scripted<T: Clone>(script: &Script<T>) -> Result<T, Status> {
    script
        .lock()
        .map_err(|_| Status::internal("poisoned"))?
        .clone()
        .unwrap_or_else(|| Err(Status::internal("no script")))
}

#[tonic::async_trait]
impl FleetManagedBoxes for Stub {
    async fn create_managed_box(
        &self,
        request: Request<CreateManagedBoxRequest>,
    ) -> Result<Response<ManagedBoxInfo>, Status> {
        check(&request)?;
        self.note(format!("create {}", request.get_ref().user_id));
        scripted(&self.create).map(Response::new)
    }

    async fn delete_managed_box(
        &self,
        request: Request<DeleteManagedBoxRequest>,
    ) -> Result<Response<ManagedBoxInfo>, Status> {
        check(&request)?;
        self.note(format!("delete {}", request.get_ref().id));
        scripted(&self.delete).map(Response::new)
    }

    async fn list_managed_boxes(
        &self,
        request: Request<ListManagedBoxesRequest>,
    ) -> Result<Response<ListManagedBoxesReply>, Status> {
        check(&request)?;
        self.note("list".to_owned());
        scripted(&self.list).map(|boxes| Response::new(ListManagedBoxesReply { boxes }))
    }
}

async fn serve(stub: Stub) -> Result<String, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetManagedBoxesServer::new(stub))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    Ok(url)
}

struct BrokenPipe;

impl std::io::Write for BrokenPipe {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("closed"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::other("closed"))
    }
}

async fn cli(url: &str, args: &[&str]) -> (Result<(), CliError>, String) {
    let mut out = Vec::new();
    let result = cli_into(url, args, &mut out).await;
    (result, String::from_utf8_lossy(&out).into_owned())
}

async fn cli_into(url: &str, args: &[&str], out: &mut impl std::io::Write) -> Result<(), CliError> {
    let mut full = vec!["fleet", "--server", url];
    full.extend_from_slice(args);
    let Ok(parsed) = Cli::try_parse_from(full) else {
        return Err(CliError::Usage("parse".into()));
    };
    let env: HashMap<String, String> =
        HashMap::from([("FLEET_CLIENT_TOKEN".to_owned(), API_TOKEN.to_owned())]);
    run_with(
        parsed,
        move |var| env.get(var).cloned(),
        false,
        &mut b"".as_slice(),
        out,
    )
    .await
}

fn refusal(result: Result<(), CliError>) -> (u8, String) {
    let err = result.unwrap_err();
    (err.exit_code(), err.to_string())
}

#[tokio::test]
async fn create_sends_the_user_id_and_prints_the_row() -> TestResult {
    let stub = Stub::default();
    *stub.create.lock().unwrap() = Some(Ok(info(4, 9, "starting")));
    let url = serve(stub.clone()).await?;
    let (res, out) = cli(&url, &["box", "create", "--for", "9"]).await;
    res?;
    assert_eq!(
        out,
        "4\tsbx-4\t9\tstarting\t2026-11-20 10:00:00+00\t-\t2026-11-20 10:00:00+00\t-\n"
    );
    assert_eq!(stub.seen(), ["create 9"]);
    Ok(())
}

#[tokio::test]
async fn delete_sends_the_box_id_and_prints_the_final_row() -> TestResult {
    let stub = Stub::default();
    let mut gone = info(4, 9, "gone");
    gone.retire_reason = Some("deleted".to_owned());
    *stub.delete.lock().unwrap() = Some(Ok(gone));
    let url = serve(stub.clone()).await?;
    let (res, out) = cli(&url, &["box", "delete", "4"]).await;
    res?;
    assert!(out.starts_with("4\tsbx-4\t9\tgone\t"), "{out}");
    assert!(out.ends_with("\tdeleted\n"), "{out}");
    assert_eq!(stub.seen(), ["delete 4"]);
    Ok(())
}

#[tokio::test]
async fn list_prints_the_header_and_one_line_per_box() -> TestResult {
    let stub = Stub::default();
    let mut ready = info(5, 2, "ready");
    ready.ready_at = Some("2026-11-20 10:01:00+00".to_owned());
    *stub.list.lock().unwrap() = Some(Ok(vec![info(4, 9, "starting"), ready]));
    let url = serve(stub.clone()).await?;
    let (res, out) = cli(&url, &["box", "list"]).await;
    res?;
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert_eq!(
        lines[0],
        "id\tname\tuser\tstate\tcreated\tready\tlast_activity\tretired"
    );
    assert!(lines[2].contains("\t2026-11-20 10:01:00+00\t"), "{out}");
    assert_eq!(stub.seen(), ["list"]);
    Ok(())
}

#[tokio::test]
async fn an_empty_list_prints_only_the_header() -> TestResult {
    let stub = Stub::default();
    *stub.list.lock().unwrap() = Some(Ok(vec![]));
    let url = serve(stub).await?;
    let (res, out) = cli(&url, &["box", "list"]).await;
    res?;
    assert_eq!(out.lines().count(), 1);
    Ok(())
}

#[tokio::test]
async fn hostile_ids_are_refused_before_any_request() -> TestResult {
    let stub = Stub::default();
    let url = serve(stub.clone()).await?;
    for bad in [
        "",
        "0",
        "-1",
        "+1",
        " 1",
        "1 ",
        "1\n",
        "1\r\n",
        "1\u{85}",
        "1\u{2028}",
        "0x10",
        "1e3",
        "९",
        "9223372036854775808",
        "18446744073709551615",
        "abc",
        "1/2",
        "1\\2",
    ] {
        let creates = ["box", "create", "--for", bad];
        let deletes = ["box", "delete", bad];
        for args in [creates.as_slice(), deletes.as_slice()] {
            let (res, out) = cli(&url, args).await;
            assert_eq!(out, "", "{bad:?}");
            let (_, text) = refusal(res);
            assert!(bad.is_empty() || !text.contains(bad), "{bad:?}");
        }
    }
    assert_eq!(stub.seen().len(), 0);
    Ok(())
}

#[tokio::test]
async fn each_status_maps_to_fixed_text_and_hides_the_server_message() -> TestResult {
    let cases = [
        (
            Code::PermissionDenied,
            "an admin API token is required to manage boxes",
        ),
        (
            Code::FailedPrecondition,
            "managed boxes are off on this server",
        ),
        (Code::NotFound, "no such user or box"),
        (Code::AlreadyExists, "the user already has a box"),
        (Code::ResourceExhausted, "no free box slot"),
        (Code::Aborted, "another box operation is running, retry"),
        (
            Code::Unavailable,
            "the server or the cluster is unavailable",
        ),
        (Code::Internal, "the request failed"),
    ];
    for (code, text) in cases {
        let stub = Stub::default();
        *stub.create.lock().unwrap() = Some(Err(Status::new(code, MARKER)));
        let url = serve(stub).await?;
        let (res, out) = cli(&url, &["box", "create", "--for", "9"]).await;
        assert_eq!(out, "");
        let (exit, shown) = refusal(res);
        assert_ne!(exit, 0);
        assert!(shown.contains(text), "{code:?}: {shown}");
        assert!(!shown.contains(MARKER), "{code:?}: {shown}");
    }
    Ok(())
}

#[tokio::test]
async fn control_characters_in_server_fields_are_stripped() -> TestResult {
    let stub = Stub::default();
    let mut hostile = info(4, 9, "starting\u{1b}[31m\nfake\trow");
    hostile.name = "sbx-4\r\nforged".to_owned();
    *stub.list.lock().unwrap() = Some(Ok(vec![hostile]));
    let url = serve(stub).await?;
    let (res, out) = cli(&url, &["box", "list"]).await;
    res?;
    assert_eq!(out.lines().count(), 2, "{out:?}");
    assert!(!out.contains('\u{1b}'));
    Ok(())
}

#[tokio::test]
async fn a_failed_write_is_an_io_error() -> TestResult {
    let stub = Stub::default();
    *stub.list.lock().unwrap() = Some(Ok(vec![]));
    let url = serve(stub).await?;
    let err = cli_into(&url, &["box", "list"], &mut BrokenPipe)
        .await
        .unwrap_err();
    assert!(matches!(err, CliError::Io(_)));
    Ok(())
}
