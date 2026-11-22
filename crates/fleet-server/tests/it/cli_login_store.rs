//! CLI sign-in store (ADR-0097, ADR-0098) on real Postgres: both flows, every refusal and the
//! token expiry. They need a Postgres superuser URL in `DATABASE_URL`. Time comes from a
//! `ManualClock` started at the real now, so the table checks on `created_at` hold.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code asserts by panicking"
)]

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use fleet_server::cred::admin::{AdminCommand, run};
use fleet_server::cred::cli_login::{
    AuthCode, Challenge, CliLabel, CliLoginError, CliLogins, ClientKey, Decided, Decision, Handle,
    Limits, LoginState, PollOutcome, PollSecret, Port, SignInCode, Verifier,
};
use fleet_server::cred::clock::ManualClock;
use fleet_server::cred::users::{UserError, Users};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";

struct Rig {
    pool: PgPool,
    clock: Arc<ManualClock>,
}

impl Rig {
    fn new(pool: PgPool) -> Self {
        Self {
            pool,
            clock: Arc::new(ManualClock::new(SystemTime::now())),
        }
    }

    fn store(&self) -> CliLogins {
        self.with(Limits::default())
    }

    fn with(&self, limits: Limits) -> CliLogins {
        CliLogins::with_limits(self.pool.clone(), self.clock.clone(), limits)
    }

    fn users(&self) -> Users {
        Users::with_clock(self.pool.clone(), self.clock.clone())
    }

    async fn user(&self, name: &str) -> i64 {
        run(&self.pool, &AdminCommand::CreateUser(name.into()), "op")
            .await
            .unwrap()
            .user_id
    }

    async fn audit(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT action FROM cli_login_audit ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.pool).await.unwrap()
    }
}

fn challenge() -> Challenge {
    Challenge::new(&URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER.as_bytes()))).unwrap()
}

fn state() -> LoginState {
    LoginState::new("st_ate-1").unwrap()
}

fn port() -> Port {
    Port::new(40_000).unwrap()
}

fn label() -> CliLabel {
    CliLabel::sanitize("laptop")
}

fn key(n: u8) -> ClientKey {
    ClientKey::new(Some(std::net::IpAddr::from([10, 0, 0, n])))
}

fn poll_secret(s: &fleet_core::credential::Secret) -> PollSecret {
    PollSecret::new(std::str::from_utf8(s.expose()).unwrap()).unwrap()
}

fn handle(s: &fleet_core::credential::Secret) -> Handle {
    Handle::new(std::str::from_utf8(s.expose()).unwrap()).unwrap()
}

async fn approved_loopback(rig: &Rig, store: &CliLogins, user: i64, ip: u8) -> AuthCode {
    let started = store
        .start_loopback(&challenge(), &state(), port(), &label(), &key(ip))
        .await
        .unwrap();
    match store
        .decide(user, &handle(&started.handle), Decision::Approve)
        .await
        .unwrap()
    {
        Decided::ApprovedLoopback { auth_code, .. } => {
            let _ = rig;
            AuthCode::new(std::str::from_utf8(auth_code.expose()).unwrap()).unwrap()
        }
        other => panic!("{other:?}"),
    }
}

async fn approved_device(store: &CliLogins, user: i64, ip: u8) -> PollSecret {
    let started = store.start_device(&label(), &key(ip)).await.unwrap();
    let h = store.claim_code(user, &started.sign_in_code).await.unwrap();
    store
        .decide(user, &handle(&h), Decision::Approve)
        .await
        .unwrap();
    poll_secret(&started.poll_secret)
}

fn verifier() -> Verifier {
    Verifier::new(VERIFIER).unwrap()
}

#[sqlx::test]
async fn device_flow_mints_one_cli_token_and_stores_no_plaintext(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    let alice = rig.user("alice").await;
    let started = store.start_device(&label(), &key(1)).await.unwrap();
    assert_eq!(started.sign_in_code.display().len(), 9);
    let h = store
        .claim_code(alice, &started.sign_in_code)
        .await
        .unwrap();
    let seen = store.describe(alice, &handle(&h)).await.unwrap().unwrap();
    assert_eq!((seen.loopback, seen.label.as_str()), (false, "laptop"));
    store
        .decide(alice, &handle(&h), Decision::Approve)
        .await
        .unwrap();
    let PollOutcome::Approved(token) = store
        .poll(&poll_secret(&started.poll_secret))
        .await
        .unwrap()
    else {
        panic!("not approved");
    };
    let plain = std::str::from_utf8(token.token.expose())
        .unwrap()
        .to_owned();
    assert!(plain.starts_with("flt_"));
    let owner = rig
        .users()
        .resolve_token(plain.as_bytes())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owner.user_id, alice);
    let row: (String, String, bool, Vec<u8>) = sqlx::query_as(
        "SELECT origin, label, expires_at - created_at = interval '90 days', hash FROM api_tokens WHERE id = $1",
    )
    .bind(token.id)
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!(row.0, "cli_login");
    assert!(row.1.starts_with("fleet cli laptop "), "{}", row.1);
    assert!(row.2);
    assert_ne!(row.3, plain.as_bytes());
    let stored: i64 = rig
        .count("SELECT count(*) FROM cli_login_request WHERE position('flt_' in encode(poll_hash, 'escape')) > 0")
        .await;
    assert_eq!(stored, 0);
    assert_eq!(rig.audit().await, ["started", "approved", "redeemed"]);
}

#[sqlx::test]
async fn loopback_flow_mints_one_cli_token(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    let alice = rig.user("alice").await;
    let code = approved_loopback(&rig, &store, alice, 1).await;
    let token = store.exchange(&code, &verifier()).await.unwrap();
    let owner = rig
        .users()
        .resolve_token(token.token.expose())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owner.user_id, alice);
    assert_eq!(rig.audit().await, ["started", "approved", "redeemed"]);
}

#[sqlx::test]
async fn expired_requests_and_codes_are_invalid(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    let alice = rig.user("alice").await;
    let approved_poll = approved_device(&store, alice, 1).await;
    let approved_code = approved_loopback(&rig, &store, alice, 2).await;
    let unclaimed = store.start_device(&label(), &key(3)).await.unwrap();
    let pending = store
        .start_loopback(&challenge(), &state(), port(), &label(), &key(4))
        .await
        .unwrap();
    let audit_before = rig.audit().await;
    rig.clock.advance(Duration::from_mins(11));
    assert!(matches!(
        store.exchange(&approved_code, &verifier()).await,
        Err(CliLoginError::Invalid)
    ));
    assert!(matches!(
        store.poll(&approved_poll).await.unwrap(),
        PollOutcome::Invalid
    ));
    assert!(matches!(
        store.claim_code(alice, &unclaimed.sign_in_code).await,
        Err(CliLoginError::Invalid)
    ));
    assert!(matches!(
        store
            .decide(alice, &handle(&pending.handle), Decision::Approve)
            .await,
        Err(CliLoginError::Invalid)
    ));
    assert!(
        store
            .describe(alice, &handle(&pending.handle))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(rig.audit().await, audit_before);
    assert_eq!(
        rig.count("SELECT count(*) FROM cli_login_code_failure")
            .await,
        1
    );
    assert_eq!(
        rig.count("SELECT count(*) FROM api_tokens WHERE origin = 'cli_login'")
            .await,
        0
    );
    assert_eq!(
        rig.count("SELECT count(*) FROM cli_login_request WHERE status = 'approved'")
            .await,
        2
    );
    assert_eq!(
        rig.count("SELECT count(*) FROM cli_login_request WHERE status = 'pending'")
            .await,
        2
    );
    assert_eq!(
        rig.count("SELECT count(*) FROM cli_login_request WHERE claimed_by IS NOT NULL")
            .await,
        1
    );
    let fresh = store.start_device(&label(), &key(5)).await.unwrap();
    assert!(store.claim_code(alice, &fresh.sign_in_code).await.is_ok());
    assert_eq!(
        rig.count("SELECT count(*) FROM cli_login_request WHERE claimed_by IS NOT NULL")
            .await,
        2
    );
}

#[sqlx::test]
async fn a_redeemed_request_cannot_be_redeemed_again(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    let alice = rig.user("alice").await;
    let code = approved_loopback(&rig, &store, alice, 1).await;
    store.exchange(&code, &verifier()).await.unwrap();
    assert!(matches!(
        store.exchange(&code, &verifier()).await,
        Err(CliLoginError::Invalid)
    ));
    let device = approved_device(&store, alice, 2).await;
    assert!(matches!(
        store.poll(&device).await.unwrap(),
        PollOutcome::Approved(_)
    ));
    rig.clock.advance(Duration::from_secs(30));
    assert!(matches!(
        store.poll(&device).await.unwrap(),
        PollOutcome::Invalid
    ));
    assert_eq!(
        rig.count("SELECT count(*) FROM api_tokens WHERE origin = 'cli_login'")
            .await,
        2
    );
}

#[sqlx::test]
async fn a_wrong_verifier_burns_the_request_and_mints_nothing(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    let alice = rig.user("alice").await;
    let code = approved_loopback(&rig, &store, alice, 1).await;
    let wrong = Verifier::new(&"a".repeat(43)).unwrap();
    assert!(matches!(
        store.exchange(&code, &wrong).await,
        Err(CliLoginError::Invalid)
    ));
    assert!(matches!(
        store.exchange(&code, &verifier()).await,
        Err(CliLoginError::Invalid)
    ));
    assert_eq!(
        rig.count("SELECT count(*) FROM api_tokens WHERE origin = 'cli_login'")
            .await,
        0
    );
    assert!(rig.audit().await.contains(&"bad_verifier".to_owned()));
}

#[sqlx::test]
async fn the_token_caps_refuse_and_leave_the_request_approved(pool: PgPool) {
    let rig = Rig::new(pool);
    let alice = rig.user("alice").await;
    let cli_cap = rig.with(Limits {
        cli_tokens_per_user: 1,
        ..Limits::default()
    });
    let first = approved_loopback(&rig, &cli_cap, alice, 1).await;
    cli_cap.exchange(&first, &verifier()).await.unwrap();
    let second = approved_loopback(&rig, &cli_cap, alice, 2).await;
    assert!(matches!(
        cli_cap.exchange(&second, &verifier()).await,
        Err(CliLoginError::TooManyTokens)
    ));
    assert_eq!(
        rig.count("SELECT count(*) FROM api_tokens WHERE origin = 'cli_login'")
            .await,
        1
    );
    assert_eq!(
        rig.count("SELECT count(*) FROM cli_login_request WHERE status = 'approved'")
            .await,
        1
    );
    assert!(rig.audit().await.contains(&"refused_cap".to_owned()));
    let total_cap = rig.with(Limits {
        api_tokens_per_user: 1,
        ..Limits::default()
    });
    assert!(matches!(
        total_cap.exchange(&second, &verifier()).await,
        Err(CliLoginError::TooManyTokens)
    ));
    let revoked: i64 = sqlx::query_scalar("SELECT id FROM api_tokens WHERE origin = 'cli_login'")
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    cli_cap.revoke_own(alice, revoked).await.unwrap();
    cli_cap.exchange(&second, &verifier()).await.unwrap();
}

#[sqlx::test]
async fn starts_are_limited_per_client_and_logged_once_per_window(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.with(Limits {
        starts_per_ip: 2,
        open_per_ip: 50,
        ..Limits::default()
    });
    for _ in 0..2 {
        store.start_device(&label(), &key(1)).await.unwrap();
    }
    for _ in 0..3 {
        assert!(matches!(
            store.start_device(&label(), &key(1)).await,
            Err(CliLoginError::RateLimited)
        ));
    }
    store.start_device(&label(), &key(2)).await.unwrap();
    let logged = rig
        .audit()
        .await
        .iter()
        .filter(|a| *a == "refused_rate")
        .count();
    assert_eq!(logged, 1);
    rig.clock.advance(Duration::from_mins(15));
    store.start_device(&label(), &key(1)).await.unwrap();
    let v6a = ClientKey::new(Some("2001:db8:1:2:3::1".parse().unwrap()));
    let v6b = ClientKey::new(Some("2001:db8:1:2:ffff::9".parse().unwrap()));
    assert_eq!(v6a, v6b);
    assert_eq!(ClientKey::new(None).as_str(), "unknown");
}

#[sqlx::test]
async fn the_global_pending_cap_refuses_and_the_oldest_of_one_client_is_replaced(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.with(Limits {
        pending_global: 2,
        open_per_ip: 1,
        ..Limits::default()
    });
    let first = store.start_device(&label(), &key(1)).await.unwrap();
    let replaced = store.start_device(&label(), &key(1)).await.unwrap();
    assert!(matches!(
        store.poll(&poll_secret(&first.poll_secret)).await.unwrap(),
        PollOutcome::Invalid
    ));
    assert!(matches!(
        store
            .poll(&poll_secret(&replaced.poll_secret))
            .await
            .unwrap(),
        PollOutcome::Pending
    ));
    store.start_device(&label(), &key(2)).await.unwrap();
    assert!(matches!(
        store.start_device(&label(), &key(3)).await,
        Err(CliLoginError::Unavailable)
    ));
}

#[sqlx::test]
async fn early_polls_slow_down_up_to_the_cap(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    let started = store.start_device(&label(), &key(1)).await.unwrap();
    let secret = poll_secret(&started.poll_secret);
    assert!(matches!(
        store.poll(&secret).await.unwrap(),
        PollOutcome::Pending
    ));
    let mut interval = 5;
    for _ in 0..14 {
        interval = (interval + 5).min(60);
        match store.poll(&secret).await.unwrap() {
            PollOutcome::SlowDown { interval_secs } => assert_eq!(interval_secs, interval),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(interval, 60);
    rig.clock.advance(Duration::from_secs(59));
    assert!(matches!(
        store.poll(&secret).await.unwrap(),
        PollOutcome::SlowDown { .. }
    ));
    rig.clock.advance(Duration::from_secs(60));
    assert!(matches!(
        store.poll(&secret).await.unwrap(),
        PollOutcome::Pending
    ));
}

#[sqlx::test]
async fn wrong_codes_lock_the_user_out_and_a_right_code_is_not_counted(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.with(Limits {
        code_failures_per_user: 2,
        code_failures_global: 3,
        ..Limits::default()
    });
    let alice = rig.user("alice").await;
    let bob = rig.user("bob").await;
    let started = store.start_device(&label(), &key(1)).await.unwrap();
    let wrong = SignInCode::parse("BCDF-GHJK").unwrap();
    for _ in 0..2 {
        assert!(matches!(
            store.claim_code(alice, &wrong).await,
            Err(CliLoginError::Invalid)
        ));
    }
    assert!(matches!(
        store.claim_code(alice, &started.sign_in_code).await,
        Err(CliLoginError::TooManyAttempts)
    ));
    store.claim_code(bob, &started.sign_in_code).await.unwrap();
    store.claim_code(bob, &started.sign_in_code).await.unwrap();
    assert!(matches!(
        store.claim_code(bob, &wrong).await,
        Err(CliLoginError::Invalid)
    ));
    assert!(matches!(
        store.claim_code(bob, &started.sign_in_code).await,
        Err(CliLoginError::TooManyAttempts)
    ));
    rig.clock.advance(Duration::from_mins(15));
    store
        .claim_code(alice, &started.sign_in_code)
        .await
        .unwrap_err();
}

#[sqlx::test]
async fn a_claimed_device_request_belongs_to_the_claimer(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    let alice = rig.user("alice").await;
    let mallory = rig.user("mallory").await;
    let started = store.start_device(&label(), &key(1)).await.unwrap();
    let h = store
        .claim_code(alice, &started.sign_in_code)
        .await
        .unwrap();
    assert!(
        store
            .describe(mallory, &handle(&h))
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        store.decide(mallory, &handle(&h), Decision::Approve).await,
        Err(CliLoginError::Invalid)
    ));
    assert!(matches!(
        store.claim_code(mallory, &started.sign_in_code).await,
        Err(CliLoginError::Invalid)
    ));
    store
        .decide(alice, &handle(&h), Decision::Deny)
        .await
        .unwrap();
    assert!(matches!(
        store
            .poll(&poll_secret(&started.poll_secret))
            .await
            .unwrap(),
        PollOutcome::Denied
    ));
    assert!(matches!(
        store.claim_code(alice, &started.sign_in_code).await,
        Err(CliLoginError::Invalid)
    ));
}

#[sqlx::test]
async fn concurrent_redeems_mint_one_token(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    let alice = rig.user("alice").await;
    let code = approved_loopback(&rig, &store, alice, 1).await;
    let proof = verifier();
    let (a, b) = tokio::join!(store.exchange(&code, &proof), store.exchange(&code, &proof));
    assert_eq!(u8::from(a.is_ok()) + u8::from(b.is_ok()), 1);
    let device = approved_device(&store, alice, 2).await;
    let (c, d) = tokio::join!(store.poll(&device), store.poll(&device));
    let minted = [c.unwrap(), d.unwrap()]
        .iter()
        .filter(|o| matches!(o, PollOutcome::Approved(_)))
        .count();
    assert_eq!(minted, 1);
    assert_eq!(
        rig.count("SELECT count(*) FROM api_tokens WHERE origin = 'cli_login'")
            .await,
        2
    );
}

#[sqlx::test]
async fn cli_tokens_expire_and_web_tokens_never_do(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    let alice = rig.user("alice").await;
    let web = rig.users().create_api_token(alice, "web").await.unwrap();
    let code = approved_loopback(&rig, &store, alice, 1).await;
    let cli = store.exchange(&code, &verifier()).await.unwrap();
    let users = rig.users();
    rig.clock.advance(Duration::from_hours(89 * 24));
    assert!(
        users
            .resolve_token(cli.token.expose())
            .await
            .unwrap()
            .is_some()
    );
    rig.clock.advance(Duration::from_hours(2 * 24));
    assert!(
        users
            .resolve_token(cli.token.expose())
            .await
            .unwrap()
            .is_none()
    );
    rig.clock.advance(Duration::from_hours(100 * 365 * 24));
    assert!(
        users
            .resolve_token(web.token.expose())
            .await
            .unwrap()
            .is_some()
    );
}

#[sqlx::test]
async fn revoke_own_takes_only_the_callers_cli_tokens(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    let alice = rig.user("alice").await;
    let mallory = rig.user("mallory").await;
    let web = rig.users().create_api_token(alice, "web").await.unwrap();
    let code = approved_loopback(&rig, &store, alice, 1).await;
    let cli = store.exchange(&code, &verifier()).await.unwrap();
    for (user, id) in [(alice, web.id), (mallory, cli.id), (alice, i64::MAX)] {
        assert!(matches!(
            store.revoke_own(user, id).await,
            Err(UserError::NotFound)
        ));
    }
    store.revoke_own(alice, cli.id).await.unwrap();
    assert!(
        rig.users()
            .resolve_token(cli.token.expose())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        rig.users()
            .resolve_token(web.token.expose())
            .await
            .unwrap()
            .is_some()
    );
}

#[sqlx::test]
async fn a_passkey_reset_revokes_cli_tokens(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    let alice = rig.user("alice").await;
    let code = approved_loopback(&rig, &store, alice, 1).await;
    let cli = store.exchange(&code, &verifier()).await.unwrap();
    run(
        &rig.pool,
        &AdminCommand::ResetPasskeys("alice".into()),
        "op",
    )
    .await
    .unwrap();
    assert!(
        rig.users()
            .resolve_token(cli.token.expose())
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test]
async fn the_reaper_deletes_ended_requests_and_keeps_the_audit(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    store.start_device(&label(), &key(1)).await.unwrap();
    rig.clock
        .advance(Duration::from_mins(10) + Duration::from_secs(3590));
    assert_eq!(store.reap().await.unwrap(), 0);
    store.start_device(&label(), &key(2)).await.unwrap();
    rig.clock.advance(Duration::from_secs(20));
    assert_eq!(store.reap().await.unwrap(), 1);
    assert_eq!(rig.count("SELECT count(*) FROM cli_login_request").await, 1);
    assert_eq!(rig.count("SELECT count(*) FROM cli_login_audit").await, 2);
}

#[sqlx::test]
async fn the_audit_table_is_insert_only(pool: PgPool) {
    let rig = Rig::new(pool);
    rig.store().start_device(&label(), &key(1)).await.unwrap();
    let update = sqlx::query("UPDATE cli_login_audit SET ip = 'x'")
        .execute(&rig.pool)
        .await;
    let delete = sqlx::query("DELETE FROM cli_login_audit")
        .execute(&rig.pool)
        .await;
    assert!(update.is_err() && delete.is_err());
}

#[sqlx::test]
async fn a_hostile_label_is_stored_empty_and_never_named_in_the_token(pool: PgPool) {
    let rig = Rig::new(pool);
    let store = rig.store();
    let alice = rig.user("alice").await;
    let hostile = CliLabel::sanitize("evil\r\n<script>\u{202e}");
    let started = store
        .start_loopback(&challenge(), &state(), port(), &hostile, &key(1))
        .await
        .unwrap();
    let Decided::ApprovedLoopback { auth_code, .. } = store
        .decide(alice, &handle(&started.handle), Decision::Approve)
        .await
        .unwrap()
    else {
        panic!("not loopback");
    };
    let code = AuthCode::new(std::str::from_utf8(auth_code.expose()).unwrap()).unwrap();
    let token = store.exchange(&code, &verifier()).await.unwrap();
    let name: String = sqlx::query_scalar("SELECT label FROM api_tokens WHERE id = $1")
        .bind(token.id)
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    assert!(
        name.starts_with("fleet cli 20") && !name.contains("evil"),
        "{name}"
    );
}

fn hostile_with(extra: &[String]) -> Vec<String> {
    let mut all: Vec<String> = [
        "",
        " ",
        "a\r\nb",
        "a\nb",
        "a\rb",
        "\u{85}",
        "\u{2028}",
        "a@b",
        "a\\b",
        "[::1]",
        "a b",
        "caf\u{e9}",
        "\u{ff21}",
        "%41",
        "javascript:x",
        "\0",
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    all.extend_from_slice(extra);
    all
}

#[test]
fn hostile_input_is_refused_by_every_parser() {
    let b43 = "A".repeat(43);
    for bad in hostile_with(&["A".repeat(44), "A".repeat(42)]) {
        assert!(Challenge::new(&bad).is_err(), "challenge {bad:?}");
        assert!(Handle::new(&bad).is_err(), "handle {bad:?}");
        assert!(PollSecret::new(&bad).is_err(), "poll {bad:?}");
        assert!(AuthCode::new(&bad).is_err(), "auth {bad:?}");
    }
    for bad in hostile_with(&["A".repeat(129)]) {
        assert!(LoginState::new(&bad).is_err(), "state {bad:?}");
    }
    for bad in hostile_with(&["A".repeat(42), "A".repeat(129), format!("{b43}=")]) {
        assert!(Verifier::new(&bad).is_err(), "verifier {bad:?}");
    }
    let codes = [
        "ABCDEFGH".to_owned(),
        "BCDFGHJ".to_owned(),
        "BCDFGHJKL".to_owned(),
        "BCDF-GHJK-L".to_owned(),
        "BCDFGHJA".to_owned(),
        "BCDF\u{212a}HJK".to_owned(),
        "B".repeat(65),
        format!("{}BCDFGHJK", " ".repeat(70)),
    ];
    for bad in hostile_with(&codes) {
        assert!(SignInCode::parse(&bad).is_err(), "code {bad:?}");
    }
    for bad in [0, 1, 1023, 65_536, u32::MAX] {
        assert!(Port::new(bad).is_err(), "port {bad}");
    }
    for bad in [
        "a\r\nb",
        "\u{85}",
        "\u{2028}",
        "a\u{202e}b",
        "\u{1f600}",
        " pad",
        "pad ",
        "a\0b",
    ] {
        assert_eq!(CliLabel::sanitize(bad).as_str(), "", "label {bad:?}");
    }
    assert_eq!(CliLabel::sanitize(&"h".repeat(41)).as_str(), "");
    assert_eq!(CliLabel::sanitize(&"h".repeat(40)).as_str().len(), 40);
    assert_eq!(CliLabel::sanitize("my laptop-1").as_str(), "my laptop-1");
    assert_eq!(
        SignInCode::parse(" bcdf-ghjk ").unwrap().display(),
        "BCDF-GHJK"
    );
    assert_eq!(Port::new(1024).unwrap().get(), 1024);
    assert_eq!(Port::new(65_535).unwrap().get(), 65_535);
    assert!(Challenge::new(&b43).is_ok() && LoginState::new(&"a".repeat(128)).is_ok());
    assert!(Verifier::new(&"a~._-".repeat(25)).is_ok());
    assert_eq!(
        format!("{:?}", Verifier::new(&b43).unwrap()),
        "Verifier([REDACTED])"
    );
}
