//! Runs `fleet box facts` against an in-process `FleetBoxFacts` stub: the table lists fact, value
//! and taken time, `--json` prints one object, and a refusal ends with fixed text.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use clap::Parser;
use fleet_cli::{Cli, CliError, run_with};
use fleet_proto::v1::fleet_box_facts_server::{FleetBoxFacts, FleetBoxFactsServer};
use fleet_proto::v1::{
    BoxFacts, GetBoxFactsReply, GetBoxFactsRequest, ReportBoxFactsReply, ReportBoxFactsRequest,
    ToolFact, ToolState,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Code, Request, Response, Status};

const API_TOKEN: &str = "user-api-token-0123456789";

#[derive(Clone, Default)]
struct Stub {
    asked: Arc<Mutex<Vec<String>>>,
    refuse: Option<Code>,
}

#[tonic::async_trait]
impl FleetBoxFacts for Stub {
    async fn report_box_facts(
        &self,
        _: Request<ReportBoxFactsRequest>,
    ) -> Result<Response<ReportBoxFactsReply>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_box_facts(
        &self,
        request: Request<GetBoxFactsRequest>,
    ) -> Result<Response<GetBoxFactsReply>, Status> {
        self.asked
            .lock()
            .unwrap()
            .push(request.into_inner().box_name);
        if let Some(code) = self.refuse {
            return Err(Status::new(
                code,
                "client-visible text that must not be echoed",
            ));
        }
        Ok(Response::new(GetBoxFactsReply {
            box_name: "own-1".to_owned(),
            taken_at_ms: 1_700_000_000_000,
            facts: Some(BoxFacts {
                fleetd_version: "0.6.13".to_owned(),
                image_digest: "repo@sha256:abc".to_owned(),
                os: "Debian GNU/Linux 13".to_owned(),
                kernel: "6.8.0".to_owned(),
                cpu_count: 4,
                memory_total_bytes: 8 << 30,
                jobs_disk_free_bytes: Some(20 << 30),
                job_slots: 1,
                login_names: vec!["work".to_owned()],
                tools: vec![
                    ToolFact {
                        name: "cargo".to_owned(),
                        state: ToolState::Present.into(),
                        path: "/home/user/.cargo/bin/cargo".to_owned(),
                        version: "cargo 1.90.0".to_owned(),
                    },
                    ToolFact {
                        name: "docker".to_owned(),
                        state: ToolState::Missing.into(),
                        ..ToolFact::default()
                    },
                ],
                ..BoxFacts::default()
            }),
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
            .add_service(FleetBoxFactsServer::new(stub))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let mut argv = vec!["fleet", "--server", &url, "box", "facts"];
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
async fn the_table_lists_each_fact_with_its_value_and_the_taken_time()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub::default();
    let (result, out) = run_box(stub.clone(), &[]).await?;
    result.unwrap();
    assert_eq!(*stub.asked.lock().unwrap(), vec![String::new()]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines[0], "fact\tvalue\ttaken");
    let taken = lines[1].rsplit('\t').next().unwrap();
    assert!(taken.starts_with("2023-11-14"), "{taken}");
    for want in [
        "box\town-1\t",
        "image\trepo@sha256:abc\t",
        "cpus\t4\t",
        "memory\t8.0 GiB\t",
        "jobs_disk_free\t20.0 GiB\t",
        "home_disk_free\tunknown\t",
        "logins\t1: work\t",
        "tool.cargo\tcargo 1.90.0 (/home/user/.cargo/bin/cargo)\t",
        "tool.docker\tmissing\t",
    ] {
        assert!(
            lines.iter().any(|line| line.starts_with(want)),
            "{want}\n{out}"
        );
    }
    assert!(lines[1..].iter().all(|line| line.ends_with(taken)));
    Ok(())
}

#[tokio::test]
async fn json_prints_one_object_and_a_name_is_sent() -> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub::default();
    let (result, out) = run_box(stub.clone(), &["own-1", "--json"]).await?;
    result.unwrap();
    assert_eq!(*stub.asked.lock().unwrap(), vec!["own-1".to_owned()]);
    let value: serde_json::Value = serde_json::from_str(out.trim())?;
    assert_eq!(value["box"], "own-1");
    assert_eq!(value["cpus"], 4);
    assert_eq!(value["home_disk_free_bytes"], serde_json::Value::Null);
    assert_eq!(value["tools"][0]["name"], "cargo");
    assert_eq!(value["tools"][1]["state"], "missing");
    assert_eq!(out.trim().lines().count(), 1);
    Ok(())
}

#[tokio::test]
async fn a_refusal_ends_with_fixed_text_and_prints_nothing()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub {
        refuse: Some(Code::NotFound),
        ..Stub::default()
    };
    let (result, out) = run_box(stub, &["other"]).await?;
    let text = result.unwrap_err().to_string();
    assert!(text.contains("no facts for that box yet"), "{text}");
    assert!(!text.contains("client-visible"), "{text}");
    assert_eq!(out.len(), 0);
    Ok(())
}
