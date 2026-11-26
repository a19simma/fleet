//! Runs `fleet box add` against an in-process `FleetMyBox` stub. A fresh add prints the new
//! box; an `ALREADY_EXISTS` answer prints the existing box and exits 0.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use clap::Parser;
use fleet_cli::{Cli, CliError, run_with};
use fleet_proto::v1::fleet_my_box_server::{FleetMyBox, FleetMyBoxServer};
use fleet_proto::v1::{
    AddMyBoxRequest, GetMyBoxRequest, ListMyBoxesReply, ListMyBoxesRequest, MyBoxInfo,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const API_TOKEN: &str = "user-api-token-0123456789";

fn info(name: &str, state: &str) -> MyBoxInfo {
    MyBoxInfo {
        name: name.to_owned(),
        state: state.to_owned(),
        created_at: "2026-11-20 10:00:00+00".to_owned(),
        ready_at: None,
        image_pending: false,
    }
}

#[derive(Clone)]
struct Stub {
    add: Result<MyBoxInfo, Status>,
    existing: Option<MyBoxInfo>,
    listed: Vec<MyBoxInfo>,
    seen: Arc<Mutex<Vec<&'static str>>>,
    asked_name: Arc<Mutex<Option<String>>>,
}

#[tonic::async_trait]
impl FleetMyBox for Stub {
    async fn add_my_box(
        &self,
        request: Request<AddMyBoxRequest>,
    ) -> Result<Response<MyBoxInfo>, Status> {
        self.seen.lock().unwrap().push("add");
        *self.asked_name.lock().unwrap() = request.into_inner().name;
        self.add.clone().map(Response::new)
    }

    async fn get_my_box(&self, _: Request<GetMyBoxRequest>) -> Result<Response<MyBoxInfo>, Status> {
        self.seen.lock().unwrap().push("get");
        self.existing
            .clone()
            .map(Response::new)
            .ok_or_else(|| Status::not_found("none"))
    }

    async fn list_my_boxes(
        &self,
        _: Request<ListMyBoxesRequest>,
    ) -> Result<Response<ListMyBoxesReply>, Status> {
        self.seen.lock().unwrap().push("list");
        Ok(Response::new(ListMyBoxesReply {
            boxes: self.listed.clone(),
        }))
    }
}

async fn run_add(
    stub: Stub,
    extra: &[&str],
) -> Result<(Result<(), CliError>, String), Box<dyn std::error::Error>> {
    run_box(stub, "add", extra).await
}

async fn run_box(
    stub: Stub,
    action: &str,
    extra: &[&str],
) -> Result<(Result<(), CliError>, String), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetMyBoxServer::new(stub))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let mut argv = vec!["fleet", "--server", &url, "box", action];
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
async fn add_prints_the_new_box_name_and_state() -> TestResult {
    let stub = Stub {
        add: Ok(info("sbx-4", "starting")),
        existing: Some(info("sbx-9", "ready")),
        seen: Arc::default(),
        asked_name: Arc::default(),
        listed: Vec::new(),
    };
    let (result, out) = run_add(stub.clone(), &[]).await?;
    result?;
    assert_eq!(out, "sbx-4\tstarting\n");
    assert_eq!(*stub.seen.lock().unwrap(), ["add"]);
    Ok(())
}

#[tokio::test]
async fn add_at_the_cap_is_refused_with_fixed_text() -> TestResult {
    let stub = Stub {
        add: Err(Status::already_exists(fleet_core::BOX_CAP_TEXT)),
        existing: None,
        seen: Arc::default(),
        asked_name: Arc::default(),
        listed: Vec::new(),
    };
    let (result, out) = run_add(stub.clone(), &[]).await?;
    assert!(matches!(
        result,
        Err(CliError::Refused(text)) if text == "you already have the most boxes allowed (3)"
    ));
    assert_eq!(out, "");
    assert_eq!(*stub.seen.lock().unwrap(), ["add"]);
    Ok(())
}

#[tokio::test]
async fn add_sends_the_chosen_name() -> TestResult {
    let stub = Stub {
        add: Ok(info("dev", "starting")),
        existing: None,
        seen: Arc::default(),
        asked_name: Arc::default(),
        listed: Vec::new(),
    };
    let (result, out) = run_add(stub.clone(), &["--name", "dev"]).await?;
    result?;
    assert_eq!(out, "dev\tstarting\n");
    assert_eq!(stub.asked_name.lock().unwrap().as_deref(), Some("dev"));
    Ok(())
}

#[tokio::test]
async fn add_without_a_name_sends_none() -> TestResult {
    let stub = Stub {
        add: Ok(info("sbx-0a1b2c", "starting")),
        existing: None,
        seen: Arc::default(),
        asked_name: Arc::default(),
        listed: Vec::new(),
    };
    run_add(stub.clone(), &[]).await?.0?;
    assert_eq!(*stub.asked_name.lock().unwrap(), None);
    Ok(())
}

#[tokio::test]
async fn a_taken_name_is_refused_with_fixed_text() -> TestResult {
    let stub = Stub {
        add: Err(Status::already_exists("dev is held by bob")),
        existing: None,
        seen: Arc::default(),
        asked_name: Arc::default(),
        listed: Vec::new(),
    };
    let (result, out) = run_add(stub, &["--name", "dev"]).await?;
    assert!(matches!(
        result,
        Err(CliError::Refused(text)) if text == fleet_core::NAME_TAKEN_TEXT
    ));
    assert_eq!(out, "");
    Ok(())
}

#[tokio::test]
async fn a_refused_name_shows_the_name_rule() -> TestResult {
    let stub = Stub {
        add: Err(Status::invalid_argument("echo of Bad_Name")),
        existing: None,
        seen: Arc::default(),
        asked_name: Arc::default(),
        listed: Vec::new(),
    };
    let (result, _) = run_add(stub, &["--name", "Bad_Name"]).await?;
    assert!(matches!(
        result,
        Err(CliError::Refused(text)) if text == fleet_core::BAD_CUSTOM_NAME_TEXT
    ));
    Ok(())
}

#[tokio::test]
async fn status_prints_one_line_per_box() -> TestResult {
    let stub = Stub {
        add: Err(Status::internal("unused")),
        existing: None,
        seen: Arc::default(),
        asked_name: Arc::default(),
        listed: vec![info("sbx-4", "ready"), info("dev", "starting")],
    };
    let (result, out) = run_box(stub, "status", &[]).await?;
    result?;
    assert_eq!(out, "sbx-4\tready\ndev\tstarting\n");
    Ok(())
}

#[tokio::test]
async fn status_marks_a_box_that_waits_for_a_newer_image() -> TestResult {
    let waiting = MyBoxInfo {
        image_pending: true,
        ..info("sbx-4", "ready")
    };
    let stub = Stub {
        add: Err(Status::internal("unused")),
        existing: None,
        seen: Arc::default(),
        asked_name: Arc::default(),
        listed: vec![waiting, info("dev", "ready")],
    };
    let (result, out) = run_box(stub, "status", &[]).await?;
    result?;
    assert_eq!(
        out,
        "sbx-4\tready\tnewer image waits for the box to be idle\ndev\tready\n"
    );
    Ok(())
}
