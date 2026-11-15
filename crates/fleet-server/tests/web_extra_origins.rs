//! Extra web origins from `FLEET_WEB_EXTRA_ORIGINS`: passkey login from a listed origin, refusal
//! of near-miss origins, the per-route scope of the trust and `/.well-known/webauthn`. They need
//! a Postgres superuser URL in `DATABASE_URL` for `#[sqlx::test]`.

#![expect(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "test code asserts by panicking"
)]

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use fleet_server::auth::BearerAuth;
use fleet_server::config::{ExtraOrigins, Token};
use fleet_server::cred::users::Users;
use fleet_server::service::serve_with_web;
use fleet_server::store::Store;
use fleet_server::web::{EXTRA_ORIGIN_SCOPES, ExtraOriginScope, Web, WebAuth};
use serde_json::{Value, json};
use sqlx::PgPool;
use syn::ext::IdentExt as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tonic::transport::server::TcpIncoming;
use webauthn_authenticator_rs::WebauthnAuthenticator;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_rs::prelude::Url;

const WAIT: Duration = Duration::from_secs(20);
const ORIGIN: &str = "https://fleet.example.com";
const EXTRA: &str = "https://poc.example.com";
const SECOND: &str = "https://poc-kit.example.com";
const HOSTILE: [&str; 4] = [
    "https://other.example.com",
    "http://poc.example.com",
    "https://poc.example.com.",
    "https://poc.example.com:8443",
];
const EVIL: &str = "https://evil.example.com";
const ENROLL_AND_ADD: [&str; 4] = [
    "/passkey/enroll/start",
    "/passkey/enroll/finish",
    "/passkey/add/start",
    "/passkey/add/finish",
];
const SIGNED_HOSTILE: [&str; 2] = ["https://other.example.com", "https://poc.example.com:8443"];
const FORM: (&str, &str) = ("Content-Type", "application/x-www-form-urlencoded");
const SESSIONS: &str = "SELECT count(*) FROM web_sessions";

type Authenticator = WebauthnAuthenticator<SoftPasskey>;

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Vec<String> {
        self.head
            .lines()
            .filter_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name)
                    .then(|| value.trim().to_owned())
            })
            .collect()
    }

    fn cookie(&self) -> Option<String> {
        self.header("set-cookie").into_iter().next()
    }
}

struct Harness {
    addr: SocketAddr,
    pool: PgPool,
    users: Users,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Harness {
    async fn start(pool: PgPool, extra: &str) -> Self {
        let users = Users::new(pool.clone());
        let extra = ExtraOrigins::parse(extra, Some(ORIGIN)).unwrap();
        let auth = WebAuth::with_extra_origins(
            pool.clone(),
            users.clone(),
            ORIGIN,
            Some("example.com"),
            &extra,
        )
        .unwrap();
        let web = Web::with_auth(auth);
        let store = Store::new(pool.clone());
        let bearer = BearerAuth::new(
            &Token::new("box-token-0123456789abcdef0123456789".to_owned()).unwrap(),
            None,
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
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
            users,
            stop: Some(stop),
            task,
        }
    }

    async fn send(&self, method: &str, path: &str, extra: &[(&str, &str)], body: &[u8]) -> Reply {
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        if !extra
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("origin"))
        {
            let _ = write!(request, "Origin: {ORIGIN}\r\n");
        }
        for (key, value) in extra {
            let _ = write!(request, "{key}: {value}\r\n");
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let _ = stream.write_all(body).await;
        let mut raw = Vec::new();
        let _ = tokio::time::timeout(WAIT, stream.read_to_end(&mut raw))
            .await
            .unwrap();
        let raw = String::from_utf8_lossy(&raw).into_owned();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        Reply {
            status,
            head: head.to_owned(),
            body: body.to_owned(),
        }
    }

    async fn post(&self, path: &str, extra: &[(&str, &str)], body: &Value) -> Reply {
        let mut headers = vec![("Content-Type", "application/json")];
        headers.extend_from_slice(extra);
        self.send("POST", path, &headers, body.to_string().as_bytes())
            .await
    }

    async fn setup(&self, authn: &mut Authenticator, name: &str) -> Reply {
        let code = self.users.issue_setup_code().await.unwrap().unwrap();
        let code = String::from_utf8(code.expose().to_vec()).unwrap();
        let start = self
            .post(
                "/passkey/setup/start",
                &[],
                &json!({ "code": code, "username": name }),
            )
            .await;
        assert_eq!(start.status, 200, "{}", start.body);
        let start: Value = serde_json::from_str(&start.body).unwrap();
        let options = serde_json::from_value(start["options"].clone()).unwrap();
        let credential = authn
            .do_registration(Url::parse(ORIGIN).unwrap(), options)
            .unwrap();
        self.post(
            "/passkey/setup/finish",
            &[],
            &json!({ "ceremony": start["ceremony"], "credential": credential }),
        )
        .await
    }

    async fn login(
        &self,
        authn: &mut Authenticator,
        name: &str,
        header_origin: &str,
        client_origin: &str,
    ) -> Reply {
        let origin = [("Origin", header_origin)];
        let start = self
            .post(
                "/passkey/login/start",
                &origin,
                &json!({ "username": name }),
            )
            .await;
        if start.status != 200 {
            return start;
        }
        let start: Value = serde_json::from_str(&start.body).unwrap();
        let credential = authn
            .do_authentication(
                Url::parse(client_origin).unwrap(),
                serde_json::from_value(start["options"].clone()).unwrap(),
            )
            .unwrap();
        self.post(
            "/passkey/login/finish",
            &origin,
            &json!({ "ceremony": start["ceremony"], "credential": credential }),
        )
        .await
    }

    async fn sessions(&self) -> i64 {
        sqlx::query_scalar(SESSIONS)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn csrf(&self) -> String {
        sqlx::query_scalar("SELECT csrf FROM web_sessions")
            .fetch_one(&self.pool)
            .await
            .unwrap()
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

fn authenticator() -> Authenticator {
    WebauthnAuthenticator::new(SoftPasskey::new(true))
}

/// A route declared by a topcoat route attribute, with each path parameter filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeclaredRoute {
    method: String,
    path: String,
}

impl DeclaredRoute {
    fn mutating(&self) -> bool {
        !SAFE_METHODS.contains(&self.method.as_str())
    }
}

/// The attribute macros of `topcoat-router-macro` 0.11.0 that declare a route
/// (`src/lib.rs:7` `page` and `src/lib.rs:25` `route`). Their argument grammar in
/// `topcoat-router-grammar` 0.11.0 is an optional method set (`method.rs:13`: one method,
/// a bracketed list or `*`) and an optional path literal (`page.rs:26`, `route.rs:25`); a
/// page without methods serves `GET` (`page.rs:151`).
const ROUTE_MACROS: [&str; 2] = ["page", "route"];
const HTTP_METHODS: [&str; 9] = [
    "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "CONNECT", "TRACE",
];
const SAFE_METHODS: [&str; 2] = ["GET", "HEAD"];
const MIN_DECLARED_ROUTES: usize = 80;
/// Attribute names found under `src` that never declare a route, by the last path segment.
/// Any other attribute fails the scan, so a renamed or unknown route macro cannot hide.
const NON_ROUTE_ATTRIBUTES: [&str; 12] = [
    "async_trait",
    "cfg",
    "component",
    "default",
    "derive",
    "doc",
    "expect",
    "main",
    "must_use",
    "non_exhaustive",
    "serde",
    "test",
];
const FILE_DOES_NOT_PARSE: &str = "file does not parse";
const CFG_ATTR_DOES_NOT_PARSE: &str = "cfg_attr arguments do not parse";
const ROUTE_ARGS_DO_NOT_PARSE: &str = "route arguments do not parse";
const PATH_NOT_LITERAL: &str = "path attribute without a plain string literal";
const PATH_LEAVES_SRC: &str = "path attribute leaves src";
const MODULE_NOT_FOUND: &str = "module file not found under src";
const ATTRIBUTE_IN_MACRO: &str = "attribute inside macro body does not parse";
const USE_RENAMES_ROUTE: &str = "use renames a route macro";
const NOT_ALLOWLISTED: &str = "attribute not on the non-route allowlist";

/// The method set of a route attribute as written.
enum Methods {
    Absent,
    Wildcard,
    Listed(Vec<syn::Ident>),
}

/// The arguments of a route attribute as written: a method set, then an optional path.
struct RouteArgs {
    methods: Methods,
    path: Option<syn::LitStr>,
}

impl syn::parse::Parse for RouteArgs {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let methods = if input.peek(syn::Token![*]) {
            input.parse::<syn::Token![*]>()?;
            Methods::Wildcard
        } else if input.peek(syn::token::Bracket) {
            let list;
            syn::bracketed!(list in input);
            Methods::Listed(
                syn::punctuated::Punctuated::<syn::Ident, syn::Token![,]>::parse_terminated(&list)?
                    .into_iter()
                    .collect(),
            )
        } else if input.peek(syn::Ident) {
            Methods::Listed(vec![input.parse()?])
        } else {
            Methods::Absent
        };
        let path = if input.is_empty() {
            None
        } else {
            Some(input.parse()?)
        };
        Ok(Self { methods, path })
    }
}

/// Parses the arguments of one route attribute, or names why it cannot.
fn classify(macro_name: &str, meta: &syn::Meta) -> Result<Vec<DeclaredRoute>, &'static str> {
    let list = match meta {
        syn::Meta::Path(_) => return Err("attribute without arguments"),
        syn::Meta::NameValue(_) => return Err(ROUTE_ARGS_DO_NOT_PARSE),
        syn::Meta::List(list) => list,
    };
    if !matches!(list.delimiter, syn::MacroDelimiter::Paren(_)) {
        return Err(ROUTE_ARGS_DO_NOT_PARSE);
    }
    let args: RouteArgs = syn::parse2(list.tokens.clone()).map_err(|_| ROUTE_ARGS_DO_NOT_PARSE)?;
    let methods: Vec<String> = match args.methods {
        Methods::Wildcard => return Err("wildcard method set"),
        Methods::Absent if macro_name == "page" => vec!["GET".to_owned()],
        Methods::Absent => return Err("route without methods"),
        Methods::Listed(idents) => idents
            .iter()
            .map(|ident| ident.unraw().to_string())
            .collect(),
    };
    if methods.is_empty() {
        return Err("empty method list");
    }
    if methods.iter().any(|m| !HTTP_METHODS.contains(&m.as_str())) {
        return Err("unknown method");
    }
    let literal = args
        .path
        .filter(|lit| lit.suffix().is_empty())
        .ok_or("path is not one plain string literal")?;
    let path = literal.value();
    if path.contains(['"', '\\']) || !path.starts_with('/') {
        return Err("path is not absolute and plain");
    }
    let filled = path
        .split('/')
        .map(|segment| {
            if segment.starts_with('{') {
                "x"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    Ok(methods
        .into_iter()
        .map(|method| DeclaredRoute {
            method,
            path: filled.clone(),
        })
        .collect())
}

/// The relative file named by a `path` attribute, refused unless it is one plain literal
/// naming a relative `.rs` file with only normal components.
fn module_path(meta: &syn::Meta) -> Result<String, &'static str> {
    let syn::Meta::NameValue(pair) = meta else {
        return Err(PATH_NOT_LITERAL);
    };
    let syn::Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Str(literal),
        ..
    }) = &pair.value
    else {
        return Err(PATH_NOT_LITERAL);
    };
    if !literal.suffix().is_empty() {
        return Err(PATH_NOT_LITERAL);
    }
    let value = literal.value();
    let path = std::path::Path::new(&value);
    let inside = !value.is_empty()
        && !value.contains('\\')
        && path.extension().is_some_and(|ext| ext == "rs")
        && path
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)));
    if inside {
        Ok(value)
    } else {
        Err(PATH_LEAVES_SRC)
    }
}

/// The attribute `meta` stands for, with every `cfg_attr` expanded into its attributes.
fn expand(meta: &syn::Meta, out: &mut Vec<syn::Meta>) -> Result<(), &'static str> {
    if !is_named(meta.path(), "cfg_attr") {
        out.push(meta.clone());
        return Ok(());
    }
    let syn::Meta::List(list) = meta else {
        return Err(CFG_ATTR_DOES_NOT_PARSE);
    };
    let parts = list
        .parse_args_with(syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
        .map_err(|_| CFG_ATTR_DOES_NOT_PARSE)?;
    if parts.len() < 2 {
        return Err(CFG_ATTR_DOES_NOT_PARSE);
    }
    parts.iter().skip(1).try_for_each(|part| expand(part, out))
}

/// The contents of every `#[..]` and `#![..]` in `tokens`, at any depth, parsed as an
/// attribute; `None` marks one that does not parse.
fn macro_attributes(tokens: proc_macro2::TokenStream, out: &mut Vec<Option<syn::Meta>>) {
    let trees: Vec<proc_macro2::TokenTree> = tokens.into_iter().collect();
    for (at, tree) in trees.iter().enumerate() {
        match tree {
            proc_macro2::TokenTree::Group(group) => macro_attributes(group.stream(), out),
            proc_macro2::TokenTree::Punct(punct) if punct.as_char() == '#' => {
                let next = match trees.get(at + 1) {
                    Some(proc_macro2::TokenTree::Punct(bang)) if bang.as_char() == '!' => {
                        trees.get(at + 2)
                    }
                    other => other,
                };
                if let Some(proc_macro2::TokenTree::Group(group)) = next
                    && group.delimiter() == proc_macro2::Delimiter::Bracket
                {
                    out.push(syn::parse2(group.stream()).ok());
                }
            }
            _ => {}
        }
    }
}

/// Whether `path` is the single identifier `name`, raw spelling included.
fn is_named(path: &syn::Path, name: &str) -> bool {
    path.get_ident().is_some_and(|ident| ident.unraw() == name)
}

/// Collects each `use` rename of a route macro, so an alias still names a route.
#[derive(Default)]
struct Aliases {
    names: Vec<(String, &'static str)>,
}

impl<'ast> syn::visit::Visit<'ast> for Aliases {
    fn visit_use_rename(&mut self, rename: &'ast syn::UseRename) {
        if let Some(original) = ROUTE_MACROS
            .iter()
            .find(|name| rename.ident.unraw() == **name)
        {
            self.names
                .push((rename.rename.unraw().to_string(), original));
        }
    }
}

/// Where module files of the scanned file live, when the scan reads a real file.
struct ModuleContext {
    src: std::path::PathBuf,
    file_dir: std::path::PathBuf,
    module_dir: std::path::PathBuf,
    inline_depth: usize,
}

/// The routes and refusals of one parsed file.
struct Scan {
    route_names: Vec<(String, &'static str)>,
    routes: Vec<DeclaredRoute>,
    refused: Vec<&'static str>,
    modules: Option<ModuleContext>,
}

impl Scan {
    fn classify_meta(&mut self, meta: &syn::Meta) -> Result<(), &'static str> {
        let name = meta
            .path()
            .segments
            .last()
            .map(|segment| segment.ident.unraw().to_string())
            .unwrap_or_default();
        if let Some((_, original)) = self.route_names.iter().find(|(alias, _)| *alias == name) {
            let found = classify(original, meta)?;
            self.routes.extend(found);
            Ok(())
        } else if name == "path" {
            module_path(meta).map(drop)
        } else if NON_ROUTE_ATTRIBUTES.contains(&name.as_str()) {
            Ok(())
        } else {
            Err(NOT_ALLOWLISTED)
        }
    }

    fn resolve_module(&self, item: &syn::ItemMod, path: Option<&str>) -> Result<(), &'static str> {
        let Some(context) = &self.modules else {
            return Ok(());
        };
        let candidates = match path {
            Some(path) if context.inline_depth == 0 => vec![context.file_dir.join(path)],
            Some(path) => vec![context.module_dir.join(path)],
            None => {
                let name = item.ident.unraw().to_string();
                vec![
                    context.module_dir.join(format!("{name}.rs")),
                    context.module_dir.join(name).join("mod.rs"),
                ]
            }
        };
        candidates
            .iter()
            .filter_map(|file| file.canonicalize().ok())
            .any(|file| file.is_file() && file.starts_with(&context.src))
            .then_some(())
            .ok_or(MODULE_NOT_FOUND)
    }
}

/// The relative file of the first valid `path` attribute in `attrs`, `cfg_attr` included.
fn path_attribute(attrs: &[syn::Attribute]) -> Option<String> {
    let mut metas = Vec::new();
    for attr in attrs {
        let _ = expand(&attr.meta, &mut metas);
    }
    metas
        .iter()
        .filter(|meta| is_named(meta.path(), "path"))
        .find_map(|meta| module_path(meta).ok())
}

impl<'ast> syn::visit::Visit<'ast> for Scan {
    fn visit_attribute(&mut self, attr: &'ast syn::Attribute) {
        let mut metas = Vec::new();
        let outcome = expand(&attr.meta, &mut metas)
            .and_then(|()| metas.iter().try_for_each(|meta| self.classify_meta(meta)));
        if let Err(reason) = outcome {
            self.refused.push(reason);
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let mut found = Vec::new();
        macro_attributes(mac.tokens.clone(), &mut found);
        for meta in found {
            let mut metas = Vec::new();
            let outcome = meta
                .ok_or(ATTRIBUTE_IN_MACRO)
                .and_then(|meta| expand(&meta, &mut metas))
                .and_then(|()| metas.iter().try_for_each(|meta| self.classify_meta(meta)));
            if let Err(reason) = outcome {
                self.refused.push(reason);
            }
        }
        syn::visit::visit_macro(self, mac);
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        let path = path_attribute(&item.attrs);
        if item.content.is_none() {
            if let Err(reason) = self.resolve_module(item, path.as_deref()) {
                self.refused.push(reason);
            }
            syn::visit::visit_item_mod(self, item);
            return;
        }
        let saved = self.modules.as_mut().map(|context| {
            let saved = context.module_dir.clone();
            context.module_dir = match &path {
                Some(path) => context.module_dir.join(path),
                None => context.module_dir.join(item.ident.unraw().to_string()),
            };
            context.inline_depth += 1;
            saved
        });
        syn::visit::visit_item_mod(self, item);
        if let (Some(context), Some(saved)) = (self.modules.as_mut(), saved) {
            context.module_dir = saved;
            context.inline_depth -= 1;
        }
    }
}

/// Every route attribute in `text`, and the reason for each part it cannot classify. A file
/// that does not parse is refused whole.
fn routes_in(
    text: &str,
    modules: Option<ModuleContext>,
) -> (Vec<DeclaredRoute>, Vec<&'static str>) {
    let Ok(file) = syn::parse_file(text) else {
        return (Vec::new(), vec![FILE_DOES_NOT_PARSE]);
    };
    let mut aliases = Aliases::default();
    syn::visit::Visit::visit_file(&mut aliases, &file);
    let mut scan = Scan {
        route_names: ROUTE_MACROS
            .iter()
            .map(|name| ((*name).to_owned(), *name))
            .collect(),
        routes: Vec::new(),
        refused: Vec::new(),
        modules,
    };
    if !aliases.names.is_empty() {
        scan.refused.push(USE_RENAMES_ROUTE);
    }
    scan.route_names.extend(aliases.names);
    syn::visit::Visit::visit_file(&mut scan, &file);
    (scan.routes, scan.refused)
}

/// Every route declared by a topcoat route attribute anywhere under `src`. Topcoat 0.11 keeps
/// its route registry private to the router, so the list comes from the source, and any file
/// or attribute this scan cannot parse and classify fails the caller.
fn declared_routes() -> Vec<DeclaredRoute> {
    let src = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/src"))
        .canonicalize()
        .unwrap();
    let mut dirs = vec![src.clone()];
    let mut routes = Vec::new();
    let mut unclassified = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            if path.extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            let file_dir = path.parent().unwrap().to_path_buf();
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            let module_dir = if ["mod", "lib", "main"].contains(&stem.as_str()) {
                file_dir.clone()
            } else {
                file_dir.join(&stem)
            };
            let context = ModuleContext {
                src: src.clone(),
                file_dir,
                module_dir,
                inline_depth: 0,
            };
            let (found, failed) =
                routes_in(&std::fs::read_to_string(&path).unwrap(), Some(context));
            routes.extend(found);
            unclassified.extend(
                failed
                    .into_iter()
                    .map(|reason| format!("{}: {reason}", path.display())),
            );
        }
    }
    assert!(
        unclassified.is_empty(),
        "unclassified route attributes: {unclassified:#?}"
    );
    assert!(
        routes.len() >= MIN_DECLARED_ROUTES,
        "only {} routes found",
        routes.len()
    );
    routes.sort_by(|a, b| (&a.path, &a.method).cmp(&(&b.path, &b.method)));
    routes
}

fn extra_origin_routes() -> Vec<DeclaredRoute> {
    let routes: Vec<DeclaredRoute> = declared_routes()
        .into_iter()
        .filter(DeclaredRoute::mutating)
        .filter(|route| {
            EXTRA_ORIGIN_SCOPES
                .iter()
                .any(|scope| scope.covers(&route.path))
        })
        .collect();
    for scope in EXTRA_ORIGIN_SCOPES {
        assert!(
            routes.iter().any(|route| scope.covers(&route.path)),
            "{scope:?} covers no route"
        );
    }
    routes
}

fn route(method: &str, path: &str) -> DeclaredRoute {
    DeclaredRoute {
        method: method.to_owned(),
        path: path.to_owned(),
    }
}

#[test]
fn every_route_attribute_under_src_is_classified() {
    let routes = declared_routes();
    assert!(routes.contains(&route("POST", "/passkey/login/finish")));
    assert!(routes.contains(&route("POST", "/logout")));
}

/// Attribute sources and the routes or the refusal each must give.
fn route_attribute_cases() -> [(&'static str, Result<Vec<DeclaredRoute>, &'static str>); 43] {
    let passkey = || Ok(vec![route("POST", "/passkey/x")]);
    [
        (
            "#![cfg_attr(not(test), expect(dead_code, reason = \"no page\"))]",
            Ok(vec![]),
        ),
        ("# [route(POST \"/a\")]", Ok(vec![route("POST", "/a")])),
        ("#\n[route(POST \"/a\")]", Ok(vec![route("POST", "/a")])),
        ("#\t[page(\"/a\")]", Ok(vec![route("GET", "/a")])),
        ("#/* c */[route(PUT \"/a\")]", Ok(vec![route("PUT", "/a")])),
        ("#! [route(POST \"/a\")]", Ok(vec![route("POST", "/a")])),
        ("#[path = \"../x.rs\"]\nmod x;", Err(PATH_LEAVES_SRC)),
        ("#[path = \"/abs/x.rs\"]\nmod x;", Err(PATH_LEAVES_SRC)),
        ("#[path = \"a\\\\x.rs\"]\nmod x;", Err(PATH_LEAVES_SRC)),
        (
            "#[cfg_attr(all(), path = \"../x.rs\")]\nmod x;",
            Err(PATH_LEAVES_SRC),
        ),
        ("#[path = 1]\nmod x;", Err(PATH_NOT_LITERAL)),
        ("#[path = \"sib/x.rs\"]\nmod x;", Ok(vec![])),
        (
            "#[route(POST \"/a/{id}\")]",
            Ok(vec![route("POST", "/a/x")]),
        ),
        ("#[page(\"/a\")]", Ok(vec![route("GET", "/a")])),
        ("#[page(POST \"/a\")]", Ok(vec![route("POST", "/a")])),
        (
            "#[route(\n    DELETE\n    \"/passkey/x\"\n)]",
            Ok(vec![route("DELETE", "/passkey/x")]),
        ),
        (
            "#[topcoat::router::route([PUT, PATCH] \"/a\")]",
            Ok(vec![route("PUT", "/a"), route("PATCH", "/a")]),
        ),
        ("#[ route ( HEAD \"/a\" ) ]", Ok(vec![route("HEAD", "/a")])),
        ("#[route(* \"/a\")]", Err("wildcard method set")),
        ("#[route(\"/a\")]", Err("route without methods")),
        ("#[route([] \"/a\")]", Err("empty method list")),
        ("#[page]", Err("attribute without arguments")),
        ("#[page(POST)]", Err("path is not one plain string literal")),
        ("#[page(POST \"/a\" \"/b\")]", Err(ROUTE_ARGS_DO_NOT_PARSE)),
        ("#[page = \"/a\"]", Err(ROUTE_ARGS_DO_NOT_PARSE)),
        (
            "#[page(POST \"./a\")]",
            Err("path is not absolute and plain"),
        ),
        ("#[route(BREW \"/a\")]", Err("unknown method")),
        (
            "use topcoat::router::route as post_route;",
            Err(USE_RENAMES_ROUTE),
        ),
        (
            "use topcoat::{\n    router::{page as p},\n};",
            Err(USE_RENAMES_ROUTE),
        ),
        (
            "#[cfg_attr(feature = \"x\", route(POST \"/passkey/x\"))]",
            passkey(),
        ),
        (
            r#"#[cfg_attr(all(), doc = "\"", route(POST "/passkey/x"), doc = "\"")]"#,
            passkey(),
        ),
        (
            r#"#[cfg_attr(all(), doc = "\\", route(POST "/passkey/x"))]"#,
            passkey(),
        ),
        (
            r#"#[route(POST "/a\"")]"#,
            Err("path is not absolute and plain"),
        ),
        (
            r#"#[cfg_attr(all(), doc = b"\"", route(POST "/passkey/x"), doc = b"\"")]"#,
            passkey(),
        ),
        (
            r#"#[cfg_attr(all(), /* " */ route(POST "/passkey/x") /* " */)]"#,
            passkey(),
        ),
        (
            "#[cfg_attr(\n    all(),\n    route(POST \"/passkey/x\") // \"\n)]",
            passkey(),
        ),
        (
            "#[cfg_attr(all(), cfg_attr(all(), route(POST \"/passkey/x\")))]",
            passkey(),
        ),
        (
            "#[cfg_attr(all() route(POST \"/passkey/x\"))]",
            Err(CFG_ATTR_DOES_NOT_PARSE),
        ),
        ("#[post_route(POST \"/passkey/x\")]", Err(NOT_ALLOWLISTED)),
        (
            "macro_rules! m { ($attr:meta) => { #[$attr] fn f() {} } }",
            Err(ATTRIBUTE_IN_MACRO),
        ),
        ("m! { #[route(POST \"/passkey/x\")] fn g() {} }", passkey()),
        ("m! { #[test] fn g() {} }", Ok(vec![])),
        ("#[r#route(POST \"/passkey/x\")]", passkey()),
    ]
}

#[test]
fn route_attribute_forms_parse_or_refuse() {
    for (source, expected) in route_attribute_cases() {
        let (routes, failed) = routes_in(&format!("{source}\nfn f() {{}}"), None);
        match expected {
            Ok(want) => {
                assert_eq!(routes, want, "{source}");
                assert!(failed.is_empty(), "{source}: {failed:?}");
            }
            Err(reason) => {
                assert!(routes.is_empty(), "{source}");
                assert_eq!(failed, vec![reason], "{source}");
            }
        }
    }
    for source in [
        r#"#[cfg_attr(all(), /* " */ route(POST "/passkey/x") /* " */)] fn f() {}"#,
        "#[cfg_attr(\n    all(),\n    route(POST \"/passkey/x\") // \"\n)]\nfn f() {}",
    ] {
        let (routes, _) = routes_in(source, None);
        assert!(
            routes.iter().all(DeclaredRoute::mutating)
                && routes.iter().all(|found| EXTRA_ORIGIN_SCOPES
                    .iter()
                    .any(|scope| scope.covers(&found.path))),
            "{source}"
        );
    }
    let (routes, failed) = routes_in(
        "use topcoat::router::route as r;\n#[r(POST \"/passkey/x\")]\nfn f() {}",
        None,
    );
    assert_eq!(routes, vec![route("POST", "/passkey/x")]);
    assert_eq!(failed, vec![USE_RENAMES_ROUTE]);
    for source in [
        "use topcoat::router::r#route as main;\n#[main(POST \"/passkey/x\")]\nfn f() {}",
        "use x::route as r#main;\n#[main(POST \"/passkey/x\")]\nfn f() {}",
        "use x::route as main;\n#[r#main(POST \"/passkey/x\")]\nfn f() {}",
    ] {
        let (routes, failed) = routes_in(source, None);
        assert_eq!(routes, vec![route("POST", "/passkey/x")], "{source}");
        assert_eq!(failed, vec![USE_RENAMES_ROUTE], "{source}");
    }
    let (routes, failed) = routes_in("fn (", None);
    assert_eq!(routes, vec![]);
    assert_eq!(failed, vec![FILE_DOES_NOT_PARSE]);
    let (routes, failed) = routes_in(
        "// #[route(* \"/a\")]\n#[cfg_attr(test, derive(Debug))]\n#[derive(Debug)]\nuse a::b as c;",
        None,
    );
    assert!(routes.is_empty() && failed.is_empty());
}

#[test]
fn extra_origin_scopes_cover_exactly_their_paths() {
    let logout = ExtraOriginScope::Exact("/logout");
    let passkey = ExtraOriginScope::Below("/passkey");
    let cases = [
        (logout, "/logout", true),
        (logout, "/logout/x", false),
        (logout, "/logoutx", false),
        (logout, "/logout/", false),
        (passkey, "/passkey/x", true),
        (passkey, "/passkey/x/y", true),
        (passkey, "/passkey", false),
        (passkey, "/passkeyx", false),
    ];
    for (scope, path, covered) in cases {
        assert_eq!(scope.covers(path), covered, "{scope:?} {path}");
    }
    assert_eq!(EXTRA_ORIGIN_SCOPES, [passkey, logout]);
}

fn cookie_pair(reply: &Reply) -> String {
    let set = reply.cookie().unwrap();
    set.split(';').next().unwrap().to_owned()
}

#[sqlx::test]
async fn a_listed_extra_origin_logs_in_and_gets_a_session(pool: PgPool) {
    let h = Harness::start(pool, EXTRA).await;
    let mut authn = authenticator();
    assert_eq!(h.setup(&mut authn, "alice").await.status, 200);
    let before = h.sessions().await;

    let logged = h.login(&mut authn, "alice", EXTRA, EXTRA).await;
    assert_eq!(logged.status, 200, "{}", logged.body);
    assert!(logged.cookie().is_some());
    assert_eq!(h.sessions().await, before + 1);
    h.finish().await;
}

#[sqlx::test]
async fn an_unlisted_origin_variant_gets_403_and_no_session(pool: PgPool) {
    let h = Harness::start(pool, EXTRA).await;
    let mut authn = authenticator();
    assert_eq!(h.setup(&mut authn, "alice").await.status, 200);
    let before = h.sessions().await;

    for origin in HOSTILE {
        let start = h
            .post(
                "/passkey/login/start",
                &[("Origin", origin)],
                &json!({ "username": "alice" }),
            )
            .await;
        assert_eq!(start.status, 403, "{origin}: {}", start.head);
        let finish = h
            .post(
                "/passkey/login/finish",
                &[("Origin", origin)],
                &json!({ "ceremony": "x", "credential": {} }),
            )
            .await;
        assert_eq!(finish.status, 403, "{origin}: {}", finish.head);
        assert!(finish.cookie().is_none(), "{origin}");
    }
    assert_eq!(h.sessions().await, before);
    h.finish().await;
}

#[sqlx::test]
async fn webauthn_refuses_an_unlisted_client_data_origin(pool: PgPool) {
    let h = Harness::start(pool, EXTRA).await;
    let mut authn = authenticator();
    assert_eq!(h.setup(&mut authn, "alice").await.status, 200);
    let before = h.sessions().await;

    for origin in SIGNED_HOSTILE {
        let refused = h.login(&mut authn, "alice", EXTRA, origin).await;
        assert_eq!(refused.status, 400, "{origin}: {}", refused.body);
        assert!(refused.cookie().is_none(), "{origin}");
    }
    assert_eq!(h.sessions().await, before);
    h.finish().await;
}

#[sqlx::test]
async fn a_listed_extra_origin_gets_403_on_a_non_passkey_post(pool: PgPool) {
    let h = Harness::start(pool, EXTRA).await;
    let mut authn = authenticator();
    let cookie = cookie_pair(&h.setup(&mut authn, "alice").await);
    let csrf = h.csrf().await;
    let session = [
        ("Cookie", cookie.as_str()),
        ("X-CSRF-Token", csrf.as_str()),
        ("Origin", EXTRA),
    ];
    for path in ["/account/passkeys/delete", "/account/device-code"] {
        let reply = h.post(path, &session, &json!({})).await;
        assert_eq!(reply.status, 403, "{path}: {}", reply.head);
    }
    assert_eq!(h.sessions().await, 1);

    let body = format!("csrf={csrf}");
    let logout = h
        .send(
            "POST",
            "/logout",
            &[("Cookie", &cookie), FORM, ("Origin", EXTRA)],
            body.as_bytes(),
        )
        .await;
    assert_eq!(logout.status, 303, "{}", logout.head);
    assert_eq!(h.sessions().await, 0);
    h.finish().await;
}

#[sqlx::test]
async fn well_known_webauthn_is_404_without_extra_origins(pool: PgPool) {
    let h = Harness::start(pool, "").await;
    let reply = h.send("GET", "/.well-known/webauthn", &[], b"").await;
    assert_eq!(reply.status, 404, "{}", reply.head);
    h.finish().await;
}

#[sqlx::test]
async fn well_known_webauthn_lists_exactly_the_extra_origins(pool: PgPool) {
    let h = Harness::start(pool, &format!("{EXTRA},{SECOND}")).await;
    let reply = h.send("GET", "/.well-known/webauthn", &[], b"").await;
    assert_eq!(reply.status, 200, "{}", reply.head);
    assert_eq!(reply.header("content-type"), ["application/json"]);
    assert_eq!(reply.header("cache-control"), ["public, max-age=300"]);
    assert_eq!(
        reply.body,
        r#"{"origins":["https://poc.example.com","https://poc-kit.example.com"]}"#
    );
    h.finish().await;
}

#[sqlx::test]
async fn a_hostile_origin_gets_403_on_every_route_in_an_extra_origin_scope(pool: PgPool) {
    let h = Harness::start(pool, EXTRA).await;
    let mut authn = authenticator();
    let cookie = cookie_pair(&h.setup(&mut authn, "alice").await);
    let csrf = h.csrf().await;
    let before = h.sessions().await;
    let routes = extra_origin_routes();
    for required in ["/passkey/setup/start", "/passkey/login/finish", "/logout"] {
        assert!(routes.contains(&route("POST", required)), "{required}");
    }
    let body = json!({ "username": "alice", "csrf": csrf }).to_string();

    for declared in &routes {
        for origin in std::iter::once(EVIL).chain(HOSTILE) {
            let reply = h
                .send(
                    &declared.method,
                    &declared.path,
                    &[
                        ("Content-Type", "application/json"),
                        ("Cookie", cookie.as_str()),
                        ("X-CSRF-Token", csrf.as_str()),
                        ("Origin", origin),
                    ],
                    body.as_bytes(),
                )
                .await;
            assert_eq!(reply.status, 403, "{declared:?} {origin}: {}", reply.head);
            assert!(reply.cookie().is_none(), "{declared:?} {origin}");
        }
    }
    assert_eq!(h.sessions().await, before);
    h.finish().await;
}

#[sqlx::test]
async fn a_hostile_origin_gets_403_on_the_enroll_and_add_routes(pool: PgPool) {
    let h = Harness::start(pool, EXTRA).await;
    let mut authn = authenticator();
    let cookie = cookie_pair(&h.setup(&mut authn, "alice").await);
    let csrf = h.csrf().await;
    let routes = declared_routes();
    for path in ENROLL_AND_ADD {
        assert!(routes.contains(&route("POST", path)), "{path}");
        let reply = h
            .post(
                path,
                &[
                    ("Cookie", cookie.as_str()),
                    ("X-CSRF-Token", csrf.as_str()),
                    ("Origin", EVIL),
                ],
                &json!({ "code": "x" }),
            )
            .await;
        assert_eq!(reply.status, 403, "{path}: {}", reply.head);
    }
    h.finish().await;
}
