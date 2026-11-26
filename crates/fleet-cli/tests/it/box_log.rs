//! Runs `fleet box logs` against an in-process `FleetBoxLogs` stub: the flags reach the request,
//! lines print as time, unit, level and text with control characters stripped, and a refusal
//! ends with fixed text.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use clap::Parser;
use fleet_cli::{Cli, CliError, run_with};
use fleet_proto::v1::fleet_box_logs_server::{FleetBoxLogs, FleetBoxLogsServer};
use fleet_proto::v1::{
    BoxLogEntry, BoxLogLevel, BoxLogUnit, GetBoxLogsReply, GetBoxLogsRequest, ReportBoxLogReply,
    ReportBoxLogRequest,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Code, Request, Response, Status};

const API_TOKEN: &str = "user-api-token-0123456789";

#[derive(Clone, Default)]
struct Stub {
    asked: Arc<Mutex<Vec<GetBoxLogsRequest>>>,
    refuse: Option<Code>,
}

#[tonic::async_trait]
impl FleetBoxLogs for Stub {
    async fn report_box_log(
        &self,
        _: Request<ReportBoxLogRequest>,
    ) -> Result<Response<ReportBoxLogReply>, Status> {
        Err(Status::unimplemented("not used"))
    }

    async fn get_box_logs(
        &self,
        request: Request<GetBoxLogsRequest>,
    ) -> Result<Response<GetBoxLogsReply>, Status> {
        self.asked.lock().unwrap().push(request.into_inner());
        if let Some(code) = self.refuse {
            return Err(Status::new(
                code,
                "client-visible text that must not be echoed",
            ));
        }
        Ok(Response::new(GetBoxLogsReply {
            box_name: "own-1".to_owned(),
            entries: vec![
                BoxLogEntry {
                    at_ms: 1_700_000_000_000,
                    unit: BoxLogUnit::Job.into(),
                    level: BoxLogLevel::Error.into(),
                    text: "workspace could not be prepared".to_owned(),
                    job_id: String::new(),
                },
                BoxLogEntry {
                    at_ms: 1_700_000_001_000,
                    unit: BoxLogUnit::Fleetd.into(),
                    level: BoxLogLevel::Info.into(),
                    text: "forged\nline \u{1b}[31mred".to_owned(),
                    job_id: String::new(),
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
            .add_service(FleetBoxLogsServer::new(stub))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let mut argv = vec!["fleet", "--server", &url, "box", "logs"];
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
async fn the_flags_reach_the_request_and_each_line_prints_on_one_row()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub::default();
    let (result, out) = run_box(
        stub.clone(),
        &[
            "own-1", "--job", "job-7", "--since", "2h", "--unit", "fleetd",
        ],
    )
    .await?;
    result.unwrap();
    let asked = stub.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].box_name, "own-1");
    assert_eq!(asked[0].job_id, "job-7");
    assert_eq!(asked[0].since_seconds, 7_200);
    assert_eq!(asked[0].unit, i32::from(BoxLogUnit::Fleetd));
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(lines[0].starts_with("2023-11-14"), "{out}");
    assert!(lines[0].ends_with("\tjob\terror\tworkspace could not be prepared"));
    assert!(lines[1].contains("\tfleetd\tinfo\t"), "{out}");
    assert!(!out.contains('\u{1b}'), "{out}");
    Ok(())
}

#[tokio::test]
async fn a_refusal_ends_with_fixed_text_and_a_bad_span_never_calls_the_server()
-> Result<(), Box<dyn std::error::Error>> {
    let stub = Stub {
        refuse: Some(Code::NotFound),
        ..Stub::default()
    };
    let (result, out) = run_box(stub, &["other"]).await?;
    let text = result.unwrap_err().to_string();
    assert!(text.contains("no logs for that box yet"), "{text}");
    assert!(!text.contains("client-visible"), "{text}");
    assert_eq!(out.len(), 0);
    let stub = Stub::default();
    let (result, _) = run_box(stub.clone(), &["--since", "soon"]).await?;
    assert!(result.is_err());
    assert_eq!(stub.asked.lock().unwrap().len(), 0);
    Ok(())
}
