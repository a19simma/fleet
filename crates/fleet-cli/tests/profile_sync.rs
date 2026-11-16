//! `fleet profile push` and `pull` against a fake `FleetProfiles` server: the requests they
//! send, the checks before any call, `--dry-run`, `--as`, `--all`, `name@version`, the mapping of
//! every reply state and hostile-table rows 13 to 19 for pull, each asserting the store is
//! unchanged, and `push --all` and `pull --all`: paging, the page cap, a repeated page and one
//! failing item reported while the rest go on, a pulled ref refreshed, a local ref skipped and
//! a page longer than `PULL_PAGE` refused. The tests live in their own binary because each
//! one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use fleet_cli::profile::local::{NAME_TAKEN, SECRET};
use fleet_cli::profile_store::{RefEntry, RefName, Store, resolve_store_root};
use fleet_cli::profile_sync::all::{
    LIST_REFUSED, MAX_PULL_PAGES, PAGE_OVERSIZED, PARTIAL, PULL_NAME,
};
use fleet_cli::profile_sync::pull::{
    BAD_VERSION, HASH_MISMATCH, MALFORMED, NOT_CANONICAL, NOT_FOUND, PULL_FAILED, PULL_INVALID,
    PULL_PATH, PULL_PERMISSION_DENIED, PULL_REJECTED, PULL_UNAVAILABLE, REPLY_OVERSIZED, STALE,
    WRONG_PROFILE,
};
use fleet_cli::profile_sync::{
    FAILED, MISMATCH, OVERSIZED, PERMISSION_DENIED, REJECTED, UNAUTHENTICATED, UNAVAILABLE,
};
use fleet_cli::{Cli, CliError, run};
use fleet_core::Profile;
use fleet_core::profile::pull::MAX_PROFILE_JSON_BYTES;
use fleet_proto::v1::fleet_profiles_server::{FleetProfiles, FleetProfilesServer};
use fleet_proto::v1::{
    CreateProfileRequest, GetProfileRequest, ListInlineContentReply, ListInlineContentRequest,
    ListProfilesReply, ListProfilesRequest, Profile as WireProfile, ProfileSummary, ProfileVersion,
    ShareProfileRequest, UnshareProfileRequest,
};
use fleet_proto::{MAX_PROFILE_MESSAGE_BYTES, PULL_PAGE};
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
    DenyName(&'static str),
}

#[derive(Clone)]
struct Served {
    name: String,
    version: u32,
    hash: String,
    content: String,
}

impl Served {
    fn of(json: &str) -> Self {
        let hash = Profile::from_stored_json(json.as_bytes())
            .unwrap()
            .hash()
            .to_string();
        Self::raw(json, &hash)
    }

    fn raw(content: &str, hash: &str) -> Self {
        Self {
            name: "alpha".into(),
            version: 3,
            hash: hash.into(),
            content: content.into(),
        }
    }

    fn named(name: &str, json: &str) -> Self {
        Self {
            name: name.into(),
            ..Self::of(json)
        }
    }
}

#[derive(Clone)]
enum Get {
    Found(Served),
    Status(Code),
    Huge,
    ByName(Vec<Served>),
    Any(&'static str),
}

#[derive(Clone)]
enum List {
    Off,
    Pages(Vec<Vec<&'static str>>),
    Count(usize),
    Wide(usize),
    Repeat,
}

#[derive(Clone)]
struct Fake {
    reply: Reply,
    get: Get,
    list: List,
    calls: Arc<Mutex<Vec<CreateProfileRequest>>>,
    gets: Arc<Mutex<Vec<GetProfileRequest>>>,
    lists: Arc<Mutex<Vec<ListProfilesRequest>>>,
    other: Arc<Mutex<usize>>,
}

impl Fake {
    fn new(reply: Reply) -> Self {
        Self {
            reply,
            get: Get::Status(Code::Unimplemented),
            list: List::Off,
            calls: Arc::default(),
            gets: Arc::default(),
            lists: Arc::default(),
            other: Arc::default(),
        }
    }

    fn serving(get: Get) -> Self {
        Self {
            get,
            ..Self::new(Reply::Status(Code::Unimplemented))
        }
    }

    fn listing(get: Get, list: List) -> Self {
        Self {
            list,
            ..Self::serving(get)
        }
    }

    fn lists(&self) -> Vec<ListProfilesRequest> {
        self.lists.lock().unwrap().clone()
    }

    fn calls(&self) -> Vec<CreateProfileRequest> {
        self.calls.lock().unwrap().clone()
    }

    fn gets(&self) -> Vec<GetProfileRequest> {
        self.gets.lock().unwrap().clone()
    }

    fn total(&self) -> usize {
        self.calls.lock().unwrap().len()
            + self.gets.lock().unwrap().len()
            + self.lists.lock().unwrap().len()
            + *self.other.lock().unwrap()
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
            Reply::DenyName(name) if request.name == name => {
                Err(Status::permission_denied("server detail \u{1b}[31m leak"))
            }
            Reply::DenyName(_) => Ok(Response::new(version(true, hash, String::new()))),
        }
    }

    async fn get_profile(
        &self,
        request: Request<GetProfileRequest>,
    ) -> Result<Response<ProfileVersion>, Status> {
        let request = request.into_inner();
        self.gets
            .lock()
            .map_err(|_| Status::internal("poisoned"))?
            .push(request.clone());
        let found = |served: Served| ProfileVersion {
            name: served.name,
            version: served.version,
            hash: served.hash,
            content_json: served.content,
            owner: "Ada \u{1b}[31m Lovelace".into(),
            ..ProfileVersion::default()
        };
        match self.get.clone() {
            Get::Found(served) => Ok(Response::new(found(served))),
            Get::Status(code) => Err(Status::new(code, "server detail \u{1b}[31m leak")),
            Get::Huge => Ok(Response::new(found(Served::raw(
                &"x".repeat(MAX_PROFILE_MESSAGE_BYTES + 1),
                &"0".repeat(64),
            )))),
            Get::ByName(all) => all
                .into_iter()
                .find(|served| served.name == request.name)
                .map(|served| Response::new(found(served)))
                .ok_or_else(|| Status::not_found("fake")),
            Get::Any(json) => Ok(Response::new(found(Served::named(&request.name, json)))),
        }
    }

    async fn list_profiles(
        &self,
        request: Request<ListProfilesRequest>,
    ) -> Result<Response<ListProfilesReply>, Status> {
        if matches!(self.list, List::Off) {
            return self.other();
        }
        let index = {
            let mut lists = self
                .lists
                .lock()
                .map_err(|_| Status::internal("poisoned"))?;
            lists.push(request.into_inner());
            lists.len() - 1
        };
        let names: Vec<String> = match &self.list {
            List::Pages(pages) => pages
                .get(index)
                .map(|page| page.iter().map(|n| (*n).to_owned()).collect())
                .unwrap_or_default(),
            List::Count(count) if index < *count => vec![format!("p{index:05}")],
            List::Wide(width) if index == 0 => (0..*width).map(|i| format!("w{i:05}")).collect(),
            List::Off | List::Count(_) | List::Wide(_) => Vec::new(),
            List::Repeat => vec!["alpha".to_owned()],
        };
        Ok(Response::new(ListProfilesReply {
            profiles: names
                .into_iter()
                .map(|name| ProfileSummary {
                    name,
                    latest_version: 3,
                    ..ProfileSummary::default()
                })
                .collect(),
        }))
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

    async fn list_inline_content(
        &self,
        _request: Request<ListInlineContentRequest>,
    ) -> Result<Response<ListInlineContentReply>, Status> {
        Err(Status::unimplemented("fake"))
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
        self.put_as(name, json, origin, "capture")
    }

    fn put_as(&self, name: &str, json: &str, origin: &str, provenance: &str) -> String {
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
                provenance: provenance.into(),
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
async fn push_all_reports_a_refused_ref_and_pushes_the_rest() {
    let home = Home::new();
    home.put("alpha", ALPHA, "local");
    home.put("mid", r#"{"claude_md":"see github_pat_x"}"#, "local");
    home.put("zeta", BETA, "local");
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["push", "--all"]).await;
    assert_eq!(refusal(result), (5, PARTIAL.to_owned()));
    let names: Vec<String> = fake.calls().into_iter().map(|c| c.name).collect();
    assert_eq!(names, ["alpha", "zeta"]);
    assert!(out.contains(&format!("failed mid: {SECRET}\n")), "{out}");
    assert!(!out.contains("github_pat"), "{out}");
}

#[tokio::test]
async fn push_all_reports_a_server_failure_and_pushes_the_rest() {
    let home = Home::new();
    home.put("alpha", ALPHA, "local");
    home.put("beta", BETA, "local");
    home.put("gamma", r#"{"claude_md":"gamma"}"#, "local");
    let fake = Fake::new(Reply::DenyName("beta"));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["push", "--all"]).await;
    assert_eq!(refusal(result), (1, PARTIAL.to_owned()));
    let names: Vec<String> = fake.calls().into_iter().map(|c| c.name).collect();
    assert_eq!(names, ["alpha", "beta", "gamma"]);
    assert!(
        out.contains(&format!("failed beta: {PERMISSION_DENIED}\n")),
        "{out}"
    );
    assert!(out.contains("local: gamma\n"), "{out}");
    assert!(!out.contains("leak"), "{out}");
}

#[tokio::test]
async fn push_all_sends_local_and_changed_refs_and_skips_pulled_ones() {
    let home = Home::new();
    home.put("alpha", ALPHA, "local");
    home.put("beta", BETA, "server=x owner=y name=beta version=1");
    home.put_as(
        "gamma",
        r#"{"claude_md":"gamma"}"#,
        "server=x owner=y name=gamma version=1",
        "pull",
    );
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["push", "--all"]).await;
    result.unwrap();
    let names: Vec<String> = fake.calls().into_iter().map(|c| c.name).collect();
    assert_eq!(names, ["alpha", "beta"]);
    assert!(out.contains("skipped gamma: pulled\n"), "{out}");
}

#[tokio::test]
async fn push_all_dry_run_reports_and_sends_nothing() {
    let home = Home::new();
    let alpha = home.put("alpha", ALPHA, "local");
    home.put("mid", r#"{"claude_md":"see github_pat_x"}"#, "local");
    let before = store_state(&home);
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["push", "--all", "--dry-run"]).await;
    assert_eq!(refusal(result), (5, PARTIAL.to_owned()));
    assert_eq!(fake.total(), 0);
    assert_eq!(store_state(&home), before);
    assert!(
        out.contains(&format!("would push alpha as alpha {alpha}\n")),
        "{out}"
    );
    assert!(out.contains(&format!("failed mid: {SECRET}\n")), "{out}");
}

#[tokio::test]
async fn push_all_dry_run_control_with_no_failure_exits_0() {
    let home = Home::new();
    home.put("alpha", ALPHA, "local");
    let fake = Fake::new(Reply::Created(true));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["push", "--all", "--dry-run"]).await;
    result.unwrap();
    assert_eq!(fake.total(), 0);
    assert!(out.starts_with("would push alpha as alpha "), "{out}");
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

fn store_state(home: &Home) -> Vec<(String, Vec<u8>)> {
    let root = home.store_path();
    let mut state = Vec::new();
    let refs = root.join("refs.json");
    if let Ok(bytes) = std::fs::read(&refs) {
        state.push(("refs.json".to_owned(), bytes));
    }
    if let Ok(entries) = std::fs::read_dir(root.join("objects")) {
        for entry in entries {
            let entry = entry.unwrap();
            state.push((
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read(entry.path()).unwrap(),
            ));
        }
    }
    state.sort();
    state
}

async fn pull_refused(get: Get, args: &[&str]) -> (u8, String) {
    let home = Home::new();
    home.put("other", BETA, "local");
    let before = store_state(&home);
    let fake = Fake::serving(get);
    let addr = serve(fake.clone()).await;
    let mut full = vec!["pull"];
    full.extend_from_slice(args);
    let (result, out) = home.cli(addr, &full).await;
    assert_eq!(out, "");
    let (code, message) = refusal(result);
    assert!(!message.contains("leak"), "{message}");
    assert_eq!(store_state(&home), before, "the store changed on a refusal");
    (code, message)
}

async fn pull_json(json: &str) -> (u8, String) {
    pull_refused(Get::Found(Served::of(json)), &["alpha"]).await
}

async fn pull_raw(content: &str) -> (u8, String) {
    pull_refused(
        Get::Found(Served::raw(content, &"a".repeat(64))),
        &["alpha"],
    )
    .await
}

#[tokio::test]
async fn pull_stores_the_object_under_its_hash_and_the_ref() {
    let home = Home::new();
    let fake = Fake::serving(Get::Found(Served::of(ALPHA)));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["pull", "alpha"]).await;
    result.unwrap();
    let hash = Profile::from_stored_json(ALPHA.as_bytes())
        .unwrap()
        .hash()
        .to_string();
    assert_eq!(
        out,
        format!("local: alpha\nname: alpha\nversion: 3\nhash: {hash}\nstored: yes\n")
    );
    let gets = fake.gets();
    assert_eq!(gets.len(), 1);
    assert_eq!(gets[0].name, "alpha");
    assert_eq!(gets[0].version, None);
    let objects: Vec<String> = store_state(&home)
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| name != "refs.json")
        .collect();
    assert_eq!(objects, [format!("{hash}.json")]);
    let object = std::fs::read(
        home.store_path()
            .join("objects")
            .join(format!("{hash}.json")),
    )
    .unwrap();
    assert_eq!(object, canonical(ALPHA).into_bytes());
    let store = Store::open(
        &resolve_store_root(
            Some(&home.store_path()),
            None,
            None,
            home.dir.path(),
            home.dir.path(),
        )
        .unwrap(),
    )
    .unwrap();
    let refs = store.read_refs().unwrap();
    let entry = refs.get(&RefName::new("alpha").unwrap()).unwrap();
    assert_eq!(entry.hash.to_string(), hash);
    assert_eq!(entry.provenance, "pull");
    assert!(
        entry.origin.starts_with("server=http://127.0.0.1:"),
        "{}",
        entry.origin
    );
    assert!(
        entry.origin.ends_with(" name=alpha version=3"),
        "{}",
        entry.origin
    );
    assert!(!entry.origin.contains('\u{1b}'), "{}", entry.origin);
}

#[tokio::test]
async fn pull_at_a_version_asks_for_it_and_as_names_the_ref() {
    let home = Home::new();
    let fake = Fake::serving(Get::Found(Served::of(ALPHA)));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["pull", "alpha@3", "--as", "mine"]).await;
    result.unwrap();
    assert_eq!(fake.gets()[0].version, Some(3));
    assert!(
        out.starts_with("local: mine\nname: alpha\nversion: 3\n"),
        "{out}"
    );
    let state = store_state(&home);
    let refs = String::from_utf8(state[state.len() - 1].1.clone()).unwrap();
    assert!(refs.contains("\"mine\""), "{refs}");
    assert!(!refs.contains("\"alpha\""), "{refs}");
}

#[tokio::test]
async fn pull_dry_run_verifies_and_stores_nothing() {
    let home = Home::new();
    let fake = Fake::serving(Get::Found(Served::of(ALPHA)));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["pull", "alpha", "--dry-run"]).await;
    result.unwrap();
    let hash = Profile::from_stored_json(ALPHA.as_bytes())
        .unwrap()
        .hash()
        .to_string();
    assert_eq!(out, format!("would pull alpha@3 as alpha {hash}\n"));
    assert_eq!(store_state(&home), Vec::new());
}

#[tokio::test]
async fn pull_of_the_same_version_again_stores_nothing_new() {
    let home = Home::new();
    let fake = Fake::serving(Get::Found(Served::of(ALPHA)));
    let addr = serve(fake.clone()).await;
    home.cli(addr, &["pull", "alpha"]).await.0.unwrap();
    let before = store_state(&home);
    let (result, out) = home.cli(addr, &["pull", "alpha"]).await;
    result.unwrap();
    assert!(out.ends_with("stored: no\n"), "{out}");
    assert_eq!(store_state(&home), before);
}

#[tokio::test]
async fn pull_onto_a_taken_name_is_exit_4_and_stores_nothing() {
    let home = Home::new();
    home.put("alpha", BETA, "local");
    let before = store_state(&home);
    let fake = Fake::serving(Get::Found(Served::of(ALPHA)));
    let addr = serve(fake.clone()).await;
    let (result, _) = home.cli(addr, &["pull", "alpha"]).await;
    assert_eq!(refusal(result), (4, NAME_TAKEN.to_owned()));
    assert_eq!(store_state(&home), before);
}

#[tokio::test]
async fn pull_bad_arguments_send_nothing() {
    let cases = [
        (vec!["pull", "alpha@0"], BAD_VERSION),
        (vec!["pull", "alpha@x"], BAD_VERSION),
        (vec!["pull", "alpha@+3"], BAD_VERSION),
        (vec!["pull", "alpha@"], BAD_VERSION),
        (vec!["pull", "alpha@4294967296"], BAD_VERSION),
    ];
    for (args, want) in cases {
        let home = Home::new();
        let fake = Fake::serving(Get::Found(Served::of(ALPHA)));
        let addr = serve(fake.clone()).await;
        let (result, _) = home.cli(addr, &args).await;
        let error = result.unwrap_err();
        assert_eq!(error.to_string(), want, "{args:?}");
        assert_eq!(fake.total(), 0, "{args:?}");
    }
}

#[tokio::test]
async fn pull_as_a_reserved_or_invalid_local_name_sends_nothing() {
    let cases: [&[&str]; 4] = [
        &["pull", "alpha", "--as", "Baseline"],
        &["pull", "baseline"],
        &["pull", "@3"],
        &["pull", "alpha", "--as", "a/b"],
    ];
    for args in cases {
        let home = Home::new();
        let fake = Fake::serving(Get::Found(Served::of(ALPHA)));
        let addr = serve(fake.clone()).await;
        let (result, _) = home.cli(addr, args).await;
        assert!(result.is_err(), "{args:?}");
        assert_eq!(fake.total(), 0, "{args:?}");
        assert_eq!(store_state(&home), Vec::new(), "{args:?}");
    }
}

#[tokio::test]
async fn pull_not_found_is_a_fixed_message() {
    assert_eq!(
        pull_refused(Get::Status(Code::NotFound), &["alpha"]).await,
        (1, NOT_FOUND.to_owned())
    );
}

#[tokio::test]
async fn pull_permission_denied_is_a_fixed_message() {
    assert_eq!(
        pull_refused(Get::Status(Code::PermissionDenied), &["alpha"]).await,
        (1, PULL_PERMISSION_DENIED.to_owned())
    );
}

#[tokio::test]
async fn pull_unavailable_is_a_fixed_message() {
    assert_eq!(
        pull_refused(Get::Status(Code::Unavailable), &["alpha"]).await,
        (1, PULL_UNAVAILABLE.to_owned())
    );
}

#[tokio::test]
async fn pull_invalid_argument_is_a_fixed_message() {
    assert_eq!(
        pull_refused(Get::Status(Code::InvalidArgument), &["alpha"]).await,
        (1, PULL_REJECTED.to_owned())
    );
}

#[tokio::test]
async fn pull_unauthenticated_is_a_fixed_message() {
    assert_eq!(
        pull_refused(Get::Status(Code::Unauthenticated), &["alpha"]).await,
        (1, UNAUTHENTICATED.to_owned())
    );
}

#[tokio::test]
async fn pull_any_other_status_is_the_generic_message() {
    assert_eq!(
        pull_refused(Get::Status(Code::Internal), &["alpha"]).await,
        (1, PULL_FAILED.to_owned())
    );
}

#[tokio::test]
async fn pull_resource_exhausted_is_exit_5_oversized() {
    assert_eq!(
        pull_refused(Get::Status(Code::ResourceExhausted), &["alpha"]).await,
        (5, REPLY_OVERSIZED.to_owned())
    );
}

#[tokio::test]
async fn pull_reply_over_the_message_cap_is_exit_5_oversized() {
    assert_eq!(
        pull_refused(Get::Huge, &["alpha"]).await,
        (5, REPLY_OVERSIZED.to_owned())
    );
}

#[tokio::test]
async fn row_13_a_duplicate_key_at_every_level_is_refused() {
    let cases = [
        r#"{"claude_md":"a","claude_md":"b"}"#,
        r#"{"settings":{"model":"a","model":"b"}}"#,
        r#"{"settings":{"permissions":{"allow":["Read"],"allow":["Edit"]}}}"#,
        r#"{"skills":[{"files":[{"path":"SKILL.md","text":"x"}],"name":"s","name":"t"}]}"#,
    ];
    for json in cases {
        assert_eq!(pull_raw(json).await, (5, MALFORMED.to_owned()), "{json}");
    }
}

#[tokio::test]
async fn row_14_an_unknown_field_anywhere_is_refused() {
    let cases = [
        r#"{"hooks":{}}"#,
        r#"{"mcpServers":{}}"#,
        r#"{"environment":"x"}"#,
        r#"{"settings":{"hooks":{}}}"#,
        r#"{"skills":[{"extra":1,"name":"s"}]}"#,
    ];
    for json in cases {
        assert_eq!(pull_raw(json).await, (5, MALFORMED.to_owned()), "{json}");
    }
}

#[tokio::test]
async fn row_15_a_reply_hash_that_differs_is_exit_5() {
    let mut served = Served::of(ALPHA);
    served.hash = Profile::from_stored_json(BETA.as_bytes())
        .unwrap()
        .hash()
        .to_string();
    assert_eq!(
        pull_refused(Get::Found(served), &["alpha"]).await,
        (5, HASH_MISMATCH.to_owned())
    );
    let mut malformed = Served::of(ALPHA);
    malformed.hash = "Z".repeat(64);
    assert_eq!(
        pull_refused(Get::Found(malformed), &["alpha"]).await,
        (5, HASH_MISMATCH.to_owned())
    );
}

#[tokio::test]
async fn row_16_non_canonical_bytes_are_exit_5() {
    let json = r#"{"model":"m","claude_md":"alpha"}"#;
    let hash = Profile::from_stored_json(json.as_bytes())
        .unwrap()
        .hash()
        .to_string();
    for content in [json, r#"{ "claude_md": "alpha" }"#] {
        let mut served = Served::raw(content, &hash);
        if content.contains(' ') {
            served.hash = Profile::from_stored_json(ALPHA.as_bytes())
                .unwrap()
                .hash()
                .to_string();
        }
        assert_eq!(
            pull_refused(Get::Found(served), &["alpha"]).await,
            (5, NOT_CANONICAL.to_owned()),
            "{content}"
        );
    }
}

#[tokio::test]
async fn row_17_a_reply_for_another_version_or_name_is_exit_5() {
    assert_eq!(
        pull_refused(Get::Found(Served::of(ALPHA)), &["alpha@2"]).await,
        (5, WRONG_PROFILE.to_owned())
    );
    let mut renamed = Served::of(ALPHA);
    renamed.name = "beta".into();
    assert_eq!(
        pull_refused(Get::Found(renamed), &["alpha"]).await,
        (5, WRONG_PROFILE.to_owned())
    );
}

#[tokio::test]
async fn row_18_a_profile_one_byte_over_the_cap_is_exit_5() {
    let filler = MAX_PROFILE_JSON_BYTES + 1 - r#"{"claude_md":""}"#.len();
    let content = format!(r#"{{"claude_md":"{}"}}"#, "x".repeat(filler));
    assert_eq!(content.len(), MAX_PROFILE_JSON_BYTES + 1);
    assert_eq!(pull_raw(&content).await, (5, REPLY_OVERSIZED.to_owned()));
}

#[tokio::test]
async fn row_18_control_a_profile_at_the_cap_passes_the_size_check() {
    let filler = MAX_PROFILE_JSON_BYTES - r#"{"claude_md":""}"#.len();
    let content = format!(r#"{{"claude_md":"{}"}}"#, "x".repeat(filler));
    assert_eq!(pull_raw(&content).await, (5, HASH_MISMATCH.to_owned()));
}

fn context_files(count: usize, bytes: usize) -> String {
    let files: Vec<String> = (0..count)
        .map(|i| format!(r#"{{"path":"f{i:03}.md","text":"{}"}}"#, "x".repeat(bytes)))
        .collect();
    format!(r#"{{"context_files":[{}]}}"#, files.join(","))
}

#[tokio::test]
async fn row_19_a_file_count_or_size_over_a_cap_is_refused() {
    let cases = [
        context_files(1, 256 * 1024 + 1),
        context_files(65, 1),
        context_files(17, 4 * 1024 * 1024 / 17 + 1),
    ];
    for json in &cases {
        assert_eq!(pull_json(json).await, (5, PULL_INVALID.to_owned()));
    }
}

#[tokio::test]
async fn row_19_control_files_at_the_caps_are_stored() {
    let home = Home::new();
    let fake = Fake::serving(Get::Found(Served::of(&context_files(64, 1))));
    let addr = serve(fake.clone()).await;
    home.cli(addr, &["pull", "alpha"]).await.0.unwrap();
}

#[tokio::test]
async fn a_profile_the_validator_refuses_is_exit_5() {
    assert_eq!(
        pull_json(r#"{"claude_md":"see github_pat_x"}"#).await,
        (5, PULL_INVALID.to_owned())
    );
}

#[tokio::test]
async fn a_path_the_guard_refuses_is_exit_5() {
    assert_eq!(
        pull_json(
            r#"{"context_files":[{"path":"Notes/A.md","text":"x"},{"path":"notes/a.md","text":"y"}]}"#
        )
        .await,
        (5, PULL_PATH.to_owned())
    );
}

fn ref_names(home: &Home) -> Vec<String> {
    let refs = std::fs::read(home.store_path().join("refs.json")).unwrap_or_default();
    let value: serde_json::Value = serde_json::from_slice(&refs).unwrap_or_default();
    let mut names: Vec<String> = value
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    names
}

#[tokio::test]
async fn pull_all_follows_every_page_and_stores_every_profile() {
    let home = Home::new();
    let fake = Fake::listing(
        Get::ByName(vec![
            Served::named("alpha", ALPHA),
            Served::named("beta", BETA),
            Served::named("gamma", r#"{"claude_md":"gamma"}"#),
        ]),
        List::Pages(vec![vec!["alpha", "beta"], vec!["gamma"]]),
    );
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["pull", "--all"]).await;
    result.unwrap();
    let after: Vec<Option<String>> = fake.lists().into_iter().map(|l| l.after_name).collect();
    assert_eq!(after, [None, Some("beta".into()), Some("gamma".into())]);
    let gets: Vec<String> = fake.gets().into_iter().map(|g| g.name).collect();
    assert_eq!(gets, ["alpha", "beta", "gamma"]);
    assert!(fake.gets().iter().all(|g| g.version.is_none()));
    assert_eq!(ref_names(&home), ["alpha", "beta", "gamma"]);
    assert!(out.contains("local: gamma\n"), "{out}");
}

#[tokio::test]
async fn pull_all_refuses_a_hostile_item_and_stores_the_rest() {
    let home = Home::new();
    let fake = Fake::listing(
        Get::ByName(vec![
            Served::named("alpha", ALPHA),
            Served::named("beta", BETA),
            Served::named(
                "gamma",
                r#"{"context_files":[{"path":"Notes/A.md","text":"x"},{"path":"notes/a.md","text":"y"}]}"#,
            ),
        ]),
        List::Pages(vec![vec!["alpha", "evil\u{1b}[31m/../x", "beta", "gamma"]]),
    );
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["pull", "--all"]).await;
    assert_eq!(refusal(result), (5, PARTIAL.to_owned()));
    assert!(out.contains(&format!("failed #2: {PULL_NAME}\n")), "{out}");
    assert!(
        out.contains(&format!("failed gamma: {PULL_PATH}\n")),
        "{out}"
    );
    assert!(!out.contains('\u{1b}'), "{out}");
    assert!(!out.contains("evil"), "{out}");
    assert_eq!(ref_names(&home), ["alpha", "beta"]);
    let gets: Vec<String> = fake.gets().into_iter().map(|g| g.name).collect();
    assert_eq!(gets, ["alpha", "beta", "gamma"]);
}

#[tokio::test]
async fn pull_all_refuses_a_listed_baseline_name() {
    let home = Home::new();
    let fake = Fake::listing(
        Get::ByName(vec![Served::named("alpha", ALPHA)]),
        List::Pages(vec![vec!["Baseline", "alpha"]]),
    );
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["pull", "--all"]).await;
    assert_eq!(refusal(result), (5, PARTIAL.to_owned()));
    assert!(out.contains(&format!("failed #1: {PULL_NAME}\n")), "{out}");
    assert_eq!(ref_names(&home), ["alpha"]);
}

#[tokio::test]
async fn pull_all_refuses_a_repeated_page_and_stores_nothing() {
    let home = Home::new();
    let fake = Fake::listing(Get::Any(ALPHA), List::Repeat);
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["pull", "--all"]).await;
    assert_eq!(refusal(result), (5, LIST_REFUSED.to_owned()));
    assert_eq!(fake.lists().len(), 2);
    assert_eq!(fake.gets().len(), 0);
    assert_eq!(store_state(&home), Vec::new());
    assert_eq!(out, "");
}

#[tokio::test]
async fn pull_all_refuses_a_list_past_the_page_cap() {
    let home = Home::new();
    let fake = Fake::listing(Get::Any(ALPHA), List::Count(MAX_PULL_PAGES));
    let addr = serve(fake.clone()).await;
    let (result, _) = home.cli(addr, &["pull", "--all", "--dry-run"]).await;
    assert_eq!(refusal(result), (5, LIST_REFUSED.to_owned()));
    assert_eq!(fake.lists().len(), MAX_PULL_PAGES);
    assert_eq!(fake.gets().len(), 0);
}

#[tokio::test]
async fn pull_all_control_a_list_one_page_under_the_cap_is_pulled() {
    let home = Home::new();
    let fake = Fake::listing(Get::Any(ALPHA), List::Count(MAX_PULL_PAGES - 1));
    let addr = serve(fake.clone()).await;
    let (result, _) = home.cli(addr, &["pull", "--all", "--dry-run"]).await;
    result.unwrap();
    assert_eq!(fake.lists().len(), MAX_PULL_PAGES);
    assert_eq!(fake.gets().len(), MAX_PULL_PAGES - 1);
}

fn ref_hash(home: &Home, name: &str) -> Option<String> {
    let refs = std::fs::read(home.store_path().join("refs.json")).unwrap_or_default();
    let value: serde_json::Value = serde_json::from_slice(&refs).unwrap_or_default();
    value
        .get(name)
        .and_then(|entry| entry.get("hash"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

fn ref_origin(home: &Home, name: &str) -> String {
    let refs = std::fs::read(home.store_path().join("refs.json")).unwrap_or_default();
    let value: serde_json::Value = serde_json::from_slice(&refs).unwrap_or_default();
    value
        .get(name)
        .and_then(|entry| entry.get("origin"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .unwrap_or_default()
}

async fn served_origin(addr: SocketAddr) -> String {
    let scratch = Home::new();
    let (result, out) = scratch.cli(addr, &["pull", "--all"]).await;
    assert!(result.is_ok(), "{out}");
    ref_origin(&scratch, "alpha")
}

fn alpha_at(version: u32, json: &str) -> Fake {
    let served = Served {
        version,
        ..Served::named("alpha", json)
    };
    Fake::listing(
        Get::ByName(vec![served]),
        List::Pages(vec![vec!["alpha"], vec![], vec!["alpha"]]),
    )
}

#[tokio::test]
async fn pull_all_refreshes_a_pulled_ref_to_the_newer_server_version() {
    let home = Home::new();
    let fake = alpha_at(2, BETA);
    let new = Served::of(BETA).hash;
    let addr = serve(fake.clone()).await;
    let origin = served_origin(addr).await;
    assert!(origin.ends_with(" name=alpha version=2"), "{origin}");
    let old = home.put_as(
        "alpha",
        ALPHA,
        &origin.replace(" version=2", " version=1"),
        "pull",
    );
    let (result, out) = home.cli(addr, &["pull", "--all"]).await;
    assert!(result.is_ok(), "{out}");
    assert_ne!(old, new);
    assert_eq!(ref_hash(&home, "alpha"), Some(new));
    assert!(out.contains("version: 2\n"), "{out}");
    assert!(out.contains("stored: yes\n"), "{out}");
}

#[tokio::test]
async fn pull_all_control_an_unchanged_pulled_ref_stores_nothing_new() {
    let home = Home::new();
    let fake = Fake::listing(
        Get::ByName(vec![Served::named("alpha", ALPHA)]),
        List::Pages(vec![vec!["alpha"], vec![], vec!["alpha"]]),
    );
    let addr = serve(fake.clone()).await;
    let (first, _) = home.cli(addr, &["pull", "--all"]).await;
    first.unwrap();
    let before = store_state(&home);
    let (result, out) = home.cli(addr, &["pull", "--all"]).await;
    result.unwrap();
    assert!(out.contains("stored: no\n"), "{out}");
    assert_eq!(store_state(&home), before);
}

#[tokio::test]
async fn pull_all_skips_a_local_ref_and_reports_it() {
    let home = Home::new();
    let local = home.put("alpha", ALPHA, "local");
    let batch = home.put_as("beta", ALPHA, "s", "batch=b1 job=j1");
    let fake = Fake::listing(
        Get::ByName(vec![
            Served::named("alpha", BETA),
            Served::named("beta", BETA),
            Served::named("gamma", BETA),
        ]),
        List::Pages(vec![vec!["alpha", "beta", "gamma"]]),
    );
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["pull", "--all"]).await;
    assert!(result.is_ok(), "{out}");
    assert!(out.contains("skipped alpha: local\n"), "{out}");
    assert!(out.contains("skipped beta: batch\n"), "{out}");
    assert_eq!(ref_hash(&home, "alpha"), Some(local));
    assert_eq!(ref_hash(&home, "beta"), Some(batch));
    let gets: Vec<String> = fake.gets().into_iter().map(|g| g.name).collect();
    assert_eq!(gets, ["gamma"]);
    assert_eq!(ref_names(&home), ["alpha", "beta", "gamma"]);
}

#[tokio::test]
async fn pull_all_refuses_a_page_longer_than_pull_page_and_stores_nothing() {
    let home = Home::new();
    let fake = Fake::listing(Get::Any(ALPHA), List::Wide(PULL_PAGE as usize + 1));
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["pull", "--all"]).await;
    assert_eq!(refusal(result), (5, PAGE_OVERSIZED.to_owned()));
    assert_eq!(fake.lists().len(), 1);
    assert_eq!(fake.gets().len(), 0);
    assert_eq!(store_state(&home), Vec::new());
    assert_eq!(out, "");
}

#[tokio::test]
async fn pull_all_control_a_page_of_exactly_pull_page_is_pulled() {
    let home = Home::new();
    let fake = Fake::listing(Get::Any(ALPHA), List::Wide(PULL_PAGE as usize));
    let addr = serve(fake.clone()).await;
    let (result, _) = home.cli(addr, &["pull", "--all", "--dry-run"]).await;
    result.unwrap();
    assert_eq!(fake.lists().len(), 2);
    assert_eq!(fake.gets().len(), PULL_PAGE as usize);
}

#[tokio::test]
async fn pull_all_dry_run_verifies_and_stores_nothing() {
    let home = Home::new();
    let fake = Fake::listing(
        Get::ByName(vec![
            Served::named("alpha", ALPHA),
            Served::named("beta", BETA),
        ]),
        List::Pages(vec![vec!["alpha", "beta"]]),
    );
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["pull", "--all", "--dry-run"]).await;
    result.unwrap();
    assert!(out.contains("would pull alpha@3 as alpha "), "{out}");
    assert!(out.contains("would pull beta@3 as beta "), "{out}");
    assert_eq!(store_state(&home), Vec::new());
    assert_eq!(fake.calls().len(), 0);
}

#[test]
fn pull_needs_a_name_or_all_and_all_takes_no_as() {
    let parse = |args: &[&str]| {
        let mut full = vec!["fleet", "profile", "pull"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full).is_ok()
    };
    assert!(!parse(&[]));
    assert!(!parse(&["alpha", "--all"]));
    assert!(!parse(&["--all", "--as", "x"]));
    assert!(parse(&["--all"]));
    assert!(parse(&["alpha"]));
}

mod from_batch {
    //! `fleet profile pull --from-batch` against fake `FleetBatches`, `FleetJobs` and
    //! `FleetProfiles` servers.

    use std::collections::HashMap;

    use fleet_cli::profile_sync::all::PULL_NAME;
    use fleet_cli::profile_sync::batch::{
        BATCH_AMBIGUOUS, BATCH_NOT_FOUND, BATCH_TOO_LARGE, JOB_NOT_IN_BATCH, MAX_BATCH_JOBS,
        NO_PROFILE_PIN, PIN_MISMATCH, PROFILE_NOT_IN_BATCH,
    };
    use fleet_proto::v1::fleet_batches_server::{FleetBatches, FleetBatchesServer};
    use fleet_proto::v1::fleet_jobs_server::{FleetJobs, FleetJobsServer};
    use fleet_proto::v1::{
        CancelJobRequest, GetBatchReply, GetBatchRequest, GetJobPinsReply, GetJobPinsRequest,
        GetJobRequest, Job, LayerPin, ListJobsReply, ListJobsRequest, ProfileRef,
        ReadTranscriptReply, ReadTranscriptRequest, SubmitBatchReply, SubmitBatchRequest,
        SubmitJobRequest,
    };

    use super::*;

    const ESC: &str = "\u{1b}[31m";

    #[derive(Clone, Default)]
    struct Batches {
        batch: Option<Vec<String>>,
        pins: HashMap<String, GetJobPinsReply>,
        batch_calls: Arc<Mutex<Vec<String>>>,
        pin_calls: Arc<Mutex<Vec<String>>>,
    }

    impl Batches {
        fn new(jobs: &[&str]) -> Self {
            Self {
                batch: Some(jobs.iter().map(|j| (*j).to_owned()).collect()),
                ..Self::default()
            }
        }

        fn pin(mut self, job: &str, name: &str, version: u32, hash: &str) -> Self {
            self.pins.insert(
                job.to_owned(),
                GetJobPinsReply {
                    profile: Some(ProfileRef {
                        name: name.into(),
                        version,
                        hash: hash.into(),
                    }),
                    ..GetJobPinsReply::default()
                },
            );
            self
        }

        fn layers(mut self, job: &str, f: impl FnOnce(&mut GetJobPinsReply)) -> Self {
            f(self.pins.get_mut(job).unwrap());
            self
        }

        fn pin_calls(&self) -> Vec<String> {
            self.pin_calls.lock().unwrap().clone()
        }
    }

    #[tonic::async_trait]
    impl FleetBatches for Batches {
        async fn submit_batch(
            &self,
            _: Request<SubmitBatchRequest>,
        ) -> Result<Response<SubmitBatchReply>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn get_batch(
            &self,
            request: Request<GetBatchRequest>,
        ) -> Result<Response<GetBatchReply>, Status> {
            let id = request.into_inner().batch_id;
            self.batch_calls
                .lock()
                .map_err(|_| Status::internal("poisoned"))?
                .push(id.clone());
            let jobs = self
                .batch
                .clone()
                .ok_or_else(|| Status::not_found("server detail \u{1b}[31m leak"))?;
            Ok(Response::new(GetBatchReply {
                batch_id: id,
                jobs: jobs
                    .into_iter()
                    .map(|job_id| Job {
                        job_id,
                        ..Job::default()
                    })
                    .collect(),
                ..GetBatchReply::default()
            }))
        }
    }

    #[tonic::async_trait]
    impl FleetJobs for Batches {
        async fn submit_job(&self, _: Request<SubmitJobRequest>) -> Result<Response<Job>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn get_job(&self, _: Request<GetJobRequest>) -> Result<Response<Job>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn list_jobs(
            &self,
            _: Request<ListJobsRequest>,
        ) -> Result<Response<ListJobsReply>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn cancel_job(&self, _: Request<CancelJobRequest>) -> Result<Response<Job>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn get_stats(
            &self,
            _: Request<fleet_proto::v1::GetStatsRequest>,
        ) -> Result<Response<fleet_proto::v1::GetStatsReply>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn read_job_events(
            &self,
            _: Request<fleet_proto::v1::ReadJobEventsRequest>,
        ) -> Result<Response<fleet_proto::v1::ReadJobEventsReply>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn read_transcript(
            &self,
            _: Request<ReadTranscriptRequest>,
        ) -> Result<Response<ReadTranscriptReply>, Status> {
            Err(Status::unimplemented("fake"))
        }

        type StreamShellLogStream = tonic::codegen::BoxStream<fleet_proto::v1::StreamShellLogChunk>;

        async fn stream_shell_log(
            &self,
            _: Request<fleet_proto::v1::StreamShellLogRequest>,
        ) -> Result<Response<Self::StreamShellLogStream>, Status> {
            Err(Status::unimplemented("fake"))
        }

        async fn list_jobs_page(
            &self,
            _: Request<fleet_proto::v1::ListJobsPageRequest>,
        ) -> Result<Response<fleet_proto::v1::ListJobsPageReply>, Status> {
            Err(Status::unimplemented("not used"))
        }

        async fn get_job_pins(
            &self,
            request: Request<GetJobPinsRequest>,
        ) -> Result<Response<GetJobPinsReply>, Status> {
            let id = request.into_inner().job_id;
            self.pin_calls
                .lock()
                .map_err(|_| Status::internal("poisoned"))?
                .push(id.clone());
            self.pins
                .get(&id)
                .cloned()
                .map(Response::new)
                .ok_or_else(|| Status::not_found("server detail \u{1b}[31m leak"))
        }

        async fn get_job_timing(
            &self,
            _: Request<fleet_proto::v1::GetJobTimingRequest>,
        ) -> Result<Response<fleet_proto::v1::GetJobTimingReply>, Status> {
            Err(Status::unimplemented("fake"))
        }
    }

    async fn serve_all(fake: Fake, batches: Batches) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FleetProfilesServer::new(fake))
                .add_service(FleetBatchesServer::new(batches.clone()))
                .add_service(FleetJobsServer::new(batches))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        addr
    }

    fn hash_of(json: &str) -> String {
        Profile::from_stored_json(json.as_bytes())
            .unwrap()
            .hash()
            .to_string()
    }

    fn entry(home: &Home, name: &str) -> RefEntry {
        let root = resolve_store_root(
            Some(&home.store_path()),
            None,
            None,
            home.dir.path(),
            home.dir.path(),
        )
        .unwrap();
        let refs = Store::open(&root).unwrap().read_refs().unwrap();
        refs.get(&RefName::new(name).unwrap()).unwrap().clone()
    }

    async fn refused(batches: Batches, get: Get, args: &[&str]) -> (u8, String, Fake) {
        let home = Home::new();
        home.put("other", BETA, "local");
        let before = store_state(&home);
        let fake = Fake::serving(get);
        let addr = serve_all(fake.clone(), batches).await;
        let mut full = vec!["pull"];
        full.extend_from_slice(args);
        let (result, out) = home.cli(addr, &full).await;
        assert_eq!(out, "");
        let (code, message) = refusal(result);
        assert!(!message.contains("leak"), "{message}");
        assert!(!message.contains('\u{1b}'), "{message}");
        assert_eq!(store_state(&home), before, "the store changed on a refusal");
        (code, message, fake)
    }

    #[tokio::test]
    async fn job_pulls_the_pinned_name_and_version_and_records_the_batch() {
        let home = Home::new();
        let hash = hash_of(ALPHA);
        let fake = Fake::serving(Get::Found(Served::of(ALPHA)));
        let batches = Batches::new(&["j1", "j2"]).pin("j1", "alpha", 3, &hash);
        let addr = serve_all(fake.clone(), batches.clone()).await;
        let (result, out) = home
            .cli(addr, &["pull", "--from-batch", "b1", "--job", "j1"])
            .await;
        result.unwrap();
        assert_eq!(batches.batch_calls.lock().unwrap().clone(), ["b1"]);
        assert_eq!(batches.pin_calls(), ["j1"]);
        let gets = fake.gets();
        assert_eq!(gets.len(), 1);
        assert_eq!(gets[0].name, "alpha");
        assert_eq!(gets[0].version, Some(3));
        assert_eq!(
            out,
            format!(
                "job: j1\nplatform: none\nbox layer: none\nbox layer mismatch: no\n\
                 local: alpha\nname: alpha\nversion: 3\nhash: {hash}\nstored: yes\n"
            )
        );
        let stored = entry(&home, "alpha");
        assert_eq!(stored.hash.to_string(), hash);
        assert_eq!(stored.provenance, "batch=b1 job=j1");
        assert!(
            stored.origin.ends_with(" name=alpha version=3"),
            "{}",
            stored.origin
        );
    }

    #[tokio::test]
    async fn job_with_as_names_the_local_ref() {
        let home = Home::new();
        let hash = hash_of(ALPHA);
        let fake = Fake::serving(Get::Found(Served::of(ALPHA)));
        let batches = Batches::new(&["j1"]).pin("j1", "alpha", 3, &hash);
        let addr = serve_all(fake, batches).await;
        let (result, _) = home
            .cli(
                addr,
                &["pull", "--from-batch", "b1", "--job", "j1", "--as", "mine"],
            )
            .await;
        result.unwrap();
        assert_eq!(entry(&home, "mine").provenance, "batch=b1 job=j1");
    }

    #[tokio::test]
    async fn profile_picks_the_job_that_pins_the_name() {
        let home = Home::new();
        let hash = hash_of(ALPHA);
        let fake = Fake::serving(Get::Found(Served::of(ALPHA)));
        let batches = Batches::new(&["j1", "j2", "j3"])
            .pin("j1", "beta", 7, &hash_of(BETA))
            .pin("j2", "alpha", 3, &hash)
            .pin("j3", "alpha", 3, &hash);
        let addr = serve_all(fake.clone(), batches.clone()).await;
        let (result, out) = home
            .cli(addr, &["pull", "--from-batch", "b1", "--profile", "alpha"])
            .await;
        result.unwrap();
        assert_eq!(batches.pin_calls(), ["j1", "j2", "j3"]);
        assert_eq!(fake.gets()[0].version, Some(3));
        assert_eq!(fake.gets()[0].name, "alpha");
        assert!(out.starts_with("job: j2\n"), "{out}");
        assert!(out.contains("\njob: j3\n"), "{out}");
        assert!(!out.contains("j1"), "{out}");
        assert_eq!(entry(&home, "alpha").provenance, "batch=b1 job=j2");
    }

    #[tokio::test]
    async fn a_reply_hash_other_than_the_pin_is_exit_5_and_stores_nothing() {
        let batches = Batches::new(&["j1"]).pin("j1", "alpha", 3, &hash_of(BETA));
        let (code, message, fake) = refused(
            batches,
            Get::Found(Served::of(ALPHA)),
            &["--from-batch", "b1", "--job", "j1"],
        )
        .await;
        assert_eq!((code, message.as_str()), (5, PIN_MISMATCH));
        assert_eq!(fake.gets().len(), 1);
    }

    #[tokio::test]
    async fn a_malformed_pin_hash_is_exit_5_before_get_profile() {
        let batches = Batches::new(&["j1"]).pin("j1", "alpha", 3, "not-a-hash");
        let (code, message, fake) = refused(
            batches,
            Get::Found(Served::of(ALPHA)),
            &["--from-batch", "b1", "--job", "j1"],
        )
        .await;
        assert_eq!((code, message.as_str()), (5, PIN_MISMATCH));
        assert_eq!(fake.gets().len(), 0);
    }

    #[tokio::test]
    async fn an_unknown_or_foreign_batch_is_a_fixed_message() {
        let batches = Batches {
            batch: None,
            ..Batches::default()
        };
        let (code, message, fake) = refused(
            batches,
            Get::Found(Served::of(ALPHA)),
            &["--from-batch", "b1", "--job", "j1"],
        )
        .await;
        assert_eq!((code, message.as_str()), (1, BATCH_NOT_FOUND));
        assert_eq!(fake.total(), 0);
    }

    #[tokio::test]
    async fn a_job_the_server_hides_from_this_owner_is_a_fixed_message() {
        let batches = Batches::new(&["j1"]);
        let (code, message, fake) = refused(
            batches,
            Get::Found(Served::of(ALPHA)),
            &["--from-batch", "b1", "--job", "j1"],
        )
        .await;
        assert_eq!((code, message.as_str()), (1, JOB_NOT_IN_BATCH));
        assert_eq!(fake.total(), 0);
    }

    #[tokio::test]
    async fn a_job_outside_the_batch_reads_no_pins() {
        let batches = Batches::new(&["j1"]).pin("j9", "alpha", 3, &hash_of(ALPHA));
        let probe = batches.clone();
        let (code, message, fake) = refused(
            batches,
            Get::Found(Served::of(ALPHA)),
            &["--from-batch", "b1", "--job", "j9"],
        )
        .await;
        assert_eq!((code, message.as_str()), (1, JOB_NOT_IN_BATCH));
        assert_eq!(probe.pin_calls(), Vec::<String>::new());
        assert_eq!(fake.total(), 0);
    }

    #[tokio::test]
    async fn a_name_no_job_pins_is_a_fixed_message() {
        let batches = Batches::new(&["j1"]).pin("j1", "beta", 3, &hash_of(BETA));
        let (code, message, fake) = refused(
            batches,
            Get::Found(Served::of(ALPHA)),
            &["--from-batch", "b1", "--profile", "alpha"],
        )
        .await;
        assert_eq!((code, message.as_str()), (1, PROFILE_NOT_IN_BATCH));
        assert_eq!(fake.total(), 0);
    }

    #[tokio::test]
    async fn a_job_without_a_profile_pin_is_a_fixed_message() {
        let mut batches = Batches::new(&["j1"]);
        batches.pins.insert("j1".into(), GetJobPinsReply::default());
        let (code, message, _) = refused(
            batches,
            Get::Found(Served::of(ALPHA)),
            &["--from-batch", "b1", "--job", "j1"],
        )
        .await;
        assert_eq!((code, message.as_str()), (1, NO_PROFILE_PIN));
    }

    #[tokio::test]
    async fn jobs_pinning_two_versions_of_the_name_are_exit_2() {
        let batches = Batches::new(&["j1", "j2"])
            .pin("j1", "alpha", 3, &hash_of(ALPHA))
            .pin("j2", "alpha", 4, &hash_of(BETA));
        let (code, message, fake) = refused(
            batches,
            Get::Found(Served::of(ALPHA)),
            &["--from-batch", "b1", "--profile", "alpha"],
        )
        .await;
        assert_eq!((code, message.as_str()), (2, BATCH_AMBIGUOUS));
        assert_eq!(fake.total(), 0);
    }

    #[tokio::test]
    async fn a_batch_over_the_job_cap_reads_no_pins() {
        let ids: Vec<String> = (0..=MAX_BATCH_JOBS).map(|i| format!("j{i}")).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut batches = Batches::new(&refs);
        for id in &ids {
            batches = batches.pin(id, "alpha", 3, &hash_of(ALPHA));
        }
        let probe = batches.clone();
        let (code, message, fake) = refused(
            batches,
            Get::Found(Served::of(ALPHA)),
            &["--from-batch", "b1", "--profile", "alpha"],
        )
        .await;
        assert_eq!((code, message.as_str()), (5, BATCH_TOO_LARGE));
        assert_eq!(probe.pin_calls(), Vec::<String>::new());
        assert_eq!(fake.total(), 0);
    }

    #[tokio::test]
    async fn control_a_batch_at_the_job_cap_is_pulled() {
        let home = Home::new();
        let ids: Vec<String> = (0..MAX_BATCH_JOBS).map(|i| format!("j{i}")).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut batches = Batches::new(&refs);
        for id in &ids {
            batches = batches.pin(id, "alpha", 3, &hash_of(ALPHA));
        }
        let addr = serve_all(Fake::serving(Get::Found(Served::of(ALPHA))), batches).await;
        let (result, _) = home
            .cli(addr, &["pull", "--from-batch", "b1", "--profile", "alpha"])
            .await;
        result.unwrap();
    }

    #[tokio::test]
    async fn provenance_is_shown_by_profile_local() {
        let home = Home::new();
        let hash = hash_of(ALPHA);
        let batches = Batches::new(&["j1"]).pin("j1", "alpha", 3, &hash);
        let fake = Fake::serving(Get::Found(Served::of(ALPHA)));
        let addr = serve_all(fake, batches).await;
        home.cli(addr, &["pull", "--from-batch", "b1", "--job", "j1"])
            .await
            .0
            .unwrap();
        let (result, out) = home.cli(addr, &["local"]).await;
        result.unwrap();
        let line = out.lines().find(|l| l.contains(" alpha ")).unwrap();
        assert!(line.ends_with(" batch=b1 job=j1"), "{line}");
        let (result, out) = home.cli(addr, &["push", "--all", "--dry-run"]).await;
        result.unwrap();
        assert_eq!(out, "skipped alpha: pulled\n");
    }

    #[tokio::test]
    async fn layer_pins_are_printed_and_nothing_is_written_to_the_target() {
        let home = Home::new();
        let target = home.dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("CLAUDE.md"), "mine\n").unwrap();
        let hash = hash_of(ALPHA);
        let platform = "a".repeat(64);
        let boxed = "b".repeat(64);
        let batches = Batches::new(&["j1"])
            .pin("j1", "alpha", 3, &hash)
            .layers("j1", |p| {
                p.platform = Some(LayerPin {
                    version: 2,
                    hash: platform.clone(),
                });
                p.box_layer = Some(LayerPin {
                    version: 5,
                    hash: boxed.clone(),
                });
                p.box_layer_mismatch = true;
            });
        let addr = serve_all(Fake::serving(Get::Found(Served::of(ALPHA))), batches).await;
        let (result, out) = home
            .cli(addr, &["pull", "--from-batch", "b1", "--job", "j1"])
            .await;
        result.unwrap();
        assert!(
            out.starts_with(&format!(
                "job: j1\nplatform: 2 {platform}\nbox layer: 5 {boxed}\nbox layer mismatch: yes\n"
            )),
            "{out}"
        );
        let entries: Vec<_> = std::fs::read_dir(&target).unwrap().collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(std::fs::read(target.join("CLAUDE.md")).unwrap(), b"mine\n");
        assert!(!home.store_path().join("targets").exists());
    }

    #[tokio::test]
    async fn a_platform_layer_turned_off_prints_off() {
        let home = Home::new();
        let batches = Batches::new(&["j1"])
            .pin("j1", "alpha", 3, &hash_of(ALPHA))
            .layers("j1", |p| p.platform_off = true);
        let addr = serve_all(Fake::serving(Get::Found(Served::of(ALPHA))), batches).await;
        let (result, out) = home
            .cli(
                addr,
                &["pull", "--from-batch", "b1", "--job", "j1", "--dry-run"],
            )
            .await;
        result.unwrap();
        assert!(out.starts_with("job: j1\nplatform: off\n"), "{out}");
        assert!(out.contains("would pull alpha@3 as alpha "), "{out}");
        assert_eq!(store_state(&home), Vec::new());
    }

    #[test]
    fn from_batch_needs_exactly_one_of_job_and_profile() {
        let parse = |rest: &[&str]| {
            let mut full = vec!["fleet", "profile", "pull"];
            full.extend_from_slice(rest);
            Cli::try_parse_from(full)
        };
        assert!(parse(&["--from-batch", "b", "--job", "j"]).is_ok());
        assert!(parse(&["--from-batch", "b", "--profile", "p"]).is_ok());
        assert!(parse(&["--from-batch", "b"]).is_err());
        assert!(parse(&["--from-batch", "b", "--job", "j", "--profile", "p"]).is_err());
        assert!(parse(&["--job", "j"]).is_err());
        assert!(parse(&["--profile", "p"]).is_err());
        assert!(parse(&["alpha", "--from-batch", "b", "--job", "j"]).is_err());
        assert!(parse(&["--all", "--from-batch", "b", "--job", "j"]).is_err());
    }

    #[tokio::test]
    async fn hostile_server_strings_are_sanitised() {
        let home = Home::new();
        let hash = hash_of(ALPHA);
        let job = format!("j1{ESC}\r\nplatform: forged");
        let batches = Batches::new(&[job.as_str()])
            .pin(&job, "alpha", 3, &hash)
            .layers(&job, |p| {
                p.platform = Some(LayerPin {
                    version: 2,
                    hash: format!("{ESC}evil\nbox layer: forged"),
                });
            });
        let addr = serve_all(Fake::serving(Get::Found(Served::of(ALPHA))), batches).await;
        let (result, out) = home
            .cli(addr, &["pull", "--from-batch", "b1", "--profile", "alpha"])
            .await;
        result.unwrap();
        assert!(!out.contains('\u{1b}'), "{out}");
        assert!(!out.contains('\r'), "{out}");
        assert_eq!(
            out.lines().filter(|l| l.starts_with("platform:")).count(),
            1
        );
        assert_eq!(
            out.lines().filter(|l| l.starts_with("box layer:")).count(),
            1
        );
        let stored = entry(&home, "alpha");
        assert!(
            !stored.provenance.contains('\u{1b}'),
            "{}",
            stored.provenance
        );
        assert!(!stored.provenance.contains('\n'), "{}", stored.provenance);
        assert!(!stored.origin.contains('\u{1b}'), "{}", stored.origin);
    }

    #[tokio::test]
    async fn a_pinned_name_that_is_no_local_ref_name_is_exit_5() {
        let batches = Batches::new(&["j1"]).pin("j1", "../evil\u{1b}", 3, &hash_of(ALPHA));
        let (code, message, fake) = refused(
            batches,
            Get::Any(ALPHA),
            &["--from-batch", "b1", "--job", "j1"],
        )
        .await;
        assert_eq!((code, message.as_str()), (5, PULL_NAME));
        assert_eq!(fake.total(), 0);
    }
}

#[tokio::test]
async fn pull_all_refuses_a_rollback_from_v2_to_v1_and_keeps_the_ref() {
    let home = Home::new();
    let addr = serve(alpha_at(1, ALPHA)).await;
    let origin = served_origin(addr).await;
    assert!(origin.ends_with(" name=alpha version=1"), "{origin}");
    let kept = home.put_as(
        "alpha",
        BETA,
        &origin.replace(" version=1", " version=2"),
        "pull",
    );
    let (result, out) = home.cli(addr, &["pull", "--all"]).await;
    assert_eq!(refusal(result), (5, PARTIAL.to_owned()));
    assert!(out.contains(&format!("failed alpha: {STALE}\n")), "{out}");
    assert_eq!(ref_hash(&home, "alpha"), Some(kept));
}

#[tokio::test]
async fn pull_all_refuses_a_pulled_ref_from_another_server() {
    let home = Home::new();
    let addr = serve(alpha_at(2, BETA)).await;
    let origin = served_origin(addr).await;
    let moved = origin
        .replace(
            &format!("server=http://{addr} "),
            "server=http://other.invalid ",
        )
        .replace(" version=2", " version=1");
    assert_ne!(moved, origin.replace(" version=2", " version=1"));
    let kept = home.put_as("alpha", ALPHA, &moved, "pull");
    let (result, out) = home.cli(addr, &["pull", "--all"]).await;
    assert_eq!(refusal(result), (4, PARTIAL.to_owned()));
    assert!(
        out.contains(&format!("failed alpha: {NAME_TAKEN}\n")),
        "{out}"
    );
    assert_eq!(ref_hash(&home, "alpha"), Some(kept));
}

#[tokio::test]
async fn pull_all_refuses_a_pulled_ref_from_another_owner() {
    let home = Home::new();
    let addr = serve(alpha_at(2, BETA)).await;
    let origin = served_origin(addr).await;
    let other = format!("server=http://{addr} owner=mallory name=alpha version=1");
    assert!(!origin.contains("owner=mallory "), "{origin}");
    let kept = home.put_as("alpha", ALPHA, &other, "pull");
    let (result, out) = home.cli(addr, &["pull", "--all"]).await;
    assert_eq!(refusal(result), (4, PARTIAL.to_owned()));
    assert!(
        out.contains(&format!("failed alpha: {NAME_TAKEN}\n")),
        "{out}"
    );
    assert_eq!(ref_hash(&home, "alpha"), Some(kept));
}

mod recovery {
    use std::path::{Path, PathBuf};

    use fleet_cli::profile::local::active_path;
    use fleet_cli::profile_apply::{Entry, Fs, RealFs, switch};
    use fleet_cli::profile_store::{RefName, Store, StoreRoot, resolve_store_root};
    use fleet_core::profile::projection::Trust;

    use super::{ALPHA, Fake, Get, Home, Reply, Served, canonical, serve};

    const MAX_CRASH_STEPS: usize = 200;

    struct CrashFs {
        real: RealFs,
        calls: std::cell::Cell<usize>,
        crash_at: usize,
    }

    impl CrashFs {
        fn step(&self) -> std::io::Result<()> {
            let n = self.calls.get();
            self.calls.set(n + 1);
            if n >= self.crash_at {
                return Err(std::io::Error::other("injected crash"));
            }
            Ok(())
        }
    }

    impl Fs for CrashFs {
        fn entry(&self, path: &Path) -> std::io::Result<Entry> {
            self.real.entry(path)
        }
        fn list(&self, path: &Path, cap: usize) -> std::io::Result<Vec<String>> {
            self.real.list(path, cap)
        }
        fn read(&self, path: &Path, cap: usize) -> std::io::Result<Vec<u8>> {
            self.real.read(path, cap)
        }
        fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
            self.real.canonicalize(path)
        }
        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            self.step()?;
            self.real.create_dir_all(path)
        }
        fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
            self.step()?;
            self.real.write(path, bytes)
        }
        fn copy_mode(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.step()?;
            self.real.copy_mode(from, to)
        }
        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.step()?;
            self.real.rename(from, to)
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            self.step()?;
            self.real.remove_file(path)
        }
        fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
            self.step()?;
            self.real.remove_dir_all(path)
        }
        fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
            self.step()?;
            self.real.sync_dir(path)
        }
    }

    fn root(home: &Home) -> StoreRoot {
        resolve_store_root(
            Some(&home.store_path()),
            None,
            None,
            home.dir.path(),
            home.dir.path(),
        )
        .unwrap()
    }

    fn opened(home: &Home) -> Store {
        Store::open(&root(home)).unwrap()
    }

    fn journal_of(home: &Home, dir: &Path) -> PathBuf {
        let target = std::fs::canonicalize(dir).unwrap();
        active_path(root(home).path(), &target).with_file_name("journal.json")
    }

    fn claude_md(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("CLAUDE.md")).unwrap()
    }

    async fn local(home: &Home, args: &[&str]) {
        let addr = serve(Fake::new(Reply::Created(true))).await;
        let (result, _) = home.cli(addr, args).await;
        result.unwrap();
    }

    async fn source(home: &Home, name: &str, text: &str) {
        let dir = home.dir.path().join(format!("src-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("CLAUDE.md"), text).unwrap();
        local(home, &["capture", name, "--target", dir.to_str().unwrap()]).await;
    }

    async fn applied_one(home: &Home) -> PathBuf {
        source(home, "one", "one\n").await;
        source(home, "two", "two\n").await;
        let dir = home.dir.path().join("live");
        std::fs::create_dir_all(&dir).unwrap();
        local(home, &["use", "one", "--target", dir.to_str().unwrap()]).await;
        dir
    }

    async fn half_switched() -> Option<(Home, PathBuf)> {
        for crash_at in 0..MAX_CRASH_STEPS {
            let home = Home::new();
            let dir = applied_one(&home).await;
            let target = std::fs::canonicalize(&dir).unwrap();
            let store = opened(&home);
            let lock = store.lock().unwrap();
            let fs = CrashFs {
                real: RealFs,
                calls: std::cell::Cell::new(0),
                crash_at,
            };
            let two = RefName::new("two").unwrap();
            let result = switch(&fs, &store, &lock, &target, &two, Trust::Untrusted);
            let staged = std::fs::read_to_string(journal_of(&home, &dir))
                .is_ok_and(|text| text.contains("staged"));
            let moved = std::fs::read_to_string(dir.join("CLAUDE.md")).ok() != Some("one\n".into());
            if result.is_err() && staged && moved {
                drop(lock);
                return Some((home, dir));
            }
        }
        None
    }

    #[tokio::test]
    async fn pull_recovers_a_half_switched_target_first() {
        let (home, dir) = half_switched().await.unwrap();
        let fake = Fake::serving(Get::Found(Served::of(ALPHA)));
        let addr = serve(fake.clone()).await;
        let (result, out) = home.cli(addr, &["pull", "alpha"]).await;
        result.unwrap();
        assert!(!journal_of(&home, &dir).exists());
        assert_eq!(claude_md(&dir), "one\n");
        assert!(out.ends_with("stored: yes\n"));
        assert_eq!(fake.gets().len(), 1);
        assert!(
            opened(&home)
                .read_refs()
                .unwrap()
                .get(&RefName::new("alpha").unwrap())
                .is_some()
        );
    }

    #[tokio::test]
    async fn push_recovers_a_half_switched_target_first() {
        let (home, dir) = half_switched().await.unwrap();
        home.put("alpha", ALPHA, "local");
        let fake = Fake::new(Reply::Created(true));
        let addr = serve(fake.clone()).await;
        let (result, out) = home.cli(addr, &["push", "alpha"]).await;
        result.unwrap();
        assert!(!journal_of(&home, &dir).exists());
        assert_eq!(claude_md(&dir), "one\n");
        assert!(out.ends_with("created: yes\n"));
        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].content_json, canonical(ALPHA));
    }
}
