//! `fleet ask list|show|answer` against one in-process server on Postgres (ADR-0101, ADR-0104).
//!
//! The tests need a Postgres superuser URL in `DATABASE_URL` and live in their own binary
//! because they bind a socket.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code asserts by panicking"
)]

use std::net::SocketAddr;
use std::time::Duration;

use clap::Parser;
use fleet_cli::ask::STALE;
use fleet_cli::{Cli, CliError, run};
use fleet_core::BoxName;
use fleet_proto::v1::fleet_ask_worker_server::FleetAskWorker;
use fleet_proto::v1::{SubmitAskRequest, SubmitJobRequest};
use fleet_server::auth::{BearerAuth, BoxCaller};
use fleet_server::config::Token;
use fleet_server::cred::Users;
use fleet_server::service::{FleetService, UpdateRelay, serve_with_environments};
use fleet_server::store::Store;
use fleet_server::web::{Web, WebAuth};
use sqlx::PgPool;
use tokio::net::TcpListener;
use tonic::Request;
use tonic::transport::server::TcpIncoming;

const WAIT: Duration = Duration::from_secs(30);
const ORIGIN: &str = "https://fleet.example.com";
const BOX_TOKEN: &str = "box-token-0123456789abcdef0123456789";
const CLIENT_TOKEN: &str = "client-token-0123456789abcdef012345";
const DECISION: &str = r#"{"kind":"decision","key":"d1","question":"Which store?","options":[{"key":"pg","label":"Postgres"},{"key":"sqlite","label":"SQLite"}],"default_key":"pg"}"#;
const NEEDS_USER_TOKEN: &str = "a per-user API token is required for asks";

struct Rig {
    addr: SocketAddr,
    service: FleetService,
    pool: PgPool,
}

struct Person {
    id: i64,
    token: String,
}

fn box_name() -> String {
    format!("box-{}", 1)
}

impl Rig {
    async fn start(pool: PgPool) -> Self {
        let store = Store::new(pool.clone());
        store.migrate().await.unwrap();
        let users = Users::new(pool.clone());
        let auth = WebAuth::new(pool.clone(), users.clone(), ORIGIN, Some("example.com")).unwrap();
        let web = Web::with_environments(auth, None, None, store.clone());
        let bearer = BearerAuth::new(
            &Token::new(BOX_TOKEN.to_owned()).unwrap(),
            Some(&Token::new(CLIENT_TOKEN.to_owned()).unwrap()),
        )
        .with_users(users);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = store.clone();
        tokio::spawn(async move {
            serve_with_environments(
                &served,
                &bearer,
                web,
                None,
                None,
                UpdateRelay::default(),
                TcpIncoming::from(listener),
                std::future::pending::<()>(),
            )
            .await
        });
        Self {
            addr,
            service: FleetService::new(store),
            pool,
        }
    }

    async fn person(&self, name: &str) -> Person {
        let id: i64 = sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
            .bind(name)
            .fetch_one(&self.pool)
            .await
            .unwrap();
        let token = Users::new(self.pool.clone())
            .create_api_token(id, "t")
            .await
            .unwrap();
        Person {
            id,
            token: String::from_utf8(token.token.expose().to_vec()).unwrap(),
        }
    }

    async fn seed(&self, owner: &Person) -> String {
        let store = Store::new(self.pool.clone());
        let job = store
            .submit_job_for(
                Some(owner.id),
                &SubmitJobRequest {
                    idempotency_key: "a".to_owned(),
                    prompt: "p".to_owned(),
                    repo: "https://example.com/o/r.git".to_owned(),
                    base_ref: "main".to_owned(),
                    open_pr: false,
                    agent: String::new(),
                    profile: String::new(),
                    environment: String::new(),
                    platform_off: false,
                    claude_login: String::new(),
                },
            )
            .await
            .unwrap()
            .job_id;
        store
            .claim_job_for(&BoxName::new(&box_name()).unwrap(), Some(owner.id))
            .await
            .unwrap()
            .unwrap();
        let mut request = Request::new(SubmitAskRequest {
            job_id: job,
            attempt: 1,
            r#box: box_name(),
            idempotency_key: "k1".to_owned(),
            ask_id: None,
            spec_json: DECISION.to_owned(),
        });
        request.extensions_mut().insert(BoxCaller {
            token_id: 1,
            user_id: owner.id,
            box_name: box_name(),
        });
        self.service
            .submit_ask(request)
            .await
            .unwrap()
            .into_inner()
            .ask_id
    }

    async fn cli(&self, token: &str, args: &[&str]) -> (Result<(), CliError>, String) {
        let url = format!("http://{}", self.addr);
        let mut full = vec!["fleet", "--server", url.as_str()];
        full.extend_from_slice(args);
        let parsed = Cli::try_parse_from(full).unwrap();
        let token = token.to_owned();
        let mut out = Vec::new();
        let mut input: &[u8] = b"";
        let result = tokio::time::timeout(
            WAIT,
            run(
                parsed,
                move |name| (name == "FLEET_CLIENT_TOKEN").then(|| token.clone()),
                &mut input,
                &mut out,
            ),
        )
        .await
        .unwrap();
        (result, String::from_utf8_lossy(&out).into_owned())
    }
}

fn refused(result: &Result<(), CliError>) -> &'static str {
    match result {
        Err(CliError::Refused(text)) => text,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[sqlx::test]
async fn a_user_lists_shows_and_answers_an_ask(pool: PgPool) {
    let rig = Rig::start(pool).await;
    let alice = rig.person("alice").await;
    let id = rig.seed(&alice).await;

    let (result, out) = rig.cli(&alice.token, &["ask", "list"]).await;
    result.unwrap();
    assert!(
        out.contains(&id) && out.contains("decision\topen\t1"),
        "{out}"
    );

    let (result, out) = rig.cli(&alice.token, &["ask", "list", "--json"]).await;
    result.unwrap();
    assert!(out.contains(&format!("\"id\":\"{id}\"")), "{out}");

    let (result, out) = rig.cli(&alice.token, &["ask", "show", &id]).await;
    result.unwrap();
    assert!(out.starts_with("from job "), "{out}");
    assert!(out.contains("question: Which store?"), "{out}");

    let (result, out) = rig
        .cli(&alice.token, &["ask", "answer", &id, "--pick", "pg"])
        .await;
    result.unwrap();
    assert_eq!(out, format!("{id}\tanswered\n"));

    let (result, out) = rig
        .cli(&alice.token, &["ask", "list", "--state", "answered"])
        .await;
    result.unwrap();
    assert!(out.contains("answered"), "{out}");
}

#[sqlx::test]
async fn an_answer_to_a_version_that_is_gone_is_stale(pool: PgPool) {
    let rig = Rig::start(pool).await;
    let alice = rig.person("alice").await;
    let id = rig.seed(&alice).await;
    let (result, _) = rig
        .cli(&alice.token, &["ask", "answer", &id, "--pick", "pg"])
        .await;
    result.unwrap();
    let (result, _) = rig
        .cli(
            &alice.token,
            &["ask", "answer", &id, "--pick", "sqlite", "--version", "1"],
        )
        .await;
    assert_eq!(refused(&result), STALE);
    let (result, _) = rig
        .cli(
            &alice.token,
            &["ask", "answer", &id, "--pick", "sqlite", "--version", "7"],
        )
        .await;
    assert_eq!(refused(&result), STALE);
}

#[sqlx::test]
async fn the_shared_client_token_is_refused(pool: PgPool) {
    let rig = Rig::start(pool).await;
    let (result, out) = rig.cli(CLIENT_TOKEN, &["ask", "list"]).await;
    assert_eq!(refused(&result), NEEDS_USER_TOKEN);
    assert_eq!(out, "");
}

#[sqlx::test]
async fn another_users_ask_is_not_found(pool: PgPool) {
    let rig = Rig::start(pool).await;
    let alice = rig.person("alice").await;
    let bob = rig.person("bob").await;
    let id = rig.seed(&alice).await;
    let (result, _) = rig.cli(&bob.token, &["ask", "show", &id]).await;
    assert_eq!(refused(&result), "you have no such ask");
    let (result, _) = rig
        .cli(&bob.token, &["ask", "answer", &id, "--pick", "pg"])
        .await;
    assert_eq!(refused(&result), "you have no such ask");
}

#[sqlx::test]
async fn expired_is_never_sent(pool: PgPool) {
    let rig = Rig::start(pool).await;
    let alice = rig.person("alice").await;
    let id = rig.seed(&alice).await;
    let (result, _) = rig
        .cli(&alice.token, &["ask", "answer", &id, "--pick", "expired"])
        .await;
    assert_eq!(
        refused(&result),
        "that answer names a key the ask does not have"
    );
    let (result, out) = rig.cli(&alice.token, &["ask", "list"]).await;
    result.unwrap();
    assert!(out.contains("decision\topen\t1"), "{out}");
    let (result, _) = rig
        .cli(&alice.token, &["ask", "answer", &id, "--approve"])
        .await;
    assert_eq!(
        refused(&result),
        "that answer does not fit this kind of ask"
    );
}
