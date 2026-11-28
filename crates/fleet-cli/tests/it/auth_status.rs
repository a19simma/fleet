//! Runs `fleet auth status` against an in-process `FleetIdentity` stub. The output carries the
//! caller's identity and the server URL. Every refusal is fixed text and never holds the token
//! or the server's message.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use clap::Parser;
use fleet_cli::auth::{NOT_SIGNED_IN, UNREACHABLE};
use fleet_cli::token_store::{MemoryMode, MemoryStore, StoreSet};
use fleet_cli::{Cli, CliError, run_with, run_with_stores};
use fleet_proto::v1::fleet_identity_server::{FleetIdentity, FleetIdentityServer};
use fleet_proto::v1::{AuthKind, WhoAmIReply, WhoAmIRequest};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const TOKEN: &str = "user-api-token-0123456789";
const MARKER: &str = "zqxmark";

#[derive(Clone)]
struct Stub(Arc<Mutex<Result<WhoAmIReply, Status>>>);

#[tonic::async_trait]
impl FleetIdentity for Stub {
    async fn who_am_i(
        &self,
        request: Request<WhoAmIRequest>,
    ) -> Result<Response<WhoAmIReply>, Status> {
        let expected = format!("Bearer {TOKEN}");
        match request.metadata().get("authorization") {
            Some(v) if v.as_bytes() == expected.as_bytes() => {}
            _ => return Err(Status::unauthenticated(MARKER)),
        }
        self.0.lock().unwrap().clone().map(Response::new)
    }
}

fn reply() -> WhoAmIReply {
    WhoAmIReply {
        user_id: 3,
        username: "alice".into(),
        is_admin: false,
        capabilities: vec!["env:scripts".into(), "profile:tools".into()],
        auth_kind: AuthKind::ApiToken as i32,
        token_id: 5,
        token_label: "laptop".into(),
        token_created_at: "2026-11-01 10:00 UTC".into(),
        token_expires_at: "2027-01-30 10:00 UTC".into(),
        server_version: "0.5.4".into(),
    }
}

async fn serve(answer: Result<WhoAmIReply, Status>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetIdentityServer::new(Stub(Arc::new(Mutex::new(answer)))))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    url
}

async fn cli(url: &str, token: Option<&str>, args: &[&str]) -> (Result<(), CliError>, String) {
    let mut full = vec!["fleet", "--server", url, "auth", "status"];
    full.extend_from_slice(args);
    let parsed = Cli::try_parse_from(full).unwrap();
    let env: HashMap<String, String> = token
        .map(|t| HashMap::from([("FLEET_CLIENT_TOKEN".to_owned(), t.to_owned())]))
        .unwrap_or_default();
    let mut out = Vec::new();
    let result = run_with(
        parsed,
        move |var| env.get(var).cloned(),
        false,
        &mut b"".as_slice(),
        &mut out,
    )
    .await;
    (result, String::from_utf8_lossy(&out).into_owned())
}

#[tokio::test]
async fn prints_the_callers_identity_and_the_server() -> TestResult {
    let url = serve(Ok(reply())).await;
    let (res, out) = cli(&url, Some(TOKEN), &[]).await;
    res?;
    assert_eq!(
        out,
        format!(
            "server\t{url}\nuser_id\t3\nusername\talice\nadmin\tno\n\
             capabilities\tenv:scripts,profile:tools\ncredential\tapi-token\ntoken_source\tenv\n\
             token_id\t5\ntoken_label\tlaptop\ntoken_created\t2026-11-01 10:00 UTC\n\
             token_expires\t2027-01-30 10:00 UTC\n\
             server_version\t0.5.4\n"
        )
    );
    assert!(!out.contains(TOKEN));
    Ok(())
}

#[tokio::test]
async fn json_prints_one_object() -> TestResult {
    let url = serve(Ok(reply())).await;
    let (res, out) = cli(&url, Some(TOKEN), &["--json"]).await;
    res?;
    let value: serde_json::Value = serde_json::from_str(&out)?;
    assert_eq!(value["username"], "alice");
    assert_eq!(value["credential"], "api-token");
    assert_eq!(value["token"]["id"], 5);
    assert_eq!(value["token"]["expires_at"], "2027-01-30 10:00 UTC");
    assert_eq!(value["capabilities"][1], "profile:tools");
    assert_eq!(value["server"], url);
    assert!(!out.contains(TOKEN));
    Ok(())
}

#[tokio::test]
async fn a_bad_token_exits_non_zero_with_fixed_text() -> TestResult {
    let url = serve(Ok(reply())).await;
    let (res, out) = cli(&url, Some("wrong-token-0123456789abc"), &[]).await;
    let err = res.unwrap_err();
    assert_eq!(err.exit_code(), 1);
    assert_eq!(err.to_string(), NOT_SIGNED_IN);
    assert_eq!(out, "");
    Ok(())
}

#[tokio::test]
async fn no_token_exits_two_and_names_no_server_text() -> TestResult {
    let url = serve(Ok(reply())).await;
    let (res, out) = cli(&url, None, &[]).await;
    let err = res.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(!err.to_string().contains(MARKER));
    assert_eq!(out, "");
    Ok(())
}

#[tokio::test]
async fn a_server_failure_never_echoes_its_message() -> TestResult {
    let url = serve(Err(Status::internal(format!("{MARKER} {TOKEN}")))).await;
    let (res, _) = cli(&url, Some(TOKEN), &[]).await;
    let err = res.unwrap_err();
    assert_eq!(err.to_string(), UNREACHABLE);
    Ok(())
}

#[tokio::test]
async fn an_unreachable_server_is_fixed_text() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    drop(listener);
    let (res, _) = cli(&url, Some(TOKEN), &[]).await;
    let err = res.unwrap_err();
    assert_eq!(err.to_string(), UNREACHABLE);
    assert_eq!(err.exit_code(), 1);
    Ok(())
}

fn stores(keychain: MemoryStore, file: MemoryStore) -> StoreSet {
    StoreSet::new(Arc::new(keychain), Arc::new(file))
}

async fn cli_no_keychain(url: &str, stores: &StoreSet) -> (Result<(), CliError>, String) {
    let parsed = Cli::try_parse_from(["fleet", "--server", url, "auth", "status"]).unwrap();
    let mut out = Vec::new();
    let result = run_with_stores(
        parsed,
        |name| (name == "FLEET_NO_KEYCHAIN").then(|| "1".to_owned()),
        stores,
        false,
        &mut b"".as_slice(),
        &mut out,
    )
    .await;
    (result, String::from_utf8_lossy(&out).into_owned())
}

async fn cli_stored(url: &str, stores: &StoreSet) -> (Result<(), CliError>, String) {
    let parsed = Cli::try_parse_from(["fleet", "--server", url, "auth", "status"]).unwrap();
    let mut out = Vec::new();
    let result = run_with_stores(
        parsed,
        |_| None,
        stores,
        false,
        &mut b"".as_slice(),
        &mut out,
    )
    .await;
    (result, String::from_utf8_lossy(&out).into_owned())
}

#[tokio::test]
async fn no_keychain_reads_the_file_and_ignores_a_keychain_token() -> TestResult {
    let url = serve(Ok(reply())).await;
    let set = stores(
        MemoryStore::holding("stale-keychain-token"),
        MemoryStore::holding(TOKEN),
    );
    let (res, out) = cli_no_keychain(&url, &set).await;
    res?;
    assert!(out.contains("token_source\tfile\n"), "{out}");
    Ok(())
}

#[tokio::test]
async fn a_keychain_login_signs_status_in_and_names_its_source() -> TestResult {
    let url = serve(Ok(reply())).await;
    let set = stores(
        MemoryStore::holding(TOKEN),
        MemoryStore::new(MemoryMode::Works),
    );
    let (res, out) = cli_stored(&url, &set).await;
    res?;
    assert!(out.contains("token_source\tkeychain\n"), "{out}");
    assert!(!out.contains(TOKEN));
    let set = stores(
        MemoryStore::new(MemoryMode::Down),
        MemoryStore::holding(TOKEN),
    );
    let (res, out) = cli_stored(&url, &set).await;
    res?;
    assert!(out.contains("token_source\tfile\n"), "{out}");
    Ok(())
}

#[tokio::test]
async fn no_stored_login_says_to_run_login() -> TestResult {
    let url = serve(Ok(reply())).await;
    let set = stores(
        MemoryStore::new(MemoryMode::Works),
        MemoryStore::new(MemoryMode::Works),
    );
    let (res, out) = cli_stored(&url, &set).await;
    let err = res.unwrap_err();
    assert_eq!(err.to_string(), "not signed in, run `fleet auth login`");
    assert_eq!(err.exit_code(), 2);
    assert_eq!(out, "");
    Ok(())
}

#[tokio::test]
async fn a_token_without_an_expiry_prints_never() -> TestResult {
    let url = serve(Ok(WhoAmIReply {
        token_expires_at: String::new(),
        ..reply()
    }))
    .await;
    let (res, out) = cli(&url, Some(TOKEN), &[]).await;
    res?;
    assert!(out.contains("token_expires\tnever\n"), "{out}");
    let (res, out) = cli(&url, Some(TOKEN), &["--json"]).await;
    res?;
    let value: serde_json::Value = serde_json::from_str(&out)?;
    assert!(value["token"]["expires_at"].is_null());
    Ok(())
}
