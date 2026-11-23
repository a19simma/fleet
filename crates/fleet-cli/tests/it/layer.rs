//! `fleet layer show` and `fleet layer pull` against a fake `FleetLayers` server: one test per
//! reply state, a hash mismatch, an oversized reply, hostile text, `--version`, Box versus
//! Platform, an invalid name, a tampered layer object, a malformed or duplicate-key
//! `layer-refs.json`, and layers kept out of the Profile refs, `local`, `gc` and `push --all`.
//! The tests live in their own binary because each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use fleet_cli::layer::{
    BAD_VERSION, FAILED, HASH_MISMATCH, INVALID_BOX, MALFORMED, NAME_TAKEN, NEEDS_BOX_NAME,
    NOT_FOUND, PERMISSION_DENIED, PLATFORM_HAS_NO_NAME, REJECTED, REPLY_OVERSIZED, UNAVAILABLE,
    WRONG_LAYER,
};
use fleet_cli::profile::local::TAMPERED;
use fleet_cli::profile_store::{
    LayerDigest, LayerKind, RefEntry, RefName, Store, StoreError, resolve_store_root,
};
use fleet_cli::profile_sync::UNAUTHENTICATED;
use fleet_cli::{Cli, CliError, run};
use fleet_core::{BoxLayerMode, MAX_LAYER_TEXT_BYTES, PlatformLayerText, Profile};
use fleet_proto::v1::fleet_layers_server::{FleetLayers, FleetLayersServer};
use fleet_proto::v1::{
    BoxLayer as WireBoxLayer, BoxLayerMode as WireMode, GetBoxLayerRequest,
    GetPlatformLayerRequest, ListPlatformLayerVersionsReply, ListPlatformLayerVersionsRequest,
    PlatformLayer as WirePlatformLayer, SetBoxLayerReply, SetBoxLayerRequest,
    SetPlatformLayerReply, SetPlatformLayerRequest,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Code, Request, Response, Status};

const TOKEN: &str = "client-token-0123456789abcdef";
const WAIT: Duration = Duration::from_secs(60);
const PLATFORM_TEXT: &str = "Platform guidance.\n";
const BOX_TEXT: &str = "Box guidance.\n";
const BOX: &str = concat!("box-", "7");

#[derive(Clone, Copy)]
enum Reply {
    Ok,
    Status(Code),
    WrongHash,
    Oversized,
    WrongVersion,
    NoMode,
    Text(&'static str),
}

type Calls = Vec<(String, Option<i32>)>;

#[derive(Clone)]
struct Fake {
    reply: Reply,
    calls: Arc<Mutex<Calls>>,
}

impl Fake {
    fn new(reply: Reply) -> Self {
        Self {
            reply,
            calls: Arc::default(),
        }
    }

    fn calls(&self) -> Calls {
        self.calls.lock().unwrap().clone()
    }

    fn body(&self, base: &str, version: Option<i32>) -> Result<(i32, String, String), Status> {
        let text = match self.reply {
            Reply::Status(code) => return Err(Status::new(code, "server detail")),
            Reply::Oversized => "x".repeat(MAX_LAYER_TEXT_BYTES + 1),
            Reply::Text(text) => text.to_owned(),
            _ => base.to_owned(),
        };
        let hash = if matches!(self.reply, Reply::WrongHash) {
            hash_of("other")
        } else {
            hash_of(&text)
        };
        let served = version.unwrap_or(4);
        let served = if matches!(self.reply, Reply::WrongVersion) {
            served + 1
        } else {
            served
        };
        Ok((served, text, hash))
    }
}

#[tonic::async_trait]
impl FleetLayers for Fake {
    async fn get_platform_layer(
        &self,
        request: Request<GetPlatformLayerRequest>,
    ) -> Result<Response<WirePlatformLayer>, Status> {
        let version = request.into_inner().version;
        self.calls
            .lock()
            .unwrap()
            .push(("platform".into(), version));
        let (version, text, hash) = self.body(PLATFORM_TEXT, version)?;
        Ok(Response::new(WirePlatformLayer {
            version,
            text,
            hash,
        }))
    }

    async fn list_platform_layer_versions(
        &self,
        _request: Request<ListPlatformLayerVersionsRequest>,
    ) -> Result<Response<ListPlatformLayerVersionsReply>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn set_platform_layer(
        &self,
        _request: Request<SetPlatformLayerRequest>,
    ) -> Result<Response<SetPlatformLayerReply>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn get_box_layer(
        &self,
        request: Request<GetBoxLayerRequest>,
    ) -> Result<Response<WireBoxLayer>, Status> {
        let request = request.into_inner();
        self.calls
            .lock()
            .unwrap()
            .push((request.r#box.clone(), request.version));
        let (version, text, hash) = self.body(BOX_TEXT, request.version)?;
        let mode = if matches!(self.reply, Reply::NoMode) {
            WireMode::Unspecified
        } else {
            WireMode::Replace
        };
        Ok(Response::new(WireBoxLayer {
            version,
            mode: mode as i32,
            text,
            hash,
        }))
    }

    async fn set_box_layer(
        &self,
        _request: Request<SetBoxLayerRequest>,
    ) -> Result<Response<SetBoxLayerReply>, Status> {
        Err(Status::unimplemented("fake"))
    }
}

fn hash_of(text: &str) -> String {
    PlatformLayerText::new(text.to_owned())
        .map_or_else(|_| "0".repeat(64), |t| t.hash().to_string())
}

async fn serve(fake: Fake) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(FleetLayersServer::new(fake))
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

    fn store_path(&self) -> PathBuf {
        self.dir.path().join("store")
    }

    fn store(&self) -> Store {
        let root = resolve_store_root(
            Some(&self.store_path()),
            None,
            None,
            self.dir.path(),
            self.dir.path(),
        )
        .unwrap();
        Store::open(&root).unwrap()
    }

    fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                if path.is_dir() {
                    out.insert(rel, Vec::new());
                    walk(&path, base, out);
                } else {
                    out.insert(rel, std::fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.store_path(), &self.store_path(), &mut out);
        out
    }

    async fn cli(&self, addr: SocketAddr, args: &[&str]) -> (Result<(), CliError>, String) {
        let url = format!("http://{addr}");
        let mut full = vec!["fleet", "--server", url.as_str()];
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

fn refusal(result: Result<(), CliError>) -> (u8, String) {
    let error = result.unwrap_err();
    (error.exit_code(), error.to_string())
}

async fn show_refused(reply: Reply, expected: &str, code: u8) {
    let home = Home::new();
    let addr = serve(Fake::new(reply)).await;
    let (result, out) = home.cli(addr, &["layer", "show", "platform"]).await;
    assert_eq!(refusal(result), (code, expected.to_owned()));
    assert_eq!(out, "");
}

async fn pull_refused(reply: Reply, expected: &str, code: u8) {
    let home = Home::new();
    let seed = serve(Fake::new(Reply::Ok)).await;
    home.cli(seed, &["layer", "pull", "platform"])
        .await
        .0
        .unwrap();
    let before = home.snapshot();
    assert!(before.contains_key(Path::new("layer-refs.json")));
    let addr = serve(Fake::new(reply)).await;
    let (result, out) = home.cli(addr, &["layer", "pull", "box", BOX]).await;
    assert_eq!(refusal(result), (code, expected.to_owned()));
    assert_eq!(out, "");
    assert_eq!(home.snapshot(), before);
}

#[tokio::test]
async fn show_platform_prints_version_hash_and_text() {
    let home = Home::new();
    let fake = Fake::new(Reply::Ok);
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["layer", "show", "platform"]).await;
    result.unwrap();
    assert_eq!(fake.calls(), vec![("platform".to_owned(), None)]);
    assert_eq!(
        out,
        format!(
            "kind: platform\nversion: 4\nhash: {}\n\n{PLATFORM_TEXT}",
            hash_of(PLATFORM_TEXT)
        )
    );
}

#[tokio::test]
async fn show_box_sends_the_box_name_and_prints_the_mode() {
    let home = Home::new();
    let fake = Fake::new(Reply::Ok);
    let addr = serve(fake.clone()).await;
    let (result, out) = home.cli(addr, &["layer", "show", "box", BOX]).await;
    result.unwrap();
    assert_eq!(fake.calls(), vec![(BOX.to_owned(), None)]);
    assert_eq!(
        out,
        format!(
            "kind: box\nversion: 4\nmode: replace\nhash: {}\n\n{BOX_TEXT}",
            hash_of(BOX_TEXT)
        )
    );
}

#[tokio::test]
async fn show_with_version_requests_that_version() {
    let home = Home::new();
    let fake = Fake::new(Reply::Ok);
    let addr = serve(fake.clone()).await;
    let (result, out) = home
        .cli(addr, &["layer", "show", "platform", "--version", "2"])
        .await;
    result.unwrap();
    assert_eq!(fake.calls(), vec![("platform".to_owned(), Some(2))]);
    assert!(out.starts_with("kind: platform\nversion: 2\n"));
}

#[tokio::test]
async fn show_of_a_reply_for_another_version_is_refused() {
    let home = Home::new();
    let addr = serve(Fake::new(Reply::WrongVersion)).await;
    let (result, out) = home
        .cli(addr, &["layer", "show", "platform", "--version", "2"])
        .await;
    assert_eq!(refusal(result), (5, WRONG_LAYER.to_owned()));
    assert_eq!(out, "");
}

#[tokio::test]
async fn show_of_version_zero_is_a_usage_error_and_sends_nothing() {
    let home = Home::new();
    let fake = Fake::new(Reply::Ok);
    let addr = serve(fake.clone()).await;
    let (result, _) = home
        .cli(addr, &["layer", "show", "platform", "--version", "0"])
        .await;
    assert_eq!(refusal(result), (2, BAD_VERSION.to_owned()));
    assert_eq!(fake.calls(), Calls::new());
}

#[tokio::test]
async fn show_not_found_maps_to_a_fixed_message() {
    show_refused(Reply::Status(Code::NotFound), NOT_FOUND, 1).await;
}

#[tokio::test]
async fn show_permission_denied_maps_to_a_fixed_message() {
    show_refused(Reply::Status(Code::PermissionDenied), PERMISSION_DENIED, 1).await;
}

#[tokio::test]
async fn show_unavailable_maps_to_a_fixed_message() {
    show_refused(Reply::Status(Code::Unavailable), UNAVAILABLE, 1).await;
}

#[tokio::test]
async fn show_unauthenticated_maps_to_a_fixed_message() {
    show_refused(Reply::Status(Code::Unauthenticated), UNAUTHENTICATED, 1).await;
}

#[tokio::test]
async fn show_invalid_argument_and_other_codes_map_to_fixed_messages() {
    show_refused(Reply::Status(Code::InvalidArgument), REJECTED, 1).await;
    show_refused(Reply::Status(Code::Internal), FAILED, 1).await;
}

#[tokio::test]
async fn show_of_a_hash_mismatch_is_refused() {
    show_refused(Reply::WrongHash, HASH_MISMATCH, 5).await;
}

#[tokio::test]
async fn show_of_an_oversized_reply_is_refused() {
    show_refused(Reply::Oversized, REPLY_OVERSIZED, 5).await;
}

#[tokio::test]
async fn show_of_a_box_layer_without_a_mode_is_refused() {
    let home = Home::new();
    let addr = serve(Fake::new(Reply::NoMode)).await;
    let (result, _) = home.cli(addr, &["layer", "show", "box", BOX]).await;
    assert_eq!(refusal(result), (5, MALFORMED.to_owned()));
}

#[tokio::test]
async fn show_strips_hostile_characters_and_the_token_from_the_text() {
    const HOSTILE: &str = "a\u{1b}[31mred\u{202e}rev\r\nclient-token-0123456789abcdef\u{2028}\n";
    let home = Home::new();
    let addr = serve(Fake::new(Reply::Text(HOSTILE))).await;
    let (result, out) = home.cli(addr, &["layer", "show", "platform"]).await;
    result.unwrap();
    assert!(out.contains(&format!("hash: {}\n", hash_of(HOSTILE))));
    for bad in ['\u{1b}', '\u{202e}', '\r', '\u{2028}'] {
        assert!(!out.contains(bad), "{bad:?} reached the output");
    }
    assert!(!out.contains(TOKEN));
    assert!(out.contains("a[31mredrev\n"));
}

#[tokio::test]
async fn an_invalid_box_name_is_a_usage_error_and_sends_nothing() {
    let home = Home::new();
    let fake = Fake::new(Reply::Ok);
    let addr = serve(fake.clone()).await;
    for args in [
        ["layer", "show", "box", "Laptop"],
        ["layer", "pull", "box", concat!("box-", "1\n")],
    ] {
        let (result, out) = home.cli(addr, &args).await;
        let (code, message) = refusal(result);
        assert_eq!((code, message.as_str()), (2, INVALID_BOX));
        assert!(!message.contains("Laptop"));
        assert_eq!(out, "");
    }
    assert_eq!(fake.calls(), Calls::new());
}

#[tokio::test]
async fn box_needs_a_name_and_platform_takes_none() {
    let home = Home::new();
    let fake = Fake::new(Reply::Ok);
    let addr = serve(fake.clone()).await;
    let (result, _) = home.cli(addr, &["layer", "show", "box"]).await;
    assert_eq!(refusal(result), (2, NEEDS_BOX_NAME.to_owned()));
    let (result, _) = home.cli(addr, &["layer", "show", "platform", BOX]).await;
    assert_eq!(refusal(result), (2, PLATFORM_HAS_NO_NAME.to_owned()));
    assert_eq!(fake.calls(), Calls::new());
}

#[tokio::test]
async fn pull_box_stores_the_object_and_a_layer_ref_keyed_by_hash() {
    let home = Home::new();
    let addr = serve(Fake::new(Reply::Ok)).await;
    let (result, out) = home
        .cli(addr, &["layer", "pull", "box", BOX, "--version", "3"])
        .await;
    result.unwrap();
    let hash = hash_of(BOX_TEXT);
    assert_eq!(
        out,
        format!("local: {BOX}\nkind: box\nversion: 3\nmode: replace\nhash: {hash}\nstored: yes\n")
    );
    let object = home.store_path().join(format!("layers/box/{hash}.md"));
    assert_eq!(std::fs::read_to_string(&object).unwrap(), BOX_TEXT);
    assert!(std::fs::metadata(&object).unwrap().permissions().readonly());
    let store = home.store();
    let refs = store.read_layer_refs().unwrap();
    let entry = refs.get(&RefName::new(BOX).unwrap()).unwrap();
    assert_eq!(entry.kind, LayerKind::Box);
    assert_eq!(entry.version, 3);
    assert_eq!(entry.mode, Some(BoxLayerMode::Replace));
    assert_eq!(entry.hash.as_str(), hash);
    assert!(entry.provenance.contains(&format!("box={BOX} version=3")));
    assert_eq!(
        store.get_layer(LayerKind::Box, &entry.hash).unwrap(),
        BOX_TEXT
    );
}

#[tokio::test]
async fn pull_platform_under_another_name_and_again_stores_nothing_new() {
    let home = Home::new();
    let addr = serve(Fake::new(Reply::Ok)).await;
    let args = ["layer", "pull", "platform", "--as", "base"];
    let (result, out) = home.cli(addr, &args).await;
    result.unwrap();
    assert!(out.ends_with("stored: yes\n"));
    let hash = hash_of(PLATFORM_TEXT);
    assert!(
        home.store_path()
            .join(format!("layers/platform/{hash}.md"))
            .is_file()
    );
    let entry = home.store().read_layer_refs().unwrap();
    let entry = entry.get(&RefName::new("base").unwrap()).unwrap();
    assert_eq!(entry.kind, LayerKind::Platform);
    assert_eq!(entry.mode, None);
    let before = home.snapshot();
    let (result, out) = home.cli(addr, &args).await;
    result.unwrap();
    assert!(out.ends_with("stored: no\n"));
    assert_eq!(home.snapshot(), before);
}

#[tokio::test]
async fn pull_dry_run_verifies_and_reports_but_leaves_the_store_unchanged() {
    let home = Home::new();
    let addr = serve(Fake::new(Reply::Ok)).await;
    home.store();
    let before = home.snapshot();
    let (result, out) = home
        .cli(
            addr,
            &["layer", "pull", "box", BOX, "--version", "3", "--dry-run"],
        )
        .await;
    result.unwrap();
    let hash = hash_of(BOX_TEXT);
    assert_eq!(
        out,
        format!(
            "local: {BOX}\nkind: box\nversion: 3\nmode: replace\nhash: {hash}\nwould store: yes\n"
        )
    );
    assert_eq!(home.snapshot(), before);
    home.cli(addr, &["layer", "pull", "box", BOX, "--version", "3"])
        .await
        .0
        .unwrap();
    let stored = home.snapshot();
    let (result, out) = home
        .cli(
            addr,
            &["layer", "pull", "box", BOX, "--version", "3", "--dry-run"],
        )
        .await;
    result.unwrap();
    assert!(out.ends_with("would store: no\n"), "{out}");
    assert_eq!(home.snapshot(), stored);
}

#[tokio::test]
async fn pull_dry_run_onto_a_taken_name_is_a_conflict_and_writes_nothing() {
    let home = Home::new();
    let addr = serve(Fake::new(Reply::Ok)).await;
    home.cli(addr, &["layer", "pull", "platform", "--as", "x"])
        .await
        .0
        .unwrap();
    let before = home.snapshot();
    let (result, out) = home
        .cli(
            addr,
            &["layer", "pull", "box", BOX, "--as", "x", "--dry-run"],
        )
        .await;
    assert_eq!(refusal(result), (4, NAME_TAKEN.to_owned()));
    assert_eq!(out, "");
    assert_eq!(home.snapshot(), before);
}

#[tokio::test]
async fn pull_onto_a_name_holding_another_layer_is_a_conflict() {
    let home = Home::new();
    let addr = serve(Fake::new(Reply::Ok)).await;
    home.cli(addr, &["layer", "pull", "platform", "--as", "x"])
        .await
        .0
        .unwrap();
    let before = home.snapshot();
    let (result, _) = home
        .cli(addr, &["layer", "pull", "box", BOX, "--as", "x"])
        .await;
    assert_eq!(refusal(result), (4, NAME_TAKEN.to_owned()));
    assert_eq!(home.snapshot(), before);
}

#[tokio::test]
async fn pull_of_a_hash_mismatch_exits_5_and_leaves_the_store_byte_identical() {
    pull_refused(Reply::WrongHash, HASH_MISMATCH, 5).await;
}

#[tokio::test]
async fn pull_of_an_oversized_reply_is_refused_and_stores_nothing() {
    pull_refused(Reply::Oversized, REPLY_OVERSIZED, 5).await;
}

#[tokio::test]
async fn pull_not_found_maps_to_a_fixed_message_and_stores_nothing() {
    pull_refused(Reply::Status(Code::NotFound), NOT_FOUND, 1).await;
}

#[tokio::test]
async fn pull_permission_denied_maps_to_a_fixed_message_and_stores_nothing() {
    pull_refused(Reply::Status(Code::PermissionDenied), PERMISSION_DENIED, 1).await;
}

#[tokio::test]
async fn pull_unavailable_and_unauthenticated_store_nothing() {
    pull_refused(Reply::Status(Code::Unavailable), UNAVAILABLE, 1).await;
    pull_refused(Reply::Status(Code::Unauthenticated), UNAUTHENTICATED, 1).await;
}

#[tokio::test]
async fn a_tampered_layer_object_is_refused_on_read_and_on_pull() {
    let home = Home::new();
    let addr = serve(Fake::new(Reply::Ok)).await;
    home.cli(addr, &["layer", "pull", "platform"])
        .await
        .0
        .unwrap();
    let hash = hash_of(PLATFORM_TEXT);
    let object = home.store_path().join(format!("layers/platform/{hash}.md"));
    let mut perms = std::fs::metadata(&object).unwrap().permissions();
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "the test tampers with a read-only store file"
    )]
    perms.set_readonly(false);
    std::fs::set_permissions(&object, perms).unwrap();
    std::fs::write(&object, "Tampered.\n").unwrap();
    let digest = LayerDigest::new(&hash).unwrap();
    assert_eq!(
        home.store().get_layer(LayerKind::Platform, &digest),
        Err(StoreError::Tampered)
    );
    assert_eq!(
        home.store().get_layer(LayerKind::Box, &digest),
        Err(StoreError::MissingObject)
    );
    let (result, _) = home.cli(addr, &["layer", "pull", "platform"]).await;
    assert_eq!(refusal(result), (5, TAMPERED.to_owned()));
}

#[tokio::test]
async fn a_malformed_or_duplicate_key_layer_refs_file_fails_closed() {
    let hash = hash_of(PLATFORM_TEXT);
    let entry = |kind: &str| {
        format!(r#"{{"kind":"{kind}","version":1,"mode":null,"hash":"{hash}","provenance":"p"}}"#)
    };
    let cases = [
        "not json".to_owned(),
        format!(r#"{{"a":{},"a":{}}}"#, entry("platform"), entry("platform")),
        format!(r#"{{"a":{}}}"#, entry("other")),
        format!(r#"{{"a":{}}}"#, entry("box")),
        format!(r#"{{"a":{}}}"#, entry("platform").replace(&hash, "ABC")),
        format!(r#"{{".a":{}}}"#, entry("platform")),
        format!(
            r#"{{"a":{}}}"#,
            entry("platform").replace('}', r#","x":1}"#)
        ),
    ];
    for case in cases {
        let home = Home::new();
        let addr = serve(Fake::new(Reply::Ok)).await;
        home.cli(addr, &["layer", "pull", "platform", "--as", "a"])
            .await
            .0
            .unwrap();
        std::fs::write(home.store_path().join("layer-refs.json"), &case).unwrap();
        assert_eq!(
            home.store().read_layer_refs(),
            Err(StoreError::InvalidRefs),
            "{case}"
        );
        let before = home.snapshot();
        let (result, _) = home.cli(addr, &["layer", "pull", "box", BOX]).await;
        assert_eq!(refusal(result), (5, TAMPERED.to_owned()), "{case}");
        assert_eq!(home.snapshot(), before, "{case}");
    }
}

#[tokio::test]
async fn a_valid_layer_refs_file_with_one_entry_reads_back() {
    let home = Home::new();
    let addr = serve(Fake::new(Reply::Ok)).await;
    home.cli(addr, &["layer", "pull", "platform", "--as", "a"])
        .await
        .0
        .unwrap();
    let refs = home.store().read_layer_refs().unwrap();
    assert_eq!(refs.iter().count(), 1);
}

#[tokio::test]
async fn layers_are_invisible_to_profile_refs_local_gc_and_push_all() {
    let home = Home::new();
    let addr = serve(Fake::new(Reply::Ok)).await;
    home.cli(addr, &["layer", "pull", "platform"])
        .await
        .0
        .unwrap();
    home.cli(addr, &["layer", "pull", "box", BOX])
        .await
        .0
        .unwrap();
    let store = home.store();
    {
        let lock = store.lock().unwrap();
        let profile = Profile::from_stored_json(br#"{"claude_md":"alpha"}"#).unwrap();
        let hash = store.put(&lock, &profile).unwrap();
        let mut refs = store.read_refs().unwrap();
        refs.insert(
            RefName::new("alpha").unwrap(),
            RefEntry {
                hash,
                origin: "local".into(),
                provenance: "capture".into(),
            },
        );
        store.write_refs(&lock, &refs).unwrap();
    }
    let refs = store.read_refs().unwrap();
    let names: Vec<&str> = refs.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["alpha"]);
    let layer_hashes = [hash_of(PLATFORM_TEXT), hash_of(BOX_TEXT)];
    let (result, out) = home.cli(addr, &["profile", "local"]).await;
    result.unwrap();
    assert!(out.contains("alpha"));
    for hash in &layer_hashes {
        assert!(!out.contains(&hash[..12]), "local listed a layer");
    }
    assert!(!out.contains("platform") && !out.contains(BOX));
    let (result, out) = home
        .cli(addr, &["profile", "push", "--all", "--dry-run"])
        .await;
    result.unwrap();
    assert!(out.contains("would push alpha"));
    assert!(!out.contains("platform") && !out.contains(BOX));
    let before = home.snapshot();
    let (result, _) = home.cli(addr, &["profile", "gc"]).await;
    result.unwrap();
    assert_eq!(home.snapshot(), before);
    assert_eq!(store.read_layer_refs().unwrap().iter().count(), 2);
}

mod with_layer {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use clap::Parser;
    use fleet_cli::layer::{INVALID_BOX, LAYER_NOT_PULLED};
    use fleet_cli::profile::local::TAMPERED;
    use fleet_cli::profile_store::{
        LayerKind, LayerRefEntry, RefEntry, RefName, Store, resolve_store_root,
    };
    use fleet_cli::{Cli, CliError, run};
    use fleet_core::{BoxLayerMode, ContextFile, PlatformLayer, Profile};

    const PLATFORM: &str = "platform rules\n";
    const PROFILE: &str = "profile text\n";
    const BOX_TEXT: &str = "box rules\n";
    const BEGIN: &str = "<!-- fleet-profile:begin -->\n";
    const END: &str = "<!-- fleet-profile:end -->\n";

    fn box_name() -> &'static str {
        concat!("box-", "1")
    }

    async fn fleet(home: &Path, args: &[&str]) -> (Result<(), CliError>, String) {
        let mut full = vec!["fleet"];
        full.extend_from_slice(args);
        let parsed = Cli::try_parse_from(full).unwrap();
        let home = home.to_str().unwrap().to_owned();
        let mut out = Vec::new();
        let result = run(
            parsed,
            move |name| (name == "HOME").then(|| home.clone()),
            &mut &b""[..],
            &mut out,
        )
        .await;
        (result, String::from_utf8_lossy(&out).into_owned())
    }

    fn store(home: &Path) -> Store {
        Store::open(&resolve_store_root(None, None, None, home, home).unwrap()).unwrap()
    }

    fn seed_profile(home: &Path, profile: &Profile) {
        let store = store(home);
        let lock = store.lock().unwrap();
        let hash = store.put(&lock, profile).unwrap();
        let mut refs = store.read_refs().unwrap();
        refs.insert(
            RefName::new("p").unwrap(),
            RefEntry {
                hash,
                origin: "local".to_owned(),
                provenance: "capture".to_owned(),
            },
        );
        store.write_refs(&lock, &refs).unwrap();
    }

    fn profile() -> Profile {
        Profile {
            claude_md: Some(PROFILE.to_owned()),
            ..Profile::default()
        }
    }

    fn seed_layer(
        home: &Path,
        name: &str,
        kind: LayerKind,
        mode: Option<BoxLayerMode>,
        text: &str,
    ) {
        let store = store(home);
        let lock = store.lock().unwrap();
        let hash = store.put_layer(&lock, kind, text).unwrap();
        let mut refs = store.read_layer_refs().unwrap();
        refs.insert(
            RefName::new(name).unwrap(),
            LayerRefEntry {
                kind,
                version: 1,
                mode,
                hash,
                provenance: "server=x version=1".to_owned(),
            },
        );
        store.write_layer_refs(&lock, &refs).unwrap();
    }

    fn seed_all(home: &Path, profile: &Profile, mode: BoxLayerMode) {
        seed_profile(home, profile);
        seed_layer(home, "platform", LayerKind::Platform, None, PLATFORM);
        seed_layer(home, box_name(), LayerKind::Box, Some(mode), BOX_TEXT);
    }

    fn live(home: &Path) -> PathBuf {
        let dir = home.join("live");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn arg(path: &Path) -> &str {
        path.to_str().unwrap()
    }

    fn claude_md(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("CLAUDE.md")).unwrap()
    }

    fn block(body: &str) -> String {
        format!("{BEGIN}{body}{END}")
    }

    fn snap(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path.clone());
                    out.insert(path, Vec::new());
                } else {
                    out.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        out
    }

    async fn use_p(home: &Path, dir: &Path, extra: &[&str]) -> (Result<(), CliError>, String) {
        let mut args = vec!["profile", "use", "p", "--target", arg(dir)];
        args.extend_from_slice(extra);
        fleet(home, &args).await
    }

    fn assert_refused(result: Result<(), CliError>, code: u8, message: &str) {
        let err = result.unwrap_err();
        assert_eq!(
            (err.exit_code(), err.to_string()),
            (code, message.to_owned())
        );
    }

    fn ctx_profile() -> Profile {
        Profile {
            context_files: vec![ContextFile {
                path: "notes.md".to_owned(),
                text: "notes\n".to_owned(),
            }],
            ..Profile::default()
        }
    }

    const ABOVE: &str = "above text\n";
    const BELOW: &str = "below text\n";

    async fn block_owned_target(home: &Path) -> PathBuf {
        seed_all(home, &ctx_profile(), BoxLayerMode::Append);
        let dir = live(home);
        std::fs::write(
            dir.join("CLAUDE.md"),
            format!("{ABOVE}\n{}{BELOW}", block("old\n")),
        )
        .unwrap();
        use_p(home, &dir, &[]).await.0.unwrap();
        assert_eq!(
            claude_md(&dir),
            format!("{ABOVE}\n{}{BELOW}", block("@fleet-ctx/notes.md\n"))
        );
        dir
    }

    #[tokio::test]
    async fn with_layer_on_a_block_owned_target_keeps_user_text_around_the_block() {
        let home = tempfile::tempdir().unwrap();
        let dir = block_owned_target(home.path()).await;
        use_p(home.path(), &dir, &["--with-layer", box_name()])
            .await
            .0
            .unwrap();
        assert_eq!(
            claude_md(&dir),
            format!(
                "{ABOVE}\n{}{BELOW}",
                block(&format!("{PLATFORM}{BOX_TEXT}@fleet-ctx/notes.md\n"))
            )
        );
    }

    #[tokio::test]
    async fn plain_use_after_with_layer_drops_layers_and_keeps_user_text() {
        let home = tempfile::tempdir().unwrap();
        let dir = block_owned_target(home.path()).await;
        use_p(home.path(), &dir, &["--with-layer", box_name()])
            .await
            .0
            .unwrap();
        use_p(home.path(), &dir, &[]).await.0.unwrap();
        assert_eq!(
            claude_md(&dir),
            format!("{ABOVE}\n{}{BELOW}", block("@fleet-ctx/notes.md\n"))
        );
    }

    #[tokio::test]
    async fn default_use_writes_profile_text_only() {
        let home = tempfile::tempdir().unwrap();
        seed_all(home.path(), &profile(), BoxLayerMode::Append);
        let dir = live(home.path());
        use_p(home.path(), &dir, &[]).await.0.unwrap();
        assert_eq!(claude_md(&dir), PROFILE);
    }

    #[tokio::test]
    async fn with_layer_alone_composes_platform_then_profile() {
        let home = tempfile::tempdir().unwrap();
        seed_all(home.path(), &profile(), BoxLayerMode::Append);
        let dir = live(home.path());
        use_p(home.path(), &dir, &["--with-layer"]).await.0.unwrap();
        assert_eq!(claude_md(&dir), block(&format!("{PLATFORM}{PROFILE}")));
    }

    #[tokio::test]
    async fn with_layer_and_an_append_box_composes_platform_profile_box_then_imports() {
        let home = tempfile::tempdir().unwrap();
        let mut with_ctx = profile();
        with_ctx.context_files.push(ContextFile {
            path: "notes.md".to_owned(),
            text: "notes\n".to_owned(),
        });
        seed_all(home.path(), &with_ctx, BoxLayerMode::Append);
        let dir = live(home.path());
        use_p(home.path(), &dir, &["--with-layer", box_name()])
            .await
            .0
            .unwrap();
        assert_eq!(
            claude_md(&dir),
            block(&format!(
                "{PLATFORM}{PROFILE}{BOX_TEXT}@fleet-ctx/notes.md\n"
            ))
        );
    }

    #[tokio::test]
    async fn with_layer_and_a_replace_box_drops_the_profile_text_and_keeps_platform() {
        let home = tempfile::tempdir().unwrap();
        seed_all(home.path(), &profile(), BoxLayerMode::Replace);
        let dir = live(home.path());
        use_p(home.path(), &dir, &["--with-layer", box_name()])
            .await
            .0
            .unwrap();
        assert_eq!(claude_md(&dir), block(&format!("{PLATFORM}{BOX_TEXT}")));
    }

    #[tokio::test]
    async fn a_platform_off_profile_never_writes_platform_text() {
        let home = tempfile::tempdir().unwrap();
        let off = Profile {
            platform_layer: PlatformLayer::Off,
            ..profile()
        };
        seed_all(home.path(), &off, BoxLayerMode::Append);
        let dir = live(home.path());
        use_p(home.path(), &dir, &["--with-layer", box_name()])
            .await
            .0
            .unwrap();
        assert_eq!(claude_md(&dir), block(&format!("{PROFILE}{BOX_TEXT}")));
    }

    #[tokio::test]
    async fn a_platform_off_profile_needs_no_pulled_platform_layer() {
        let home = tempfile::tempdir().unwrap();
        let off = Profile {
            platform_layer: PlatformLayer::Off,
            ..profile()
        };
        seed_profile(home.path(), &off);
        let dir = live(home.path());
        use_p(home.path(), &dir, &["--with-layer"]).await.0.unwrap();
        assert_eq!(claude_md(&dir), block(PROFILE));
    }

    #[tokio::test]
    async fn an_unpulled_platform_layer_is_refused_and_nothing_is_written() {
        let home = tempfile::tempdir().unwrap();
        seed_profile(home.path(), &profile());
        let dir = live(home.path());
        let before = snap(home.path());
        let (result, out) = use_p(home.path(), &dir, &["--with-layer"]).await;
        assert_refused(result, 1, LAYER_NOT_PULLED);
        assert_eq!(out, "");
        assert_eq!(snap(home.path()), before);
    }

    #[tokio::test]
    async fn an_unpulled_box_layer_is_refused_and_nothing_is_written() {
        let home = tempfile::tempdir().unwrap();
        seed_profile(home.path(), &profile());
        seed_layer(home.path(), "platform", LayerKind::Platform, None, PLATFORM);
        let dir = live(home.path());
        let before = snap(home.path());
        let (result, out) = use_p(home.path(), &dir, &["--with-layer", box_name()]).await;
        assert_refused(result, 1, LAYER_NOT_PULLED);
        assert_eq!(out, "");
        assert_eq!(snap(home.path()), before);
    }

    #[tokio::test]
    async fn a_platform_entry_of_the_box_kind_is_refused() {
        let home = tempfile::tempdir().unwrap();
        seed_profile(home.path(), &profile());
        seed_layer(
            home.path(),
            "platform",
            LayerKind::Box,
            Some(BoxLayerMode::Append),
            PLATFORM,
        );
        let dir = live(home.path());
        let before = snap(home.path());
        let (result, _) = use_p(home.path(), &dir, &["--with-layer"]).await;
        assert_refused(result, 1, LAYER_NOT_PULLED);
        assert_eq!(snap(home.path()), before);
    }

    #[tokio::test]
    async fn a_tampered_layer_object_is_refused_and_nothing_is_written() {
        let home = tempfile::tempdir().unwrap();
        seed_all(home.path(), &profile(), BoxLayerMode::Append);
        let refs = store(home.path()).read_layer_refs().unwrap();
        let entry = refs.get(&RefName::new(box_name()).unwrap()).unwrap();
        let object = resolve_store_root(None, None, None, home.path(), home.path())
            .unwrap()
            .path()
            .join("layers/box")
            .join(format!("{}.md", entry.hash.as_str()));
        let mut perms = std::fs::metadata(&object).unwrap().permissions();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "test tampers on purpose"
        )]
        perms.set_readonly(false);
        std::fs::set_permissions(&object, perms).unwrap();
        std::fs::write(&object, "box rules, edited\n").unwrap();
        let dir = live(home.path());
        let before = snap(home.path());
        let (result, out) = use_p(home.path(), &dir, &["--with-layer", box_name()]).await;
        assert_refused(result, 5, TAMPERED);
        assert_eq!(out, "");
        assert_eq!(snap(home.path()), before);
    }

    #[tokio::test]
    async fn an_invalid_box_name_is_a_usage_error_without_echo() {
        let home = tempfile::tempdir().unwrap();
        seed_all(home.path(), &profile(), BoxLayerMode::Append);
        let dir = live(home.path());
        let before = snap(home.path());
        let (result, out) = use_p(home.path(), &dir, &["--with-layer", "../evil"]).await;
        assert_refused(result, 2, INVALID_BOX);
        assert_eq!(out, "");
        assert_eq!(snap(home.path()), before);
    }

    #[tokio::test]
    async fn dry_run_with_layer_writes_nothing() {
        let home = tempfile::tempdir().unwrap();
        seed_all(home.path(), &profile(), BoxLayerMode::Append);
        let dir = live(home.path());
        let before = snap(home.path());
        let (result, out) = use_p(
            home.path(),
            &dir,
            &["--with-layer", box_name(), "--dry-run"],
        )
        .await;
        result.unwrap();
        assert!(out.ends_with('\n'), "{out}");
        assert!(out.contains("would use p "), "{out}");
        assert!(out.contains("with layers: platform, box"), "{out}");
        assert!(out.contains(&applied_layers(home.path())), "{out}");
        assert_eq!(snap(home.path()), before);
    }

    fn applied_layers(home: &Path) -> String {
        let refs = store(home).read_layer_refs().unwrap();
        let platform = refs.get(&RefName::new("platform").unwrap()).unwrap();
        let boxed = refs.get(&RefName::new(box_name()).unwrap()).unwrap();
        format!(
            "layer: platform\nversion: 1\nhash: {}\n\n{PLATFORM}\
             layer: box\nversion: 1\nmode: append\nhash: {}\n\n{BOX_TEXT}",
            platform.hash, boxed.hash
        )
    }

    #[tokio::test]
    async fn use_with_layer_prints_each_layer_version_hash_and_text() {
        let home = tempfile::tempdir().unwrap();
        seed_all(home.path(), &profile(), BoxLayerMode::Append);
        let dir = live(home.path());
        let (result, out) = use_p(home.path(), &dir, &["--with-layer", box_name()]).await;
        result.unwrap();
        assert!(out.contains("using p "), "{out}");
        assert!(out.contains(&applied_layers(home.path())), "{out}");
    }

    #[tokio::test]
    async fn current_after_a_layered_use_reports_no_drift_until_an_edit() {
        let home = tempfile::tempdir().unwrap();
        seed_all(home.path(), &profile(), BoxLayerMode::Append);
        let dir = live(home.path());
        use_p(home.path(), &dir, &["--with-layer", box_name()])
            .await
            .0
            .unwrap();
        let (result, out) =
            fleet(home.path(), &["profile", "current", "--target", arg(&dir)]).await;
        result.unwrap();
        assert!(out.ends_with("drift: none\n"), "{out}");
        use_p(home.path(), &dir, &["--with-layer", box_name()])
            .await
            .0
            .unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "edited\n").unwrap();
        let (result, out) =
            fleet(home.path(), &["profile", "current", "--target", arg(&dir)]).await;
        result.unwrap();
        assert!(out.ends_with("drift: CLAUDE.md\n"), "{out}");
    }

    #[tokio::test]
    async fn a_layered_use_then_a_plain_use_returns_to_profile_text_only() {
        let home = tempfile::tempdir().unwrap();
        seed_all(home.path(), &profile(), BoxLayerMode::Append);
        let dir = live(home.path());
        use_p(home.path(), &dir, &["--with-layer"]).await.0.unwrap();
        use_p(home.path(), &dir, &[]).await.0.unwrap();
        assert_eq!(claude_md(&dir), PROFILE);
    }
}
