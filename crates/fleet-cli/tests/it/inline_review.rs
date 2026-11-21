//! `fleet admin inline list` and `fleet admin inline show` against a fake `FleetProfiles`
//! server: an admin reply, every mapped status, an empty list, an oversized reply, the page-token
//! loop across an empty page and its cap, withheld bodies, a malformed reply, and hostile server
//! strings sanitised in every printed field. A paging model behind [`InlinePages`] drives a
//! shrunk page cap, unreadable entries and the two `show` passes. The tests live in their own
//! binary because most bind a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use fleet_cli::Scrub;
use fleet_cli::inline_review::{
    ADMIN_ONLY, DATA_LOSS, FAILED, InlinePages, Kind, MALFORMED, MAX_INLINE_PAGES, NO_CONTENT,
    NOT_FOUND, PAGE_LIMIT, PAGE_SIZE, REJECTED, REPLY_OVERSIZED, ShowArgs, TRUNCATED, UNAVAILABLE,
    list_with, show_with,
};
use fleet_cli::profile_sync::UNAUTHENTICATED;
use fleet_cli::{Cli, CliError, run};
use fleet_proto::MAX_INLINE_REPLY_BYTES;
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
            calls.push(request.clone());
            calls.len() - 1
        };
        match &self.script {
            Script::Status(code) => Err(Status::new(*code, LEAK)),
            Script::Forever => Ok(Response::new(ListInlineContentReply {
                profiles: Vec::new(),
                next_page_token: format!("{}", index + 1),
            })),
            Script::Pages(pages) => std::iter::once("")
                .chain(pages.iter().map(|p| p.next_page_token.as_str()))
                .position(|token| token == request.page_token)
                .and_then(|at| pages.get(at))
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
        unreadable: false,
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
async fn the_page_loop_stops_at_its_cap_with_the_truncation_marker() {
    let fake = Fake::new(Script::Forever);
    let (result, out) = cli(&fake, &["list"]).await;
    assert_eq!(refusal(result), (5, PAGE_LIMIT.to_owned()));
    assert_eq!(out, format!("{TRUNCATED}\n"));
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
    let calls: Vec<(String, bool)> = fake
        .calls()
        .into_iter()
        .map(|c| (c.page_token, c.include_bodies))
        .collect();
    assert_eq!(
        calls,
        [
            (String::new(), false),
            ("4".to_owned(), false),
            ("4".to_owned(), true)
        ]
    );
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

#[derive(Default)]
struct Model {
    profiles: Vec<InlineProfileContent>,
    plain_page: usize,
    body_page: usize,
    calls: Vec<ListInlineContentRequest>,
}

impl Model {
    fn new(profiles: Vec<InlineProfileContent>, plain_page: usize, body_page: usize) -> Self {
        Self {
            profiles,
            plain_page,
            body_page,
            calls: Vec::new(),
        }
    }
}

impl InlinePages for Model {
    fn page(
        &mut self,
        request: ListInlineContentRequest,
    ) -> impl Future<Output = Result<ListInlineContentReply, Status>> {
        std::future::ready(self.reply(request))
    }
}

impl Model {
    fn reply(
        &mut self,
        request: ListInlineContentRequest,
    ) -> Result<ListInlineContentReply, Status> {
        let start: usize = if request.page_token.is_empty() {
            0
        } else {
            request
                .page_token
                .parse()
                .map_err(|_| Status::invalid_argument("token"))?
        };
        let size = if request.include_bodies {
            self.body_page
        } else {
            self.plain_page
        };
        let end = (start + size).min(self.profiles.len());
        let mut profiles = self
            .profiles
            .get(start..end)
            .map(<[_]>::to_vec)
            .unwrap_or_default();
        if !request.include_bodies {
            for f in profiles
                .iter_mut()
                .flat_map(|p| p.items.iter_mut())
                .flat_map(|i| i.files.iter_mut())
            {
                f.body = None;
            }
        }
        self.calls.push(request);
        let next = if end < self.profiles.len() {
            end.to_string()
        } else {
            String::new()
        };
        Ok(ListInlineContentReply {
            profiles,
            next_page_token: next,
        })
    }
}

fn named(owner: &str, name: &str) -> InlineProfileContent {
    let mut entry = bob();
    owner.clone_into(&mut entry.owner);
    name.clone_into(&mut entry.profile);
    entry
}

fn unreadable(owner: &str, name: &str) -> InlineProfileContent {
    let mut entry = profile(owner, name, Vec::new());
    entry.unreadable = true;
    entry
}

fn show_args(owner: &str, name: &str) -> ShowArgs {
    ShowArgs {
        owner: owner.to_owned(),
        profile: name.to_owned(),
        kind: None,
        name: None,
    }
}

#[tokio::test]
async fn show_finds_a_profile_past_the_page_cap_of_body_pages() {
    let profiles = (0..6).map(|n| named("bob", &format!("p{n}"))).collect();
    let mut model = Model::new(profiles, 3, 1);
    let mut out = Vec::new();
    show_with(
        &mut model,
        &Scrub::default(),
        &show_args("bob", "p3"),
        &mut out,
        2,
    )
    .await
    .unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.starts_with("owner: bob\nprofile: p3\n"), "{out}");
    assert!(
        out.ends_with("[skill] deploy\n--- SKILL.md (6 bytes)\nShip.\n"),
        "{out}"
    );
    let calls: Vec<(&str, bool, u32)> = model
        .calls
        .iter()
        .map(|c| (c.page_token.as_str(), c.include_bodies, c.limit))
        .collect();
    assert_eq!(
        calls,
        [
            ("", false, PAGE_SIZE),
            ("3", false, PAGE_SIZE),
            ("3", true, PAGE_SIZE)
        ]
    );
}

#[tokio::test]
async fn show_refuses_at_the_page_cap_when_the_profile_is_further() {
    let profiles = (0..6).map(|n| named("bob", &format!("p{n}"))).collect();
    let mut model = Model::new(profiles, 2, 1);
    let mut out = Vec::new();
    let result = show_with(
        &mut model,
        &Scrub::default(),
        &show_args("bob", "p5"),
        &mut out,
        2,
    )
    .await;
    assert_eq!(refusal(result), (5, PAGE_LIMIT.to_owned()));
    assert_eq!(out, Vec::<u8>::new());
}

#[tokio::test]
async fn list_over_the_page_cap_prints_the_rows_and_the_truncation_marker() {
    let profiles = vec![named("a", "x"), named("b", "y"), named("c", "z")];
    let mut model = Model::new(profiles, 1, 1);
    let mut out = Vec::new();
    let result = list_with(&mut model, &Scrub::default(), &mut out, 2).await;
    assert_eq!(refusal(result), (5, PAGE_LIMIT.to_owned()));
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!(
            "a/x v3 skill deploy files=1 bytes=6\nb/y v3 skill deploy files=1 bytes=6\n{TRUNCATED}\n"
        )
    );
    assert!(model.calls.iter().all(|c| c.limit == PAGE_SIZE));
}

#[tokio::test]
async fn list_prints_an_unreadable_profile_between_good_ones() {
    let profiles = vec![named("a", "x"), unreadable("b", "y"), named("c", "z")];
    let mut model = Model::new(profiles, 50, 50);
    let mut out = Vec::new();
    list_with(&mut model, &Scrub::default(), &mut out, 2)
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "a/x v3 skill deploy files=1 bytes=6\n\
         b/y v3 unreadable on the server\n\
         c/z v3 skill deploy files=1 bytes=6\n"
    );
}

#[tokio::test]
async fn show_prints_an_unreadable_profile_with_the_fixed_line() {
    let mut model = Model::new(vec![unreadable("b", "y")], 50, 50);
    let mut out = Vec::new();
    let mut args = show_args("b", "y");
    args.kind = Some(Kind::Skill);
    show_with(&mut model, &Scrub::default(), &args, &mut out, 2)
        .await
        .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!(
            "owner: b\nprofile: y\nversion: 3\nhash: {}\ncontent: unreadable on the server\n\n",
            "ab".repeat(32)
        )
    );
}

#[tokio::test]
async fn an_unreadable_entry_with_items_is_malformed() {
    let mut bad = named("b", "y");
    bad.unreadable = true;
    let mut model = Model::new(vec![bad], 50, 50);
    let mut out = Vec::new();
    let result = list_with(&mut model, &Scrub::default(), &mut out, 2).await;
    assert_eq!(refusal(result), (5, MALFORMED.to_owned()));
}

#[tokio::test]
async fn show_checks_only_the_matching_entry() {
    let mut other = named("a", "x");
    if let Some(first) = other.items.first_mut() {
        first.kind = 99;
        first.files = vec![file("SKILL.md", Some("abc"), 4)];
    }
    let mut model = Model::new(vec![other, named("b", "y")], 50, 50);
    let mut out = Vec::new();
    show_with(
        &mut model,
        &Scrub::default(),
        &show_args("b", "y"),
        &mut out,
        2,
    )
    .await
    .unwrap();
    assert!(String::from_utf8(out).unwrap().contains("[skill] deploy"));
}
