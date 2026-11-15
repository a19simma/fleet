//! `fleet profile push` against a fake `FleetProfiles` server: the request it sends, the secret
//! check before any call, `--dry-run`, `--as`, `--all` and the mapping of every reply state. The
//! tests live in their own binary because each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use fleet_cli::profile::local::SECRET;
use fleet_cli::profile_store::{RefEntry, RefName, Store, resolve_store_root};
use fleet_cli::profile_sync::{
    FAILED, MISMATCH, OVERSIZED, PERMISSION_DENIED, REJECTED, UNAUTHENTICATED, UNAVAILABLE,
};
use fleet_cli::{Cli, CliError, run};
use fleet_core::Profile;
use fleet_proto::MAX_PROFILE_MESSAGE_BYTES;
use fleet_proto::v1::fleet_profiles_server::{FleetProfiles, FleetProfilesServer};
use fleet_proto::v1::{
    CreateProfileRequest, GetProfileRequest, ListProfilesReply, ListProfilesRequest,
    Profile as WireProfile, ProfileVersion, ShareProfileRequest, UnshareProfileRequest,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Code, Request, Response, Status};

const TOKEN: &str = "client-token-0123456789abcdef";
const WAIT: Duration = Duration::from_secs(60);
const ALPHA: &str = r#"{"claude_md":"alpha"}"#;
const BETA: &str = r#"{"claude_md":"beta"}"#;

#[derive(Clone, Copy)]
enum Reply {
    Created(bool),
    Status(Code),
    Huge,
    WrongHash,
}

#[derive(Clone)]
struct Fake {
    reply: Reply,
    calls: Arc<Mutex<Vec<CreateProfileRequest>>>,
    other: Arc<Mutex<usize>>,
}

impl Fake {
    fn new(reply: Reply) -> Self {
        Self {
            reply,
            calls: Arc::default(),
            other: Arc::default(),
        }
    }

    fn calls(&self) -> Vec<CreateProfileRequest> {
        self.calls.lock().unwrap().clone()
    }

    fn total(&self) -> usize {
        self.calls.lock().unwrap().len() + *self.other.lock().unwrap()
    }

    fn other<T>(&self) -> Result<Response<T>, Status> {
        *self
            .other
            .lock()
            .map_err(|_| Status::internal("poisoned"))? += 1;
        Err(Status::unimplemented("fake"))
    }
}

#[tonic::async_trait]
impl FleetProfiles for Fake {
    async fn create_profile(
        &self,
        request: Request<CreateProfileRequest>,
    ) -> Result<Response<ProfileVersion>, Status> {
        let request = request.into_inner();
        self.calls
            .lock()
            .map_err(|_| Status::internal("poisoned"))?
            .push(request.clone());
        let hash = Profile::from_stored_json(request.content_json.as_bytes())
            .map_err(|_| Status::invalid_argument("fake parse"))?
            .hash()
            .to_string();
        let version = |created, hash: String, content_json: String| ProfileVersion {
            name: request.name.clone(),
            version: 3,
            hash,
            content_json,
            created,
            ..ProfileVersion::default()
        };
        match self.reply {
            Reply::Created(created) => Ok(Response::new(version(created, hash, String::new()))),
            Reply::Status(code) => Err(Status::new(code, "server detail \u{1b}[31m leak")),
            Reply::Huge => Ok(Response::new(version(
                true,
                hash,
                "x".repeat(MAX_PROFILE_MESSAGE_BYTES + 1),
            ))),
            Reply::WrongHash => Ok(Response::new(version(true, "0".repeat(64), String::new()))),
        }
    }

    async fn get_profile(
        &self,
        _request: Request<GetProfileRequest>,
    ) -> Result<Response<ProfileVersion>, Status> {
        self.other()
    }

    async fn list_profiles(
        &self,
        _request: Request<ListProfilesRequest>,
    ) -> Result<Response<ListProfilesReply>, Status> {
        self.other()
    }

    async fn share_profile(
        &self,
        _request: Request<ShareProfileRequest>,
    ) -> Result<Response<WireProfile>, Status> {
        self.other()
    }

    async fn unshare_profile(
        &self,
        _request: Request<UnshareProfileRequest>,
    ) -> Result<Response<WireProfile>, Status> {
        self.other()
    }
}

async fn serve(fake: Fake) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetProfilesServer::new(fake))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    addr
}

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("store")).unwrap();
        Self { dir }
    }

    fn store_path(&self) -> std::path::PathBuf {
        self.dir.path().join("store")
    }

    fn put(&self, name: &str, json: &str, origin: &str) -> String {
        let root = resolve_store_root(
            Some(&self.store_path()),
            None,
            None,
            self.dir.path(),
            self.dir.path(),
        )
        .unwrap();
        let store = Store::open(&root).unwrap();
        let lock = store.lock().unwrap();
        let profile = Profile::from_stored_json(json.as_bytes()).unwrap();
        let hash = store.put(&lock, &profile).unwrap();
        let mut refs = store.read_refs().unwrap();
        refs.insert(
            RefName::new(name).unwrap(),
            RefEntry {
                hash,
                origin: origin.into(),
                provenance: "capture".into(),
            },
        );
        store.write_refs(&lock, &refs).unwrap();
        hash.to_string()
    }

    async fn cli(&self, addr: SocketAddr, args: &[&str]) -> (Result<(), CliError>, String) {
        let url = format!("http://{addr}");
        let mut full = vec!["fleet", "--server", url.as_str(), "profile"];
        full.extend_from_slice(args);
        let parsed = Cli::try_parse_from(full).unwrap();
        let home = self.dir.path().to_str().unwrap().to_owned();
        let store = self.store_path().to_str().unwrap().to_owned();
        let mut out = Vec::new();
        let result = tokio::time::timeout(
            WAIT,
            run(
                parsed,
                move |name| match name {
                    "FLEET_CLIENT_TOKEN" => Some(TOKEN.to_owned()),
                    "HOME" => Some(home.clone()),
                    "FLEET_PROFILE_STORE" => Some(store.clone()),
                    _ => None,
                },
                &mut &b""[..],
                &mut out,
            ),
        )
        .await
        .unwrap();
        (result, String::from_utf8_lossy(&out).into_owned())
    }
}

fn canonical(json: &str) -> String {
    String::from_utf8(
        Profile::from_stored_json(json.as_bytes())
            .unwrap()
            .canonical_json(),
    )
    .unwrap()
}

fn refusal(result: Result<(), CliError>) -> (u8, String) {
    let error = result.unwrap_err();
    (error.exit_code(), error.to_string())
}

#[tokio::test]
async fn push_sends_the_stored_canonical_json_under_the_ref_name() {
    let home = Home::new();
    let hash = home.put("alpha", ALPHA, "local");
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["push", "alpha"]).await;
    result.unwrap();
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "alpha");
    assert_eq!(calls[0].content_json, canonical(ALPHA));
    assert_eq!(calls[0].content_toml, "");
    assert!(!calls[0].edit);
    assert_eq!(
        out,
        format!("local: alpha\nname: alpha\nversion: 3\nhash: {hash}\ncreated: yes\n")
    );
}

#[tokio::test]
async fn push_of_a_version_the_server_already_has_prints_created_no() {
    let home = Home::new();
    home.put("alpha", ALPHA, "local");
    let fake = Fake::new(Reply::Created(false));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["push", "alpha"]).await;
    result.unwrap();
    assert!(out.ends_with("created: no\n"), "{out}");
}

#[tokio::test]
async fn push_as_sends_the_server_name() {
    let home = Home::new();
    home.put("alpha", ALPHA, "local");
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, out) = home
        .cli(addr, &["push", "alpha", "--as", "team-alpha"])
        .await;
    result.unwrap();
    assert_eq!(fake.calls()[0].name, "team-alpha");
    assert!(out.starts_with("local: alpha\nname: team-alpha\n"), "{out}");
}

#[tokio::test]
async fn dry_run_prints_the_canonical_json_and_sends_nothing() {
    let home = Home::new();
    let hash = home.put("alpha", ALPHA, "local");
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, out) = home
        .cli(addr, &["push", "alpha", "--as", "team", "--dry-run"])
        .await;
    result.unwrap();
    assert_eq!(fake.total(), 0);
    assert_eq!(
        out,
        format!("would push alpha as team {hash}\n{}\n", canonical(ALPHA))
    );
}

#[tokio::test]
async fn a_secret_the_scanner_finds_is_exit_5_and_sends_nothing() {
    let home = Home::new();
    let token = format!("fbx_{}", "a".repeat(64));
    home.put("leak", &format!(r#"{{"claude_md":"{token}"}}"#), "local");
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["push", "leak"]).await;
    assert_eq!(refusal(result), (5, SECRET.to_owned()));
    assert!(!out.contains("fbx_"), "{out}");
    assert_eq!(fake.total(), 0);
}

#[tokio::test]
async fn a_secret_the_validator_finds_is_exit_5_and_sends_nothing() {
    let home = Home::new();
    home.put("leak", r#"{"claude_md":"see github_pat_x"}"#, "local");
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, _) = home.cli(addr, &["push", "leak"]).await;
    assert_eq!(refusal(result), (5, SECRET.to_owned()));
    assert_eq!(fake.total(), 0);
}

#[tokio::test]
async fn a_secret_in_dry_run_is_refused_too() {
    let home = Home::new();
    home.put("leak", r#"{"claude_md":"see github_pat_x"}"#, "local");
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["push", "leak", "--dry-run"]).await;
    assert_eq!(refusal(result), (5, SECRET.to_owned()));
    assert_eq!(out, "");
}

#[tokio::test]
async fn push_all_checks_every_ref_before_the_first_call() {
    let home = Home::new();
    home.put("alpha", ALPHA, "local");
    home.put("zeta", r#"{"claude_md":"see github_pat_x"}"#, "local");
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, _) = home.cli(addr, &["push", "--all"]).await;
    assert_eq!(refusal(result), (5, SECRET.to_owned()));
    assert_eq!(fake.total(), 0);
}

#[tokio::test]
async fn push_all_sends_every_ref_but_baselines() {
    let home = Home::new();
    home.put("alpha", ALPHA, "local");
    home.put("beta", BETA, "server");
    home.put("baseline", r#"{"claude_md":"before"}"#, "baseline");
    home.put("old", r#"{"claude_md":"older"}"#, "baseline");
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["push", "--all"]).await;
    result.unwrap();
    let names: Vec<String> = fake.calls().into_iter().map(|c| c.name).collect();
    assert_eq!(names, ["alpha", "beta"]);
    assert!(out.contains("skipped baseline: baseline\n"), "{out}");
    assert!(out.contains("skipped old: baseline\n"), "{out}");
}

#[tokio::test]
async fn an_unknown_ref_sends_nothing() {
    let home = Home::new();
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, _) = home.cli(addr, &["push", "nope"]).await;
    let (code, _) = refusal(result);
    assert_eq!(code, 1);
    assert_eq!(fake.total(), 0);
}

#[tokio::test]
async fn a_tampered_object_is_exit_5_and_sends_nothing() {
    let home = Home::new();
    let hash = home.put("alpha", ALPHA, "local");
    let object = home
        .store_path()
        .join("objects")
        .join(format!("{hash}.json"));
    let mut perms = std::fs::metadata(&object).unwrap().permissions();
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "the test rewrites a read-only store object"
    )]
    perms.set_readonly(false);
    std::fs::set_permissions(&object, perms).unwrap();
    std::fs::write(&object, BETA).unwrap();
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, _) = home.cli(addr, &["push", "alpha"]).await;
    assert_eq!(refusal(result).0, 5);
    assert_eq!(fake.total(), 0);
}

async fn status_case(reply: Reply) -> (u8, String, usize) {
    let home = Home::new();
    home.put("alpha", ALPHA, "local");
    let fake = Fake::new(reply);
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["push", "alpha"]).await;
    assert_eq!(out, "");
    let (code, message) = refusal(result);
    assert!(!message.contains("leak"), "{message}");
    (code, message, fake.calls().len())
}

#[tokio::test]
async fn permission_denied_is_a_fixed_message() {
    assert_eq!(
        status_case(Reply::Status(Code::PermissionDenied)).await,
        (1, PERMISSION_DENIED.to_owned(), 1)
    );
}

#[tokio::test]
async fn unavailable_is_a_fixed_message() {
    assert_eq!(
        status_case(Reply::Status(Code::Unavailable)).await,
        (1, UNAVAILABLE.to_owned(), 1)
    );
}

#[tokio::test]
async fn invalid_argument_is_a_fixed_message() {
    assert_eq!(
        status_case(Reply::Status(Code::InvalidArgument)).await,
        (1, REJECTED.to_owned(), 1)
    );
}

#[tokio::test]
async fn unauthenticated_is_a_fixed_message() {
    assert_eq!(
        status_case(Reply::Status(Code::Unauthenticated)).await,
        (1, UNAUTHENTICATED.to_owned(), 1)
    );
}

#[tokio::test]
async fn resource_exhausted_is_the_oversized_message() {
    assert_eq!(
        status_case(Reply::Status(Code::ResourceExhausted)).await,
        (1, OVERSIZED.to_owned(), 1)
    );
}

#[tokio::test]
async fn any_other_status_is_the_generic_message() {
    assert_eq!(
        status_case(Reply::Status(Code::Internal)).await,
        (1, FAILED.to_owned(), 1)
    );
}

#[tokio::test]
async fn a_reply_over_the_message_cap_is_the_oversized_message() {
    assert_eq!(status_case(Reply::Huge).await, (1, OVERSIZED.to_owned(), 1));
}

#[tokio::test]
async fn a_reply_hash_that_differs_is_exit_5() {
    assert_eq!(
        status_case(Reply::WrongHash).await,
        (5, MISMATCH.to_owned(), 1)
    );
}

#[test]
fn push_needs_a_name_or_all_and_not_both() {
    assert!(Cli::try_parse_from(["fleet", "profile", "push"]).is_err());
    assert!(Cli::try_parse_from(["fleet", "profile", "push", "a", "--all"]).is_err());
    assert!(Cli::try_parse_from(["fleet", "profile", "push", "--all", "--as", "b"]).is_err());
    assert!(Cli::try_parse_from(["fleet", "profile", "push", "--all"]).is_ok());
}
