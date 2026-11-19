//! `fleet credential add`, `pools`, `enable` and `rm` against in-process stubs: fixed pool
//! replies, the client-side pool limit, label resolution and the secret never printed.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::{Arc, Mutex};

use clap::Parser;
use fleet_cli::{Cli, CliError, run};
use fleet_core::MAX_POOL_SIZE;
use fleet_proto::v1::fleet_credential_pools_server::{
    FleetCredentialPools, FleetCredentialPoolsServer,
};
use fleet_proto::v1::fleet_credentials_server::{FleetCredentials, FleetCredentialsServer};
use fleet_proto::v1::{
    CredentialInfo, CredentialPool, CredentialPoolMember, CredentialWindowState,
    DeleteCredentialReply, DeleteCredentialRequest, EnableCredentialReply, EnableCredentialRequest,
    LimitReason, LimitSource, LimitStatus, LimitWindow, ListCredentialPoolsReply,
    ListCredentialPoolsRequest, ListCredentialsReply, ListCredentialsRequest, PutCredentialRequest,
    VerifyCredentialReply, VerifyCredentialRequest,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const TOKEN: &str = "client-token-0123456789";
const SECRET: &str = "zqx-fake-secret-value-4242";
const KIND: &str = "claude_subscription_token";
const NOW: u64 = 1_000_000_000;
const MIN: u64 = 60_000;

#[derive(Default, Clone)]
struct Stub {
    pools: Vec<CredentialPool>,
    puts: Arc<Mutex<Vec<PutCredentialRequest>>>,
    deletes: Arc<Mutex<Vec<DeleteCredentialRequest>>>,
    enables: Arc<Mutex<Vec<EnableCredentialRequest>>>,
}

fn locked<T>(mutex: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>, Status> {
    mutex.lock().map_err(|_| Status::internal("poisoned"))
}

fn info(id: u64, kind: &str, label: &str, priority: u32) -> CredentialInfo {
    CredentialInfo {
        id,
        kind: kind.into(),
        shape: "static_secret".into(),
        fingerprint: format!("fp{id}"),
        login: None,
        expires_at_ms: None,
        host: "github.com".into(),
        label: Some(label.into()),
        priority: Some(priority),
    }
}

fn member(id: u64, label: &str, windows: Vec<CredentialWindowState>) -> CredentialPoolMember {
    CredentialPoolMember {
        credential: Some(info(id, KIND, label, 100)),
        windows,
    }
}

fn window(
    window: LimitWindow,
    status: LimitStatus,
    reset_at_ms: Option<u64>,
    age_ms: u64,
) -> CredentialWindowState {
    CredentialWindowState {
        window: window.into(),
        status: status.into(),
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms,
        observed_at_ms: NOW - age_ms,
        age_ms,
        source: LimitSource::CliEvent.into(),
        reason: LimitReason::None.into(),
    }
}

#[tonic::async_trait]
impl FleetCredentials for Stub {
    async fn list_credentials(
        &self,
        _request: Request<ListCredentialsRequest>,
    ) -> Result<Response<ListCredentialsReply>, Status> {
        Ok(Response::new(ListCredentialsReply::default()))
    }

    async fn put_credential(
        &self,
        request: Request<PutCredentialRequest>,
    ) -> Result<Response<CredentialInfo>, Status> {
        let request = request.into_inner();
        let label = request.label.clone().unwrap_or_default();
        let priority = request.priority.unwrap_or(100);
        let kind = request.kind.clone();
        locked(&self.puts)?.push(request);
        Ok(Response::new(info(42, &kind, &label, priority)))
    }

    async fn delete_credential(
        &self,
        request: Request<DeleteCredentialRequest>,
    ) -> Result<Response<DeleteCredentialReply>, Status> {
        locked(&self.deletes)?.push(request.into_inner());
        Ok(Response::new(DeleteCredentialReply::default()))
    }

    async fn verify_credential(
        &self,
        _request: Request<VerifyCredentialRequest>,
    ) -> Result<Response<VerifyCredentialReply>, Status> {
        Err(Status::unimplemented("stub"))
    }
}

#[tonic::async_trait]
impl FleetCredentialPools for Stub {
    async fn list_credential_pools(
        &self,
        _request: Request<ListCredentialPoolsRequest>,
    ) -> Result<Response<ListCredentialPoolsReply>, Status> {
        Ok(Response::new(ListCredentialPoolsReply {
            pools: self.pools.clone(),
        }))
    }

    async fn enable_credential(
        &self,
        request: Request<EnableCredentialRequest>,
    ) -> Result<Response<EnableCredentialReply>, Status> {
        let id = request.get_ref().id;
        locked(&self.enables)?.push(request.into_inner());
        Ok(Response::new(EnableCredentialReply {
            member: Some(member(
                id,
                "work",
                vec![window(LimitWindow::FiveHour, LimitStatus::Ok, None, 0)],
            )),
        }))
    }
}

async fn serve(stub: Stub) -> Result<String, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetCredentialsServer::new(stub.clone()))
            .add_service(FleetCredentialPoolsServer::new(stub))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    Ok(url)
}

async fn cli(url: &str, args: &[&str], stdin: &[u8]) -> (Result<(), CliError>, String) {
    let mut full = vec!["fleet", "--server", url];
    full.extend_from_slice(args);
    let parsed = Cli::try_parse_from(full).unwrap();
    let mut out = Vec::new();
    let mut stdin = stdin;
    let result = run(
        parsed,
        |name| (name == "FLEET_CLIENT_TOKEN").then(|| TOKEN.to_owned()),
        &mut stdin,
        &mut out,
    )
    .await;
    (result, String::from_utf8_lossy(&out).into_owned())
}

fn full_pool() -> Vec<CredentialPool> {
    let members = (1..=MAX_POOL_SIZE as u64)
        .map(|id| member(id, &format!("m{id}"), Vec::new()))
        .collect();
    vec![CredentialPool {
        kind: KIND.into(),
        members,
    }]
}

#[tokio::test]
async fn pools_prints_each_member_with_remaining_reset_and_observation_age() -> TestResult {
    let mut exhausted = window(
        LimitWindow::FiveHour,
        LimitStatus::Exhausted,
        Some(NOW + 72 * MIN),
        4 * MIN,
    );
    exhausted.remaining = Some(0);
    exhausted.reason = LimitReason::UsageLimit.into();
    let mut weekly = window(LimitWindow::SevenDay, LimitStatus::Ok, None, 4 * MIN);
    weekly.utilization_bp = Some(1800);
    let past = window(
        LimitWindow::FiveHour,
        LimitStatus::Exhausted,
        Some(NOW - 12 * MIN),
        3 * 60 * MIN,
    );
    let stub = Stub {
        pools: vec![CredentialPool {
            kind: KIND.into(),
            members: vec![
                member(1, "personal", vec![exhausted, weekly]),
                member(2, "work", vec![past]),
                member(3, "spare", Vec::new()),
            ],
        }],
        ..Stub::default()
    };
    let url = serve(stub).await?;
    let (r, out) = cli(&url, &["credential", "pools"], b"").await;
    r?;
    assert_eq!(
        out,
        "claude_subscription_token\t3 of 8\n\
         \tpersonal\t100\tExhausted\tfp1\t4m ago\n\
         \t\t5-hour\tExhausted\t0 left\tin 1h 12m\tUsage limit reached\n\
         \t\tWeekly\tOK\t18% used\tno reset\t-\n\
         \twork\t100\tOK\tfp2\t3h 0m ago\n\
         \t\t5-hour\tOK\t-\treset 12m ago\t-\n\
         \tspare\t100\tNo data\tfp3\tnever observed\n"
    );
    Ok(())
}

#[tokio::test]
async fn a_full_pool_prints_full_and_an_empty_reply_prints_nothing() -> TestResult {
    let url = serve(Stub {
        pools: full_pool(),
        ..Stub::default()
    })
    .await?;
    let (r, out) = cli(&url, &["credential", "pools"], b"").await;
    r?;
    assert_eq!(
        out.lines().next(),
        Some("claude_subscription_token\t8 of 8, full")
    );
    let url = serve(Stub::default()).await?;
    let (r, out) = cli(&url, &["credential", "pools"], b"").await;
    r?;
    assert_eq!(out, "");
    Ok(())
}

#[tokio::test]
async fn add_sends_label_priority_and_the_stdin_secret_and_never_prints_it() -> TestResult {
    let stub = Stub::default();
    let puts = stub.puts.clone();
    let url = serve(stub).await?;
    let input = format!("{SECRET}\n");
    let (r, out) = cli(
        &url,
        &[
            "credential",
            "add",
            KIND,
            "--label",
            "work",
            "--priority",
            "7",
        ],
        input.as_bytes(),
    )
    .await;
    r?;
    assert_eq!(out, "42\tclaude_subscription_token\twork\t7\tfp42\n");
    let puts = locked(&puts)?.clone();
    assert_eq!(puts.len(), 1);
    assert_eq!(puts[0].value, SECRET);
    assert_eq!(puts[0].label.as_deref(), Some("work"));
    assert_eq!(puts[0].priority, Some(7));
    assert_eq!(puts[0].kind, KIND);
    Ok(())
}

#[tokio::test]
async fn add_without_priority_leaves_it_to_the_server() -> TestResult {
    let stub = Stub::default();
    let puts = stub.puts.clone();
    let url = serve(stub).await?;
    let (r, _) = cli(&url, &["credential", "add", KIND, "--label", "work"], b"k").await;
    r?;
    assert_eq!(locked(&puts)?.first().map(|p| p.priority), Some(None));
    Ok(())
}

#[tokio::test]
async fn add_to_a_full_pool_is_refused_before_any_put() -> TestResult {
    let stub = Stub {
        pools: full_pool(),
        ..Stub::default()
    };
    let puts = stub.puts.clone();
    let url = serve(stub).await?;
    let input = format!("{SECRET}\n");
    let (r, out) = cli(
        &url,
        &["credential", "add", KIND, "--label", "ninth"],
        input.as_bytes(),
    )
    .await;
    let err = r.unwrap_err();
    assert_eq!(err.to_string(), "credential pool is full: 8 of 8");
    assert!(!out.contains(SECRET) && !err.to_string().contains(SECRET));
    assert_eq!(locked(&puts)?.len(), 0);
    Ok(())
}

#[tokio::test]
async fn add_to_a_full_pool_with_an_existing_label_replaces_it() -> TestResult {
    let stub = Stub {
        pools: full_pool(),
        ..Stub::default()
    };
    let puts = stub.puts.clone();
    let url = serve(stub).await?;
    let (r, _) = cli(&url, &["credential", "add", KIND, "--label", "m3"], b"k").await;
    r?;
    assert_eq!(locked(&puts)?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_full_pool_of_another_kind_does_not_block_add() -> TestResult {
    let stub = Stub {
        pools: full_pool(),
        ..Stub::default()
    };
    let puts = stub.puts.clone();
    let url = serve(stub).await?;
    let (r, _) = cli(
        &url,
        &["credential", "add", "anthropic_api_key", "--label", "ninth"],
        b"k",
    )
    .await;
    r?;
    assert_eq!(locked(&puts)?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn add_refuses_a_forge_kind_and_a_bad_label_before_any_rpc() -> TestResult {
    let stub = Stub::default();
    let puts = stub.puts.clone();
    let url = serve(stub).await?;
    let input = format!("{SECRET}\n");
    let (r, out) = cli(
        &url,
        &["credential", "add", "github_pat", "--label", "work"],
        input.as_bytes(),
    )
    .await;
    let err = r.unwrap_err().to_string();
    assert_eq!(err, "this kind has no pool; use fleet credential put");
    assert!(!out.contains(SECRET));
    let (r, out) = cli(
        &url,
        &["credential", "add", KIND, "--label", " work"],
        input.as_bytes(),
    )
    .await;
    let err = r.unwrap_err().to_string();
    assert_eq!(err, "credential label must not start or end with a space");
    assert!(!out.contains(SECRET) && !err.contains(SECRET));
    assert_eq!(locked(&puts)?.len(), 0);
    Ok(())
}

#[tokio::test]
async fn enable_and_rm_resolve_the_label_within_its_kind() -> TestResult {
    let stub = Stub {
        pools: vec![
            CredentialPool {
                kind: "anthropic_api_key".into(),
                members: vec![CredentialPoolMember {
                    credential: Some(info(5, "anthropic_api_key", "work", 100)),
                    windows: Vec::new(),
                }],
            },
            CredentialPool {
                kind: KIND.into(),
                members: vec![member(9, "work", Vec::new())],
            },
        ],
        ..Stub::default()
    };
    let (enables, deletes) = (stub.enables.clone(), stub.deletes.clone());
    let url = serve(stub).await?;
    let (r, out) = cli(&url, &["credential", "enable", KIND, "work"], b"").await;
    r?;
    assert_eq!(out, "\twork\t100\tOK\tfp9\tunder 1m ago\n");
    let (r, out) = cli(&url, &["credential", "rm", KIND, "work"], b"").await;
    r?;
    assert_eq!(out, "Deleted.\n");
    assert_eq!(locked(&enables)?.first().map(|e| e.id), Some(9));
    let deletes = locked(&deletes)?.clone();
    assert_eq!(deletes.len(), 1);
    assert_eq!((deletes[0].id, deletes[0].host.as_str()), (9, ""));
    Ok(())
}

#[tokio::test]
async fn enable_and_rm_of_an_unknown_label_send_nothing() -> TestResult {
    let stub = Stub {
        pools: full_pool(),
        ..Stub::default()
    };
    let (enables, deletes) = (stub.enables.clone(), stub.deletes.clone());
    let url = serve(stub).await?;
    for action in ["enable", "rm"] {
        let (r, out) = cli(&url, &["credential", action, KIND, "nope"], b"").await;
        assert!(
            matches!(
                r,
                Err(CliError::Credential(
                    fleet_proto::CredentialNotice::NotFound
                ))
            ),
            "{action}"
        );
        assert_eq!(out, "");
    }
    assert_eq!(locked(&enables)?.len(), 0);
    assert_eq!(locked(&deletes)?.len(), 0);
    Ok(())
}
