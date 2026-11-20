//! The shared console shell: navigation, the stylesheet and the rules every page follows.
//! The tests need a Postgres superuser URL in `DATABASE_URL` for `#[sqlx::test]` and live in
//! their own binary because each one binds a socket.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code asserts by panicking"
)]

use std::collections::HashSet;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use fleet_core::credential::Secret;
use fleet_proto::v1::SubmitJobRequest;
use fleet_server::auth::BearerAuth;
use fleet_server::config::{Forge, RepoHosts, Token};
use fleet_server::cred::github::{GithubApi, GithubError, GithubUser};
use fleet_server::cred::repo_fake::FakeVerifier;
use fleet_server::cred::repo_store::RepoStore;
use fleet_server::cred::repo_verify::RepoVerifiers;
use fleet_server::cred::store::CredentialStore;
use fleet_server::cred::{CredentialService, FileSealer, RepoService, Users};
use fleet_server::environments::{EnvironmentService, EnvironmentStore};
use fleet_server::service::serve_with_web;
use fleet_server::store::Store;
use fleet_server::web::{MAX_BODY_BYTES, SESSION_COOKIE, STYLE_CSS, Web, WebAuth};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tonic::transport::server::TcpIncoming;

const WAIT: Duration = Duration::from_secs(20);
const HOSTS: &str = "host=github.com,forge=github,api=https://api.github.com";
const ORIGIN: &str = "https://fleet.example.com";
const CSRF: &str = "csrf-alice-token";
const NAV: [(&str, &str); 12] = [
    ("/jobs", "/jobs"),
    ("/work", "/work"),
    ("/pitfalls", "/pitfalls"),
    ("/profiles", "/profiles"),
    ("/environments", "/environments"),
    ("/repos", "/repos"),
    ("/remotes", "/remotes"),
    ("/credentials", "/credentials"),
    ("/layers/platform", "/layers/platform"),
    ("/tokens", "/tokens"),
    ("/box-tokens", "/box-tokens"),
    ("/account", "/account"),
];

const GROUPS: [(&str, &[&str]); 3] = [
    ("Run", &["Jobs", "Work", "Pitfalls"]),
    (
        "Setup",
        &[
            "Profiles",
            "Environments",
            "Repositories",
            "Remotes",
            "Credentials",
            "Platform layer",
        ],
    ),
    ("Access", &["Tokens", "Box tokens"]),
];

const PUBLIC: [&str; 5] = ["/", "/login", "/setup", "/setup/code", "/enroll/code"];

struct NoGithub;

#[tonic::async_trait]
impl GithubApi for NoGithub {
    async fn user(&self, _token: &Secret) -> Result<GithubUser, GithubError> {
        Err(GithubError::Rejected)
    }
}

fn sealer() -> FileSealer {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("fleet-web-shell-{}-{n}.keys", std::process::id()));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    sealer.unwrap()
}

#[test]
fn sealers_built_in_parallel_do_not_share_a_key_file() {
    let threads: Vec<_> = (0..16)
        .map(|_| std::thread::spawn(|| drop(sealer())))
        .collect();
    for t in threads {
        t.join().unwrap();
    }
}

struct Reply {
    status: u16,
    content_type: String,
    body: String,
}

struct Harness {
    addr: SocketAddr,
    pool: PgPool,
    store: Store,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Harness {
    async fn start(pool: PgPool) -> Self {
        let store = Store::new(pool.clone());
        store.migrate().await.unwrap();
        let users = Users::new(pool.clone());
        let auth = WebAuth::new(pool.clone(), users, ORIGIN, Some("example.com")).unwrap();
        let sealer = Arc::new(sealer());
        let creds = CredentialStore::new(pool.clone(), sealer.clone());
        let verifiers = RepoVerifiers::new(RepoHosts::parse(HOSTS).unwrap()).with(
            Forge::Github,
            Arc::new(FakeVerifier::ok("octo/hello", Some(true))),
        );
        let repos = RepoService::new(
            RepoStore::new(pool.clone(), creds.clone()),
            Arc::new(verifiers),
        );
        let service = CredentialService::new(creds, Arc::new(NoGithub)).with_repos(repos);
        let environments = EnvironmentService::new(EnvironmentStore::new(pool.clone(), sealer));
        let web = Web::with_environments(auth, Some(service), Some(environments), store.clone());
        let bearer = BearerAuth::new(
            &Token::new("box-token-0123456789abcdef0123456789".to_owned()).unwrap(),
            None,
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let kept = store.clone();
        let (stop, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            serve_with_web(&store, &bearer, web, TcpIncoming::from(listener), async {
                let _ = rx.await;
            })
            .await
        });
        Self {
            addr,
            pool,
            store: kept,
            stop: Some(stop),
            task,
        }
    }

    async fn cookie(&self) -> String {
        let user_id: i64 =
            sqlx::query_scalar("INSERT INTO users (username) VALUES ('alice') RETURNING id")
                .fetch_one(&self.pool)
                .await
                .unwrap();
        let id = "a".repeat(64);
        sqlx::query(
            "INSERT INTO web_sessions (id_hash, user_id, csrf, expires_at) \
             VALUES (sha256($1::bytea), $2, $3, now() + interval '1 hour')",
        )
        .bind(id.as_bytes())
        .bind(user_id)
        .bind(CSRF)
        .execute(&self.pool)
        .await
        .unwrap();
        format!("{SESSION_COOKIE}={id}")
    }

    async fn set_admin(&self, admin: bool) {
        sqlx::query("UPDATE users SET is_admin = $1 WHERE username = 'alice'")
            .bind(admin)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn send(&self, request: String) -> Reply {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        let _ = tokio::time::timeout(WAIT, stream.read_to_end(&mut raw))
            .await
            .unwrap();
        let raw = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        let content_type = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.trim().to_owned())
            .unwrap_or_default();
        Reply {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            content_type,
            body: body.to_owned(),
        }
    }

    async fn get(&self, path: &str, cookie: Option<&str>) -> Reply {
        let mut request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        if let Some(cookie) = cookie {
            let _ = write!(request, "Cookie: {cookie}\r\n");
        }
        request.push_str("\r\n");
        self.send(request).await
    }

    async fn post(&self, path: &str, cookie: &str, form: &str) -> Reply {
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nOrigin: {ORIGIN}\r\n\
             Cookie: {cookie}\r\nContent-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n\r\n{form}",
            form.len()
        );
        self.send(request).await
    }

    async fn pages(&self) -> Vec<(String, String)> {
        let cookie = self.cookie().await;
        let mut pages = Vec::new();
        for path in PUBLIC {
            let page = self.get(path, None).await;
            assert_eq!(page.status, 200, "{path}");
            pages.push((path.to_owned(), page.body));
        }
        for (path, _) in NAV {
            let page = self.get(path, Some(&cookie)).await;
            assert_eq!(page.status, 200, "{path}");
            pages.push((path.to_owned(), page.body));
        }
        let code = self
            .post("/account/device-code", &cookie, &format!("csrf={CSRF}"))
            .await;
        assert_eq!(code.status, 200, "{}", code.body);
        pages.push(("/account/device-code".to_owned(), code.body));
        pages
    }

    async fn finish(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(WAIT, self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

fn tags<'a>(html: &'a str, name: &str) -> Vec<&'a str> {
    let open = format!("<{name}");
    let mut found = Vec::new();
    let mut rest = html;
    while let Some(at) = rest.find(&open) {
        let tail = &rest[at..];
        let after = tail.as_bytes().get(open.len()).copied().unwrap_or(b'>');
        let end = tail.find('>').map_or(tail.len(), |end| end + 1);
        if after == b' ' || after == b'>' || after == b'/' || after == b'\n' {
            found.push(&tail[..end]);
        }
        rest = &tail[open.len()..];
    }
    found
}

fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let key = format!(" {name}=\"");
    let start = tag.find(&key)? + key.len();
    let len = tag[start..].find('"')?;
    Some(&tag[start..start + len])
}

fn inline_violations(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut found = Vec::new();
    if lower.contains("<style") {
        found.push("inline <style>".to_owned());
    }
    let mut cursor = 0;
    while let Some(at) = lower[cursor..].find('<') {
        let start = cursor + at;
        let end = lower[start..]
            .find('>')
            .map_or(lower.len(), |end| start + end);
        let tag = &lower[start..end];
        if tag.starts_with("</") || tag.starts_with("<!") {
            cursor = start + 1;
            continue;
        }
        let words: Vec<&str> = tag.split_whitespace().collect();
        if words.iter().any(|w| w.starts_with("style=")) {
            found.push("style attribute".to_owned());
        }
        if words
            .iter()
            .skip(1)
            .any(|w| w.starts_with("on") && w.contains('='))
        {
            found.push("event handler attribute".to_owned());
        }
        if tag.starts_with("<script") {
            let rest = lower.get(end + 1..).unwrap_or_default();
            let body = rest.split("</script>").next().unwrap_or_default();
            if !tag.contains(" src=") || !body.trim().is_empty() {
                found.push("inline script".to_owned());
            }
        }
        cursor = start + 1;
    }
    found
}

fn class_tokens(html: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut rest = html;
    while let Some(at) = rest.find(" class=\"") {
        let tail = &rest[at + " class=\"".len()..];
        let len = tail.find('"').unwrap_or(tail.len());
        out.extend(tail[..len].split_whitespace().map(str::to_owned));
        rest = &tail[len..];
    }
    out
}

fn selectors(css: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut chars = css.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '.' {
            continue;
        }
        let mut name = String::new();
        while let Some(&next) = chars.peek() {
            if next == '\\' {
                chars.next();
                if let Some(escaped) = chars.next() {
                    name.push(escaped);
                }
            } else if next.is_ascii_alphanumeric() || next == '-' || next == '_' {
                name.push(next);
                chars.next();
            } else {
                break;
            }
        }
        if !name.is_empty() {
            out.insert(name);
        }
    }
    out
}

#[test]
fn the_scanner_catches_a_planted_style_attribute() {
    assert!(
        inline_violations("<p style=\"color:red\">x</p>").contains(&"style attribute".to_owned())
    );
    assert!(inline_violations("<style>p{}</style>").contains(&"inline <style>".to_owned()));
    assert!(inline_violations("<script>alert(1)</script>").contains(&"inline script".to_owned()));
    assert!(
        inline_violations("<b onclick=\"x()\">x</b>")
            .contains(&"event handler attribute".to_owned())
    );
    assert_eq!(
        inline_violations("<script src=\"/a.js\" defer=\"\"></script>"),
        Vec::<String>::new()
    );
}

#[test]
fn the_class_check_catches_a_planted_bogus_class() {
    let known = selectors(STYLE_CSS);
    let planted = class_tokens("<p class=\"btn zz-not-a-real-class\">x</p>");
    let missing: Vec<&String> = planted.iter().filter(|c| !known.contains(*c)).collect();
    assert_eq!(missing, ["zz-not-a-real-class"]);
}

#[test]
fn the_stylesheet_is_the_generated_console_build() {
    assert!(
        STYLE_CSS.starts_with("/*! tailwindcss"),
        "{}",
        &STYLE_CSS[..40]
    );
    assert!(STYLE_CSS.contains("--color-base-100"));
    assert!(STYLE_CSS.contains(":focus-visible"));
}

fn hex_channel(hex: &str, at: usize) -> f64 {
    let v = u8::from_str_radix(&hex[at..at + 2], 16).unwrap();
    let c = f64::from(v) / 255.0;
    if c <= 0.03928 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn luminance(hex: &str) -> f64 {
    0.0722f64.mul_add(
        hex_channel(hex, 5),
        0.7152f64.mul_add(hex_channel(hex, 3), 0.2126 * hex_channel(hex, 1)),
    )
}

fn contrast(a: &str, b: &str) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

const ROLES: [&str; 12] = [
    "--color-hover",
    "--color-base-100",
    "--color-base-200",
    "--color-base-300",
    "--color-base-content",
    "--color-muted",
    "--color-link",
    "--color-success",
    "--color-warning",
    "--color-info",
    "--color-error",
    "--color-neutral",
];

fn block<'a>(css: &'a str, marker: &str) -> &'a str {
    let at = css
        .find(marker)
        .unwrap_or_else(|| panic!("no block {marker}"));
    let tail = &css[at + marker.len()..];
    &tail[..tail.find('}').unwrap()]
}

fn dark_theme() -> &'static str {
    block(STYLE_CSS, "[data-theme=console]{")
}

fn light_theme() -> &'static str {
    block(STYLE_CSS, "[data-theme=console-light]{")
}

fn light_media() -> &'static str {
    block(
        STYLE_CSS,
        "@media (prefers-color-scheme:light){:root:not([data-theme]){",
    )
}

fn token(block: &str, name: &str) -> String {
    let start = block
        .find(&format!("{name}:#"))
        .unwrap_or_else(|| panic!("no token {name}"))
        + name.len()
        + 1;
    let hex: String = block[start + 1..]
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect();
    match hex.len() {
        3 => {
            let mut out = String::from("#");
            for c in hex.chars() {
                out.push(c);
                out.push(c);
            }
            out
        }
        6 => format!("#{hex}"),
        n => panic!("{name} has {n} hex digits"),
    }
}

#[test]
fn the_contrast_helper_matches_known_ratios() {
    assert!((contrast("#000000", "#ffffff") - 21.0).abs() < 0.01);
    assert!((contrast("#777777", "#ffffff") - 4.48).abs() < 0.02);
}

#[test]
fn light_and_dark_both_define_every_role() {
    for (label, css) in [
        ("dark theme", dark_theme()),
        ("light theme", light_theme()),
        ("light media query", light_media()),
    ] {
        for role in ROLES {
            assert!(css.contains(&format!("{role}:#")), "{label} lacks {role}");
        }
    }
    for role in ROLES {
        assert_eq!(
            token(light_theme(), role),
            token(light_media(), role),
            "{role} differs between the light theme and the media query"
        );
    }
}

#[test]
fn the_themes_use_the_specified_surface_and_link_colours() {
    assert_eq!(token(dark_theme(), "--color-base-100"), "#0d1117");
    assert_eq!(token(dark_theme(), "--color-base-200"), "#090c10");
    assert_eq!(token(dark_theme(), "--color-link"), "#58a6ff");
    assert_eq!(token(light_theme(), "--color-base-100"), "#ffffff");
    assert_eq!(token(light_theme(), "--color-base-200"), "#f6f8fa");
    assert_eq!(token(light_theme(), "--color-link"), "#0969da");
    assert_ne!(
        token(dark_theme(), "--color-link"),
        token(dark_theme(), "--color-success")
    );
    assert_ne!(
        token(light_theme(), "--color-link"),
        token(light_theme(), "--color-success")
    );
}

#[test]
fn the_stylesheet_has_no_nav_fade_rule() {
    assert!(
        !STYLE_CSS.contains("nav-fade"),
        "the wrapped top bar needs no fade"
    );
}

#[test]
fn root_font_size_is_16px() {
    assert!(STYLE_CSS.contains("html{font-size:16px}"), "no 16px root");
    assert!(!STYLE_CSS.contains("font-size:13px"), "13px root remains");
}

#[test]
fn spacing_unit_is_4px() {
    assert!(STYLE_CSS.contains("--spacing:4px"), "no 4px spacing unit");
    assert!(!STYLE_CSS.contains("--spacing:.25rem"));
}

#[test]
fn text_meets_aa_contrast_on_its_surfaces_in_both_themes() {
    for (label, css) in [("dark", dark_theme()), ("light", light_theme())] {
        let on_surface = [
            "--color-base-content",
            "--color-muted",
            "--color-link",
            "--color-success",
            "--color-warning",
            "--color-info",
            "--color-error",
        ];
        let on_sunken = ["--color-base-content", "--color-muted", "--color-link"];
        let checks = [
            ("--color-base-100", &on_surface[..]),
            ("--color-base-200", &on_sunken[..]),
            ("--color-hover", &on_sunken[..]),
        ];
        for (bg_name, fgs) in checks {
            let bg = token(css, bg_name);
            for fg_name in fgs {
                let fg = token(css, fg_name);
                let ratio = contrast(&fg, &bg);
                assert!(
                    ratio >= 4.5,
                    "{label}: {fg_name} {fg} on {bg_name} {bg} is {ratio:.2}"
                );
            }
        }
    }
}

#[test]
fn menu_titles_use_the_muted_role() {
    assert!(
        STYLE_CSS.contains(".menu-title{color:var(--color-muted)}"),
        "menu-title is not muted"
    );
}

fn box_name() -> String {
    ["box", "-", "7"].concat()
}

fn sidebar(html: &str) -> &str {
    let from = html.find("aria-label=\"Main\"").unwrap();
    &html[from..from + html[from..].find("</nav>").unwrap()]
}

fn mobile_menu(html: &str) -> &str {
    let from = html.find("<details").unwrap();
    &html[from..from + html[from..].find("</details>").unwrap()]
}

fn groups(html: &str) -> Vec<(String, Vec<String>)> {
    let marker = "class=\"sidebar-group-label\">";
    let footer = html.find("class=\"sidebar-footer\"").unwrap_or(html.len());
    let mut out = Vec::new();
    let mut rest = &html[..footer];
    let Some(first) = rest.find(marker) else {
        return out;
    };
    rest = &rest[first + marker.len()..];
    loop {
        let end = rest.find(marker).unwrap_or(rest.len());
        let chunk = &rest[..end];
        let label = chunk[..chunk.find('<').unwrap()].to_owned();
        let links = chunk
            .split("<a ")
            .skip(1)
            .map(|a| {
                let body = &a[a.find('>').unwrap() + 1..];
                body[..body.find("</a>").unwrap()].to_owned()
            })
            .collect();
        out.push((label, links));
        if end == rest.len() {
            break;
        }
        rest = &rest[end + marker.len()..];
    }
    out
}

fn current(html: &str) -> Vec<&str> {
    tags(html, "a")
        .into_iter()
        .filter(|tag| tag.contains("aria-current=\"page\""))
        .collect()
}

#[test]
fn nav_links_and_the_menu_summary_meet_the_target_sizes() {
    assert!(
        STYLE_CSS.contains(".sidebar-link{min-block-size:32px"),
        "no 32px sidebar link rule"
    );
    assert!(
        STYLE_CSS
            .contains(".mobile-menu>summary{cursor:pointer;align-items:center;min-block-size:44px"),
        "no 44px menu summary rule"
    );
}

#[test]
fn main_buttons_header_links_and_checkboxes_have_a_24px_minimum_target() {
    for rule in [
        "main .btn-xs{min-block-size:24px}",
        "main header a{",
        "main .checkbox{--size:24px}",
        "main .btn-sm{min-block-size:24px}",
    ] {
        assert!(STYLE_CSS.contains(rule), "missing {rule}");
    }
    let at = STYLE_CSS.find("main header a{").unwrap();
    let body = &STYLE_CSS[at..at + STYLE_CSS[at..].find('}').unwrap()];
    assert!(body.contains("min-block-size:24px"), "{body}");
    assert!(body.contains("align-items:center"), "{body}");
}

#[test]
fn an_unchecked_checkbox_border_meets_3_to_1_on_every_surface() {
    let rule = ".checkbox:not(:checked){border-color:#";
    let at = STYLE_CSS
        .find(rule)
        .expect("no solid unchecked checkbox border rule");
    let fg = &STYLE_CSS[at + rule.len() - 1..at + rule.len() + 6];
    for surface in ["--color-base-100", "--color-base-200"] {
        let bg = token(STYLE_CSS, surface);
        let ratio = contrast(fg, &bg);
        assert!(ratio >= 3.0, "{fg} on {bg} is {ratio:.2}");
    }
}

#[test]
fn shell_buttons_have_a_24px_minimum_target() {
    assert!(
        STYLE_CSS.contains("nav .btn-xs{min-block-size:24px}")
            || STYLE_CSS.contains(",nav .btn-xs{min-block-size:24px}"),
        "no 24px nav button rule"
    );
}

#[sqlx::test]
async fn the_skip_link_target_takes_focus_on_every_page(pool: PgPool) {
    let h = Harness::start(pool).await;
    for (path, body) in h.pages().await {
        assert!(body.contains("href=\"#app\""), "{path}");
        let mains = tags(&body, "main");
        assert_eq!(mains.len(), 1, "{path}");
        assert_eq!(attr(mains[0], "id"), Some("app"), "{path}");
        assert_eq!(attr(mains[0], "tabindex"), Some("-1"), "{path}");
    }
    h.finish().await;
}

#[sqlx::test]
async fn the_sidebar_has_three_labelled_groups_in_order(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    let page = h.get("/jobs", Some(&cookie)).await;
    let want: Vec<(String, Vec<String>)> = GROUPS
        .iter()
        .map(|(label, links)| {
            (
                (*label).to_owned(),
                links.iter().map(|l| (*l).to_owned()).collect(),
            )
        })
        .collect();
    assert_eq!(groups(sidebar(&page.body)), want);
    assert_eq!(groups(mobile_menu(&page.body)), want);
    h.finish().await;
}

#[sqlx::test]
async fn the_shell_renders_one_sign_out_form_for_both_buttons(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    let page = h.get("/jobs", Some(&cookie)).await;
    let forms: Vec<&str> = tags(&page.body, "form")
        .into_iter()
        .filter(|t| attr(t, "action") == Some("/logout"))
        .collect();
    assert_eq!(forms.len(), 1, "{forms:?}");
    assert_eq!(attr(forms[0], "id"), Some("logout"));
    let buttons: Vec<&str> = tags(&page.body, "button")
        .into_iter()
        .filter(|t| attr(t, "form") == Some("logout"))
        .collect();
    assert_eq!(buttons.len(), 2, "{buttons:?}");
    let main = page.body.find("<main").unwrap();
    assert!(!page.body[main..].contains("form=\"logout\""));
    h.finish().await;
}

const ERROR_MARKER: &str = "echo-me-not";

fn assert_error_page(reply: &Reply, status: u16, label: &str) {
    assert_eq!(reply.status, status, "{label}");
    assert!(
        reply.content_type.starts_with("text/html"),
        "{label} {}",
        reply.content_type
    );
    assert!(reply.body.starts_with("<!DOCTYPE html>"), "{label}");
    assert!(reply.body.contains("<html lang=\"en\""), "{label}");
    assert_eq!(tags(&reply.body, "title").len(), 1, "{label}");
    assert_eq!(reply.body.matches("<h1").count(), 1, "{label}");
    assert!(reply.body.contains("<main id=\"app\""), "{label}");
    assert!(reply.body.contains("href=\"/\""), "{label}");
    assert!(
        reply
            .body
            .contains(&format!("<p id=\"error-status\">{status}</p>")),
        "{label}"
    );
    assert!(!reply.body.contains(ERROR_MARKER), "{label}");
    assert_eq!(
        inline_violations(&reply.body),
        Vec::<String>::new(),
        "{label}"
    );
}

#[sqlx::test]
async fn every_error_status_renders_in_the_html_shell_without_echo(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    let unknown = h.get(&format!("/{ERROR_MARKER}"), Some(&cookie)).await;
    assert_error_page(&unknown, 404, "unknown path");
    assert!(unknown.body.contains("Not found"));
    let missing_box = h.get("/box-tokens/layer", Some(&cookie)).await;
    assert_error_page(&missing_box, 404, "missing box param");
    let unknown_box = h
        .get(
            &format!("/box-tokens/layer?box={ERROR_MARKER}"),
            Some(&cookie),
        )
        .await;
    assert_error_page(&unknown_box, 404, "unknown box");
    let forbidden = h
        .post(
            "/box-tokens/revoke",
            &cookie,
            &format!("csrf={ERROR_MARKER}&id=1"),
        )
        .await;
    assert_error_page(&forbidden, 403, "wrong csrf");
    let over = format!("csrf={CSRF}&url={}", "q".repeat(MAX_BODY_BYTES));
    let too_large = h.post("/repos/add", &cookie, &over).await;
    assert_error_page(&too_large, 413, "body too large");
    assert!(!too_large.body.contains("qqqqqqqq"));
    let known = selectors(STYLE_CSS);
    let missing: Vec<String> = class_tokens(&unknown.body)
        .into_iter()
        .filter(|class| !known.contains(class))
        .collect();
    assert!(missing.is_empty(), "{missing:?}");
    let redirect = h.get("/jobs", None).await;
    assert_eq!(redirect.status, 303);
    h.finish().await;
}

#[sqlx::test]
async fn no_viewer_sees_a_catalog_link(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    for admin in [false, true] {
        h.set_admin(admin).await;
        let page = h.get("/jobs", Some(&cookie)).await;
        assert!(!page.body.contains("href=\"/catalog\""), "{admin}");
        assert_eq!(
            page.body.matches("href=\"/layers/platform\"").count(),
            2,
            "{admin}"
        );
        let catalog = h.get("/catalog", Some(&cookie)).await;
        assert_eq!(catalog.status, 404, "{admin}");
    }
    h.finish().await;
}

#[sqlx::test]
async fn the_shell_marks_exactly_one_active_item_per_container(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    for (path, active) in NAV {
        let page = h.get(path, Some(&cookie)).await;
        assert_eq!(page.status, 200, "{path}");
        assert_eq!(
            page.body.matches("aria-current=\"page\"").count(),
            2,
            "{path}"
        );
        for part in [sidebar(&page.body), mobile_menu(&page.body)] {
            let marked = current(part);
            assert_eq!(marked.len(), 1, "{path}");
            assert_eq!(attr(marked[0], "href"), Some(active), "{path}");
            assert!(attr(marked[0], "class").unwrap().contains("sidebar-link"));
        }
    }
    h.finish().await;
}

#[sqlx::test]
async fn signed_in_pages_carry_no_script_but_the_passkey_one(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    for (path, _) in NAV {
        let page = h.get(path, Some(&cookie)).await;
        for script in tags(&page.body, "script") {
            assert_eq!(attr(script, "src"), Some("/static/passkey.js"), "{path}");
        }
    }
    let jobs = h.get("/jobs", Some(&cookie)).await;
    assert_eq!(tags(&jobs.body, "script"), Vec::<&str>::new());
    assert!(!jobs.body.contains("navfocus"));
    h.finish().await;
}

#[sqlx::test]
async fn the_nav_focus_script_is_gone(pool: PgPool) {
    let h = Harness::start(pool).await;
    let reply = h.get("/static/navfocus.js", None).await;
    assert_eq!(reply.status, 404);
    h.finish().await;
}

#[sqlx::test]
async fn the_mobile_menu_is_a_details_disclosure_without_handlers(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    let page = h.get("/jobs", Some(&cookie)).await;
    let details = tags(&page.body, "details");
    assert_eq!(details.len(), 1, "{details:?}");
    assert!(attr(details[0], "class").unwrap().contains("mobile-menu"));
    let menu = mobile_menu(&page.body);
    assert!(menu.contains("<summary"));
    assert_eq!(inline_violations(menu), Vec::<String>::new());
    assert_eq!(tags(&page.body, "nav").len(), 2);
    h.finish().await;
}

#[sqlx::test]
async fn sign_out_and_account_live_in_the_footer_only(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    let page = h.get("/jobs", Some(&cookie)).await;
    let side = sidebar(&page.body);
    let footer = &side[side.find("class=\"sidebar-footer\"").unwrap()..];
    assert!(footer.contains("Sign out"));
    assert!(footer.contains("href=\"/account\""));
    assert!(footer.contains("alice"));
    let before_footer = &side[..side.len() - footer.len()];
    assert!(!before_footer.contains("Sign out"));
    assert!(!before_footer.contains("/account"));
    let menu = mobile_menu(&page.body);
    let summary = &menu[..menu.find("</summary>").unwrap()];
    assert!(!summary.contains("Sign out"));
    assert!(!summary.contains("/account"));
    let rest = &menu[summary.len()..];
    assert!(rest.contains("Sign out") && rest.contains("href=\"/account\""));
    assert_eq!(side.matches("Sign out").count(), 1);
    assert_eq!(menu.matches("Sign out").count(), 1);
    assert_eq!(side.matches("href=\"/account\"").count(), 1);
    assert_eq!(menu.matches("href=\"/account\"").count(), 1);
    h.finish().await;
}

#[sqlx::test]
async fn each_token_page_marks_its_own_item(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    for path in ["/tokens", "/box-tokens"] {
        let page = h.get(path, Some(&cookie)).await;
        for part in [sidebar(&page.body), mobile_menu(&page.body)] {
            assert!(part.contains("href=\"/box-tokens\""), "{path}");
            let marked = current(part);
            assert_eq!(marked.len(), 1, "{path}");
            assert_eq!(attr(marked[0], "href"), Some(path), "{path}");
        }
    }
    let issued = h
        .post(
            "/box-tokens/issue",
            &cookie,
            &format!("csrf={CSRF}&box_name={}", box_name()),
        )
        .await;
    assert_eq!(issued.status, 200, "{}", issued.body);
    assert!(issued.body.contains("Box token issued"));
    let marked = current(sidebar(&issued.body));
    assert_eq!(marked.len(), 1);
    assert_eq!(attr(marked[0], "href"), Some("/box-tokens"));
    h.finish().await;
}

#[sqlx::test]
async fn page_headers_have_no_shell_prompt(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    let page = h.get("/account", Some(&cookie)).await;
    assert!(!page.body.contains("text-primary\">$"), "{}", page.body);
    h.finish().await;
}

#[sqlx::test]
async fn no_page_carries_inline_style_script_or_handlers(pool: PgPool) {
    let h = Harness::start(pool).await;
    for (path, body) in h.pages().await {
        assert_eq!(inline_violations(&body), Vec::<String>::new(), "{path}");
    }
    h.finish().await;
}

#[sqlx::test]
async fn every_class_in_a_page_exists_in_the_stylesheet(pool: PgPool) {
    let h = Harness::start(pool).await;
    let known = selectors(STYLE_CSS);
    for (path, body) in h.pages().await {
        let missing: Vec<String> = class_tokens(&body)
            .into_iter()
            .filter(|class| !known.contains(class))
            .collect();
        assert!(missing.is_empty(), "{path}: {missing:?}");
    }
    h.finish().await;
}

#[sqlx::test]
async fn every_page_is_accessible_markup(pool: PgPool) {
    let h = Harness::start(pool).await;
    for (path, body) in h.pages().await {
        assert!(body.starts_with("<!DOCTYPE html>"), "{path}");
        assert!(body.contains("<html lang=\"en\""), "{path}");
        assert_eq!(body.matches("<h1").count(), 1, "{path}");
        assert!(body.contains("<main id=\"app\""), "{path}");
        let labels: Vec<&str> = tags(&body, "label");
        let for_ids: HashSet<&str> = labels.iter().filter_map(|tag| attr(tag, "for")).collect();
        for control in ["input", "select", "textarea"] {
            for tag in tags(&body, control) {
                if attr(tag, "type") == Some("hidden") {
                    continue;
                }
                let id = attr(tag, "id");
                assert!(id.is_some_and(|id| for_ids.contains(id)), "{path}: {tag}");
            }
        }
    }
    h.finish().await;
}

#[sqlx::test]
async fn the_account_page_carries_mode_and_csrf_on_main(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    let page = h.get("/account", Some(&cookie)).await;
    let main = tags(&page.body, "main");
    assert_eq!(main.len(), 1);
    assert_eq!(attr(main[0], "data-mode"), Some("add"));
    assert_eq!(attr(main[0], "data-csrf"), Some(CSRF));
    assert!(!tags(&page.body, "body")[0].contains("data-"));
    h.finish().await;
}

const TRANSCRIPT_HOOKS: [&str; 4] = ["tx-entry", "tx-note", "tx-result-total", "tx-list"];

#[sqlx::test]
async fn the_job_transcript_page_has_no_inline_style_and_known_classes(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    let user_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'alice'")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    let request = SubmitJobRequest {
        idempotency_key: "k1".to_owned(),
        prompt: "p".to_owned(),
        repo: "https://example.com/org/repo.git".to_owned(),
        base_ref: "main".to_owned(),
        open_pr: false,
        agent: String::new(),
        profile: String::new(),
        environment: String::new(),
        platform_off: false,
        claude_login: String::new(),
    };
    let id = h
        .store
        .submit_job_for(Some(user_id), &request)
        .await
        .unwrap()
        .job_id;
    let lines = [
        serde_json::json!({"type": "assistant", "message": {"id": "m1", "role": "assistant",
            "content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}],
            "usage": {"input_tokens": 3, "output_tokens": 20}}, "parent_tool_use_id": null}),
        serde_json::json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": "boom", "is_error": true}]},
            "parent_tool_use_id": null}),
        serde_json::json!({"type": "fleet_note", "text": "note"}),
        serde_json::json!({"type": "result", "subtype": "success", "is_error": false,
            "num_turns": 1, "duration_ms": 5, "total_cost_usd": 0.5,
            "usage": {"input_tokens": 3, "output_tokens": 20}}),
    ];
    for (n, line) in lines.iter().enumerate() {
        sqlx::query(
            "INSERT INTO job_transcript (job_id, seq, ts_ms, chunk, truncated) \
             VALUES ($1, $2, 1, $3, false)",
        )
        .bind(&id)
        .bind(i64::try_from(n).unwrap() + 1)
        .bind(line.to_string())
        .execute(&h.pool)
        .await
        .unwrap();
    }
    let known = selectors(STYLE_CSS);
    for path in [format!("/jobs/{id}"), format!("/jobs/{id}?raw=1")] {
        let page = h.get(&path, Some(&cookie)).await;
        assert_eq!(page.status, 200, "{path}");
        assert_eq!(
            inline_violations(&page.body),
            Vec::<String>::new(),
            "{path}"
        );
        let missing: Vec<String> = class_tokens(&page.body)
            .into_iter()
            .filter(|class| !known.contains(class) && !TRANSCRIPT_HOOKS.contains(&class.as_str()))
            .collect();
        assert!(missing.is_empty(), "{path}: {missing:?}");
    }
    let pretty = h.get(&format!("/jobs/{id}"), Some(&cookie)).await;
    assert!(pretty.body.contains("data-kind=\"tool\""));
    h.finish().await;
}

#[sqlx::test]
async fn the_error_page_back_link_is_an_accent_link_with_a_24px_target(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    let missing = h.get("/no-such-page", Some(&cookie)).await;
    let link = tags(&missing.body, "a")
        .into_iter()
        .find(|t| attr(t, "href") == Some("/"))
        .unwrap_or_default();
    let class = attr(link, "class").unwrap_or_default();
    let classes: Vec<&str> = class.split(' ').collect();
    for want in [
        "link",
        "link-accent",
        "inline-flex",
        "items-center",
        "min-h-[24px]",
    ] {
        assert!(classes.contains(&want), "{link} {want}");
    }
    assert!(!classes.contains(&"link-hover"), "{link}");
    assert!(STYLE_CSS.contains(".min-h-\\[24px\\]{min-height:24px}"));
    h.finish().await;
}

#[sqlx::test]
async fn the_error_page_names_the_status_once_in_sentence_case(pool: PgPool) {
    let h = Harness::start(pool).await;
    let cookie = h.cookie().await;
    let missing = h.get("/no-such-page", Some(&cookie)).await;
    assert!(
        missing
            .body
            .contains("<h1 class=\"mb-2 text-sm font-bold\">Not found</h1>"),
        "{}",
        missing.body
    );
    assert!(!missing.body.contains("Not Found"));
    assert!(
        !missing.body.to_lowercase().contains(">not found</p>"),
        "{}",
        missing.body
    );
    let over = format!("csrf={CSRF}&url={}", "q".repeat(MAX_BODY_BYTES));
    let too_large = h.post("/repos/add", &cookie, &over).await;
    assert!(
        too_large.body.contains(">Payload too large</h1>"),
        "{}",
        too_large.body
    );
    h.finish().await;
}

#[test]
fn small_inputs_and_table_links_have_a_24px_minimum_target() {
    for rule in [
        "main .input-sm{min-block-size:24px}",
        "main td a.link{min-inline-size:24px}",
        "#error-message:first-letter{text-transform:uppercase}",
    ] {
        assert!(STYLE_CSS.contains(rule), "missing {rule}");
    }
}
