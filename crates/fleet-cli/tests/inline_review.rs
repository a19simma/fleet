//! `fleet admin inline list` and `fleet admin inline show` against a fake `FleetProfiles`
//! server: an admin reply, every mapped status, an empty list, an oversized reply, the page-token
//! loop across an empty page and its cap, withheld bodies, a malformed reply, and hostile server
//! strings sanitised in every printed field. The tests live in their own binary because each
//! one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use fleet_cli::inline_review::{
    ADMIN_ONLY, DATA_LOSS, FAILED, MALFORMED, MAX_INLINE_PAGES, MAX_INLINE_REPLY_BYTES, NO_CONTENT,
    NOT_FOUND, PAGE_LIMIT, REJECTED, REPLY_OVERSIZED, UNAVAILABLE,
};
use fleet_cli::profile_sync::UNAUTHENTICATED;
use fleet_cli::{Cli, CliError, run};
use fleet_proto::v1::fleet_profiles_server::{FleetProfiles, FleetProfilesServer};
use fleet_proto::v1::{
    CreateProfileRequest, GetProfileRequest, InlineContentFile, InlineContentItem,
    InlineContentKind, InlineProfileContent, ListInlineContentReply, ListInlineContentRequest,
    ListProfilesReply, ListProfilesRequest, Profile as WireProfile, ProfileVersion,
    ShareProfileRequest, UnshareProfileRequest,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Code, Request, Response, Status};

const TOKEN: &str = "client-token-0123456789abcdef";
const WAIT: Duration = Duration::from_secs(60);
const LEAK: &str = "server detail \u{1b}[31m leak";

#[derive(Clone)]
enum Script {
    Pages(Vec<ListInlineContentReply>),
    Status(Code),
    Forever,
}

#[derive(Clone)]
struct Fake {
    script: Script,
    calls: Arc<Mutex<Vec<ListInlineContentRequest>>>,
}

impl Fake {
    fn new(script: Script) -> Self {
        Self {
            script,
            calls: Arc::default(),
        }
    }

    fn pages(pages: Vec<ListInlineContentReply>) -> Self {
        Self::new(Script::Pages(pages))
    }

    fn calls(&self) -> Vec<ListInlineContentRequest> {
        self.calls.lock().unwrap().clone()
    }
}

#[tonic::async_trait]
impl FleetProfiles for Fake {
    async fn create_profile(
        &self,
        _request: Request<CreateProfileRequest>,
    ) -> Result<Response<ProfileVersion>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn get_profile(
        &self,
        _request: Request<GetProfileRequest>,
    ) -> Result<Response<ProfileVersion>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn list_profiles(
        &self,
        _request: Request<ListProfilesRequest>,
    ) -> Result<Response<ListProfilesReply>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn share_profile(
        &self,
        _request: Request<ShareProfileRequest>,
    ) -> Result<Response<WireProfile>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn unshare_profile(
        &self,
        _request: Request<UnshareProfileRequest>,
    ) -> Result<Response<WireProfile>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn list_inline_content(
        &self,
        request: Request<ListInlineContentRequest>,
    ) -> Result<Response<ListInlineContentReply>, Status> {
        let request = request.into_inner();
        let bodies = request.include_bodies;
        let index = {
            let mut calls = self
                .calls
                .lock()
                .map_err(|_| Status::internal("poisoned"))?;
            calls.push(request);
            calls.len() - 1
        };
        match &self.script {
            Script::Status(code) => Err(Status::new(*code, LEAK)),
            Script::Forever => Ok(Response::new(ListInlineContentReply {
                profiles: Vec::new(),
                next_page_token: format!("{}", index + 1),
            })),
            Script::Pages(pages) => pages
                .get(index)
                .cloned()
                .map(|mut reply| {
                    if !bodies {
                        for f in reply
                            .profiles
                            .iter_mut()
                            .flat_map(|p| p.items.iter_mut())
                            .flat_map(|i| i.files.iter_mut())
                        {
                            f.body = None;
                        }
                    }
                    Response::new(reply)
                })
                .ok_or_else(|| Status::internal("fake: no more pages")),
        }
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

async fn cli(fake: &Fake, args: &[&str]) -> (Result<(), CliError>, String) {
    let addr = serve(fake.clone()).await;
    let url = format!("http://{addr}");
    let mut full = vec!["fleet", "--server", url.as_str(), "admin", "inline"];
    full.extend_from_slice(args);
    let parsed = Cli::try_parse_from(full).unwrap();
    let mut out = Vec::new();
    let result = tokio::time::timeout(
        WAIT,
        run(
            parsed,
            |name| (name == "FLEET_CLIENT_TOKEN").then(|| TOKEN.to_owned()),
            &mut &b""[..],
            &mut out,
        ),
    )
    .await
    .unwrap();
    (result, String::from_utf8_lossy(&out).into_owned())
}

fn refusal(result: Result<(), CliError>) -> (u8, String) {
    let error = result.unwrap_err();
    (error.exit_code(), error.to_string())
}

fn file(path: &str, body: Option<&str>, size: usize) -> InlineContentFile {
    InlineContentFile {
        path: path.to_owned(),
        size: u64::try_from(size).unwrap(),
        body: body.map(str::to_owned),
    }
}

fn body_file(path: &str, body: &str) -> InlineContentFile {
    file(path, Some(body), body.len())
}

fn item(kind: InlineContentKind, name: &str, files: Vec<InlineContentFile>) -> InlineContentItem {
    InlineContentItem {
        kind: kind.into(),
        name: name.to_owned(),
        files,
        version: String::new(),
    }
}

fn tool(name: &str, version: &str) -> InlineContentItem {
    InlineContentItem {
        kind: InlineContentKind::Tool.into(),
        name: name.to_owned(),
        files: Vec::new(),
        version: version.to_owned(),
    }
}

fn profile(owner: &str, name: &str, items: Vec<InlineContentItem>) -> InlineProfileContent {
    InlineProfileContent {
        owner: owner.to_owned(),
        profile: name.to_owned(),
        version: 3,
        hash: "ab".repeat(32),
        items,
        bodies_withheld: false,
    }
}

fn page(profiles: Vec<InlineProfileContent>, token: &str) -> ListInlineContentReply {
    ListInlineContentReply {
        profiles,
        next_page_token: token.to_owned(),
    }
}

fn ada() -> InlineProfileContent {
    profile(
        "ada",
        "dev",
        vec![
            item(
                InlineContentKind::Skill,
                "review",
                vec![
                    body_file("SKILL.md", "Review it.\n"),
                    body_file("ref.md", "More.\n"),
                ],
            ),
            item(
                InlineContentKind::Context,
                "notes/a.md",
                vec![body_file("notes/a.md", "Note.\n")],
            ),
            item(
                InlineContentKind::Subagent,
                "tester",
                vec![body_file("agents/tester.md", "Test.\n")],
            ),
            tool("jq", "1.7.1"),
        ],
    )
}

fn bob() -> InlineProfileContent {
    profile(
        "bob",
        "ops",
        vec![item(
            InlineContentKind::Skill,
            "deploy",
            vec![body_file("SKILL.md", "Ship.\n")],
        )],
    )
}

const ADA_LINES: &str = "ada/dev v3 skill review files=2 bytes=17\n\
     ada/dev v3 context notes/a.md files=1 bytes=6\n\
     ada/dev v3 subagent tester files=1 bytes=6\n\
     ada/dev v3 tool jq version=1.7.1\n";

const BOB_LINES: &str = "bob/ops v3 skill deploy files=1 bytes=6\n";

#[tokio::test]
async fn an_admin_reply_is_listed_one_line_per_item_without_bodies() {
    let fake = Fake::pages(vec![page(vec![ada(), bob()], "")]);
    let (result, out) = cli(&fake, &["list"]).await;
    result.unwrap();
    assert_eq!(out, format!("{ADA_LINES}{BOB_LINES}"));
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls
            .iter()
            .all(|c| !c.include_bodies && c.page_token.is_empty())
    );
}

#[tokio::test]
async fn an_empty_list_prints_the_fixed_none_line() {
    let fake = Fake::pages(vec![page(Vec::new(), "")]);
    let (result, out) = cli(&fake, &["list"]).await;
    result.unwrap();
    assert_eq!(out, format!("{NO_CONTENT}\n"));
}

#[tokio::test]
async fn the_page_loop_follows_tokens_across_an_empty_page() {
    let fake = Fake::pages(vec![
        page(vec![ada()], "7"),
        page(Vec::new(), "9"),
        page(vec![bob()], ""),
    ]);
    let (result, out) = cli(&fake, &["list"]).await;
    result.unwrap();
    assert_eq!(out, format!("{ADA_LINES}{BOB_LINES}"));
    let tokens: Vec<String> = fake.calls().into_iter().map(|c| c.page_token).collect();
    assert_eq!(tokens, ["", "7", "9"]);
}

#[tokio::test]
async fn the_page_loop_stops_at_its_cap_and_prints_nothing() {
    let fake = Fake::new(Script::Forever);
    let (result, out) = cli(&fake, &["list"]).await;
    assert_eq!(refusal(result), (5, PAGE_LIMIT.to_owned()));
    assert_eq!(out, "");
    assert_eq!(fake.calls().len(), MAX_INLINE_PAGES);
}

#[tokio::test]
async fn the_page_loop_cap_allows_exactly_the_last_page() {
    let mut pages: Vec<ListInlineContentReply> = (1..MAX_INLINE_PAGES)
        .map(|n| page(Vec::new(), &n.to_string()))
        .collect();
    pages.push(page(vec![bob()], ""));
    let fake = Fake::pages(pages);
    let (result, out) = cli(&fake, &["list"]).await;
    result.unwrap();
    assert_eq!(out, BOB_LINES);
    assert_eq!(fake.calls().len(), MAX_INLINE_PAGES);
}

fn padded(len: usize) -> InlineProfileContent {
    let body = "x".repeat(len);
    profile(
        "ada",
        "big",
        vec![item(
            InlineContentKind::Skill,
            "s",
            vec![body_file("SKILL.md", &body)],
        )],
    )
}

#[tokio::test]
async fn an_oversized_reply_exits_5_and_prints_nothing() {
    let fake = Fake::pages(vec![page(vec![padded(MAX_INLINE_REPLY_BYTES + 1)], "")]);
    let (result, out) = cli(&fake, &["show", "ada", "big"]).await;
    assert_eq!(refusal(result), (5, REPLY_OVERSIZED.to_owned()));
    assert_eq!(out, "");
}

#[tokio::test]
async fn a_reply_just_under_the_cap_is_listed() {
    let len = MAX_INLINE_REPLY_BYTES - 1024;
    let fake = Fake::pages(vec![page(vec![padded(len)], "")]);
    let (result, out) = cli(&fake, &["show", "ada", "big"]).await;
    result.unwrap();
    assert!(out.contains(&format!("--- SKILL.md ({len} bytes)\n")));
    assert!(out.ends_with(&format!("{}\n", "x".repeat(len))));
}

async fn status_refused(code: Code, expected: &str, exit: u8) {
    for verb in [&["list"][..], &["show", "ada", "dev"][..]] {
        let fake = Fake::new(Script::Status(code));
        let (result, out) = cli(&fake, verb).await;
        let (got_exit, message) = refusal(result);
        assert_eq!((got_exit, message.as_str()), (exit, expected), "{code:?}");
        assert!(!message.contains("server detail"));
        assert_eq!(out, "");
    }
}

#[tokio::test]
async fn permission_denied_maps_to_the_fixed_admin_only_message() {
    status_refused(Code::PermissionDenied, ADMIN_ONLY, 1).await;
}

#[tokio::test]
async fn data_loss_maps_to_a_fixed_message() {
    status_refused(Code::DataLoss, DATA_LOSS, 1).await;
}

#[tokio::test]
async fn unavailable_maps_to_a_fixed_message() {
    status_refused(Code::Unavailable, UNAVAILABLE, 1).await;
}

#[tokio::test]
async fn unauthenticated_maps_to_a_fixed_message() {
    status_refused(Code::Unauthenticated, UNAUTHENTICATED, 1).await;
}

#[tokio::test]
async fn invalid_argument_maps_to_a_fixed_message() {
    status_refused(Code::InvalidArgument, REJECTED, 1).await;
}

#[tokio::test]
async fn any_other_status_maps_to_a_fixed_message() {
    status_refused(Code::Internal, FAILED, 1).await;
}

const ADA_SHOW: &str = "owner: ada\nprofile: dev\nversion: 3\nhash: \
    abababababababababababababababababababababababababababababababab\n\n\
    [skill] review\n--- SKILL.md (11 bytes)\nReview it.\n--- ref.md (6 bytes)\nMore.\n\
    [context] notes/a.md\n--- notes/a.md (6 bytes)\nNote.\n\
    [subagent] tester\n--- agents/tester.md (6 bytes)\nTest.\n\
    [tool] jq 1.7.1\n";

#[tokio::test]
async fn show_finds_the_profile_on_a_later_page_and_asks_for_bodies() {
    let fake = Fake::pages(vec![page(vec![bob()], "4"), page(vec![ada()], "8")]);
    let (result, out) = cli(&fake, &["show", "ada", "dev"]).await;
    result.unwrap();
    assert_eq!(out, ADA_SHOW);
    let calls = fake.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|c| c.include_bodies));
}

#[tokio::test]
async fn show_selects_one_item_by_kind_and_name() {
    let fake = Fake::pages(vec![page(vec![ada()], "")]);
    let (result, out) = cli(
        &fake,
        &[
            "show", "ada", "dev", "--kind", "subagent", "--name", "tester",
        ],
    )
    .await;
    result.unwrap();
    assert_eq!(
        out,
        "owner: ada\nprofile: dev\nversion: 3\nhash: \
         abababababababababababababababababababababababababababababababab\n\n\
         [subagent] tester\n--- agents/tester.md (6 bytes)\nTest.\n"
    );
}

#[tokio::test]
async fn show_selects_every_item_of_one_kind() {
    let fake = Fake::pages(vec![page(vec![ada()], "")]);
    let (result, out) = cli(&fake, &["show", "ada", "dev", "--kind", "tool"]).await;
    result.unwrap();
    assert!(out.ends_with("\n\n[tool] jq 1.7.1\n"), "{out}");
}

#[tokio::test]
async fn show_of_an_absent_profile_or_item_is_not_found() {
    for args in [
        &["show", "ada", "nope"][..],
        &["show", "bob", "dev"][..],
        &["show", "ada", "dev", "--kind", "skill", "--name", "tester"][..],
    ] {
        let fake = Fake::pages(vec![page(vec![ada()], "")]);
        let (result, out) = cli(&fake, args).await;
        assert_eq!(refusal(result), (1, NOT_FOUND.to_owned()), "{args:?}");
        assert_eq!(out, "");
    }
}

#[tokio::test]
async fn show_refuses_a_hostile_owner_argument_before_connecting() {
    let fake = Fake::pages(vec![page(vec![ada()], "")]);
    let (result, out) = cli(&fake, &["show", "ada\u{1b}[2J", "dev"]).await;
    let (exit, message) = refusal(result);
    assert_eq!(exit, 2);
    assert!(!message.contains('\u{1b}'));
    assert_eq!(out, "");
    assert_eq!(fake.calls().len(), 0);
}

#[tokio::test]
async fn show_displays_withheld_bodies() {
    let mut withheld = profile(
        "ada",
        "dev",
        vec![item(
            InlineContentKind::Skill,
            "review",
            vec![file("SKILL.md", None, 600_000)],
        )],
    );
    withheld.bodies_withheld = true;
    let fake = Fake::pages(vec![page(vec![withheld], "")]);
    let (result, out) = cli(&fake, &["show", "ada", "dev"]).await;
    result.unwrap();
    assert_eq!(
        out,
        "owner: ada\nprofile: dev\nversion: 3\nhash: \
         abababababababababababababababababababababababababababababababab\n\
         bodies: withheld by the server, over its reply size cap\n\n\
         [skill] review\n--- SKILL.md (600000 bytes)\n(body withheld)\n"
    );
}

#[tokio::test]
async fn list_marks_withheld_bodies() {
    let mut withheld = bob();
    withheld.bodies_withheld = true;
    let fake = Fake::pages(vec![page(vec![withheld], "")]);
    let (result, out) = cli(&fake, &["list"]).await;
    result.unwrap();
    assert_eq!(
        out,
        "bob/ops v3 skill deploy files=1 bytes=6 bodies-withheld\n"
    );
}

#[tokio::test]
async fn a_malformed_reply_exits_5() {
    let mut unknown_kind = bob();
    if let Some(first) = unknown_kind.items.first_mut() {
        first.kind = 99;
    }
    let mut missing_body = ada();
    if let Some(first) = missing_body.items.first_mut() {
        first.files = vec![file("SKILL.md", None, 3)];
    }
    let mut wrong_size = ada();
    if let Some(first) = wrong_size.items.first_mut() {
        first.files = vec![file("SKILL.md", Some("abc"), 4)];
    }
    let cases = [
        (&["list"][..], unknown_kind),
        (&["show", "ada", "dev"][..], missing_body),
        (&["show", "ada", "dev"][..], wrong_size),
    ];
    for (args, reply) in cases {
        let fake = Fake::pages(vec![page(vec![reply], "")]);
        let (result, out) = cli(&fake, args).await;
        assert_eq!(refusal(result), (5, MALFORMED.to_owned()), "{args:?}");
        assert_eq!(out, "");
    }
}

const HOSTILE: [(&str, &str); 8] = [
    ("ansi", "\u{1b}[31m"),
    ("cr", "\r"),
    ("crlf", "\r\n"),
    ("nel", "\u{85}"),
    ("line separator", "\u{2028}"),
    ("rlo", "\u{202E}"),
    ("lri", "\u{2066}"),
    ("bell", "\u{7}"),
];

fn assert_clean(out: &str, row: &str) {
    assert!(
        !out.chars()
            .any(|c| c != '\n' && c != '\t' && fleet_core::text::is_hostile(c)),
        "{row}: {out:?}"
    );
}

#[tokio::test]
async fn show_sanitises_bodies_for_every_hostile_row() {
    for (row, hostile) in HOSTILE {
        let body = format!("a{hostile}b\n");
        let reply = profile(
            "ada",
            "dev",
            vec![item(
                InlineContentKind::Skill,
                "review",
                vec![body_file("SKILL.md", &body)],
            )],
        );
        let fake = Fake::pages(vec![page(vec![reply], "")]);
        let (result, out) = cli(&fake, &["show", "ada", "dev"]).await;
        result.unwrap();
        assert_clean(&out, row);
        let kept = if hostile == "\u{1b}[31m" {
            "a[31mb\n"
        } else if hostile == "\r\n" {
            "a\nb\n"
        } else {
            "ab\n"
        };
        let tail = format!("--- SKILL.md ({} bytes)\n{kept}", body.len());
        assert!(out.ends_with(&tail), "{row}: {out:?}");
    }
}

#[tokio::test]
async fn show_redacts_the_client_token_in_bodies() {
    let reply = profile(
        "ada",
        "dev",
        vec![item(
            InlineContentKind::Skill,
            "review",
            vec![body_file("SKILL.md", &format!("token {TOKEN}\n"))],
        )],
    );
    let fake = Fake::pages(vec![page(vec![reply], "")]);
    let (result, out) = cli(&fake, &["show", "ada", "dev"]).await;
    result.unwrap();
    assert!(!out.contains(TOKEN), "{out}");
}

fn hostile_profile(owner: &str, name: &str, hostile: &str) -> InlineProfileContent {
    let mut reply = profile(
        owner,
        name,
        vec![
            item(
                InlineContentKind::Skill,
                &format!("rev{hostile}iew"),
                vec![body_file(&format!("SK{hostile}ILL.md"), "ok\n")],
            ),
            tool(&format!("j{hostile}q"), &format!("1.{hostile}7")),
        ],
    );
    reply.hash = format!("ab{hostile}cd");
    reply
}

#[tokio::test]
async fn hostile_owner_profile_item_and_path_strings_are_sanitised_in_list() {
    for (row, hostile) in HOSTILE {
        let reply = hostile_profile(&format!("ad{hostile}a"), &format!("de{hostile}v"), hostile);
        let fake = Fake::pages(vec![page(vec![reply], "")]);
        let (result, out) = cli(&fake, &["list"]).await;
        result.unwrap();
        assert_clean(&out, row);
        assert_eq!(out.lines().count(), 2, "{row}: {out:?}");
    }
}

#[tokio::test]
async fn hostile_item_path_version_and_hash_strings_are_sanitised_in_show() {
    for (row, hostile) in HOSTILE {
        let fake = Fake::pages(vec![page(vec![hostile_profile("ada", "dev", hostile)], "")]);
        let (result, out) = cli(&fake, &["show", "ada", "dev"]).await;
        result.unwrap();
        assert_clean(&out, row);
        assert!(
            out.starts_with("owner: ada\nprofile: dev\nversion: 3\nhash: ab"),
            "{row}: {out:?}"
        );
        assert_eq!(out.lines().count(), 9, "{row}: {out:?}");
    }
}

#[tokio::test]
async fn show_never_matches_a_hostile_server_owner_to_a_clean_argument() {
    let reply = hostile_profile("ad\u{202E}a", "dev", "\u{202E}");
    let fake = Fake::pages(vec![page(vec![reply], "")]);
    let (result, out) = cli(&fake, &["show", "ada", "dev"]).await;
    assert_eq!(refusal(result), (1, NOT_FOUND.to_owned()));
    assert_eq!(out, "");
}
