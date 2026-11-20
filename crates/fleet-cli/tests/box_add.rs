//! Runs `fleet box add` against an in-process `FleetMyBox` stub. A fresh add prints the new
//! box; an `ALREADY_EXISTS` answer prints the existing box and exits 0.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use clap::Parser;
use fleet_cli::{Cli, CliError, run_with};
use fleet_proto::v1::fleet_my_box_server::{FleetMyBox, FleetMyBoxServer};
use fleet_proto::v1::{AddMyBoxRequest, GetMyBoxRequest, MyBoxInfo};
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
    }
}

#[derive(Clone)]
struct Stub {
    add: Result<MyBoxInfo, Status>,
    existing: MyBoxInfo,
    seen: Arc<Mutex<Vec<&'static str>>>,
}

#[tonic::async_trait]
impl FleetMyBox for Stub {
    async fn add_my_box(&self, _: Request<AddMyBoxRequest>) -> Result<Response<MyBoxInfo>, Status> {
        self.seen.lock().unwrap().push("add");
        self.add.clone().map(Response::new)
    }

    async fn get_my_box(&self, _: Request<GetMyBoxRequest>) -> Result<Response<MyBoxInfo>, Status> {
        self.seen.lock().unwrap().push("get");
        Ok(Response::new(self.existing.clone()))
    }
}

async fn run_add(stub: Stub) -> Result<(Result<(), CliError>, String), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetMyBoxServer::new(stub))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let parsed = Cli::try_parse_from(["fleet", "--server", &url, "box", "add"])?;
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
        existing: info("sbx-9", "ready"),
        seen: Arc::default(),
    };
    let (result, out) = run_add(stub.clone()).await?;
    result?;
    assert_eq!(out, "sbx-4\tstarting\n");
    assert_eq!(*stub.seen.lock().unwrap(), ["add"]);
    Ok(())
}

#[tokio::test]
async fn add_with_a_box_already_present_prints_it_and_exits_zero() -> TestResult {
    let stub = Stub {
        add: Err(Status::already_exists("x")),
        existing: info("sbx-9", "ready"),
        seen: Arc::default(),
    };
    let (result, out) = run_add(stub.clone()).await?;
    result?;
    assert_eq!(out, "you already have box sbx-9 (ready)\n");
    assert_eq!(*stub.seen.lock().unwrap(), ["add", "get"]);
    Ok(())
}
