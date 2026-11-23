//! The per-login Job cap (ADR-0116): the claim gate, the backoff after a limit hit, `SetLoginCap`
//! and the default login ranking. The tests need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_core::{
    BoxName, DEFAULT_OAUTH_LOGIN_JOBS, DEFAULT_TOKEN_LOGIN_JOBS, LoginName, MAX_LOGIN_JOBS,
};
use fleet_proto::pool::ErrorClass;
use fleet_proto::v1::fleet_logins_server::FleetLogins;
use fleet_proto::v1::{
    CredentialLimitObservation, JobState, LimitReason, LimitSource, LimitStatus, LimitWindow,
    ReportJobRequest, SetLoginCapRequest, SubmitJobRequest,
};
use fleet_server::auth::Caller;
use fleet_server::cred::FileSealer;
use fleet_server::cred::clock::{Clock, ManualClock};
use fleet_server::cred::limit::LimitObservation;
use fleet_server::cred::logins::Logins;
use fleet_server::cred::store::{CredentialStore, ERR_LIMITS_EXHAUSTED, LOGIN_BACKOFF_BASE};
use fleet_server::service::{FleetService, LOGIN_CAP_INVALID, LOGIN_OAUTH_CAP};
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::{Code, Request};

const KEY_FILE: &str = "fleet-login-cap.keys";

fn submit(key: &str, login: &str) -> SubmitJobRequest {
    SubmitJobRequest {
        idempotency_key: key.to_owned(),
        prompt: "p".to_owned(),
        repo: "https://example.com/o/r.git".to_owned(),
        base_ref: "main".to_owned(),
        open_pr: false,
        agent: String::new(),
        profile: String::new(),
        environment: String::new(),
        platform_off: false,
        claude_login: login.to_owned(),
    }
}

async fn user(pool: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(username)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn managed_box(pool: &PgPool, owner: i64) -> BoxName {
    let name: String = sqlx::query_scalar(
        "INSERT INTO managed_box (owner_user_id, name, state) \
         VALUES ($1, 'sbx-' || substr(md5(random()::text), 1, 6), 'ready') RETURNING name",
    )
    .bind(owner)
    .fetch_one(pool)
    .await
    .unwrap();
    BoxName::new(&name).unwrap()
}

async fn login(pool: &PgPool, owner: i64, name: &str, auth: &str) {
    sqlx::query(
        "INSERT INTO credentials (user_id, kind, shape, ciphertext, key_id, fingerprint, host, \
         label, login_state, login_auth) VALUES ($1, 'claude_login', 'resident', NULL, NULL, '', \
         'claude', $2, 'ready', $3)",
    )
    .bind(owner)
    .bind(name)
    .bind(auth)
    .execute(pool)
    .await
    .unwrap();
}

async fn store(pool: &PgPool) -> Store {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    store
}

async fn queue(store: &Store, owner: i64, login: &str, keys: &[&str]) -> Vec<String> {
    let mut ids = Vec::new();
    for key in keys {
        let job = store
            .submit_job_for(Some(owner), &submit(key, login))
            .await
            .unwrap();
        ids.push(job.job_id);
    }
    ids
}

async fn claimed(store: &Store, bx: &BoxName, owner: i64) -> Option<String> {
    store
        .claim_job_for(bx, Some(owner))
        .await
        .unwrap()
        .map(|job| job.claude_login)
}

#[sqlx::test]
async fn a_token_login_admits_three_jobs_and_leaves_the_fourth_queued(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let bx = managed_box(&pool, alice).await;
    login(&pool, alice, "work", "token").await;
    queue(&store, alice, "work", &["a", "b", "c", "d"]).await;
    for _ in 0..3 {
        assert_eq!(claimed(&store, &bx, alice).await.as_deref(), Some("work"));
    }
    assert_eq!(claimed(&store, &bx, alice).await, None);
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE state = 'QUEUED'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(queued, 1);
}

#[sqlx::test]
async fn an_oauth_login_runs_one_job_at_a_time(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let bx = managed_box(&pool, alice).await;
    login(&pool, alice, "work", "oauth").await;
    queue(&store, alice, "work", &["a", "b"]).await;
    assert_eq!(claimed(&store, &bx, alice).await.as_deref(), Some("work"));
    assert_eq!(claimed(&store, &bx, alice).await, None);
}

#[sqlx::test]
async fn a_full_login_is_skipped_and_the_next_login_job_is_claimed(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let bx = managed_box(&pool, alice).await;
    login(&pool, alice, "first", "oauth").await;
    login(&pool, alice, "second", "oauth").await;
    queue(&store, alice, "first", &["a", "b"]).await;
    queue(&store, alice, "second", &["c"]).await;
    assert_eq!(claimed(&store, &bx, alice).await.as_deref(), Some("first"));
    assert_eq!(claimed(&store, &bx, alice).await.as_deref(), Some("second"));
    assert_eq!(claimed(&store, &bx, alice).await, None);
}

#[sqlx::test]
async fn a_limited_login_is_skipped_until_its_backoff_ends(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let bx = managed_box(&pool, alice).await;
    login(&pool, alice, "work", "token").await;
    queue(&store, alice, "work", &["a"]).await;
    sqlx::query("UPDATE credentials SET limited_until = now() + interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(claimed(&store, &bx, alice).await, None);
    sqlx::query("UPDATE credentials SET limited_until = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(claimed(&store, &bx, alice).await.as_deref(), Some("work"));
}

#[sqlx::test]
async fn concurrent_claims_never_pass_the_cap(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let bx = managed_box(&pool, alice).await;
    login(&pool, alice, "work", "token").await;
    let keys: Vec<String> = (0..8).map(|n| format!("k{n}")).collect();
    let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    queue(&store, alice, "work", &refs).await;
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        let bx = bx.clone();
        tasks.push(tokio::spawn(
            async move { claimed(&store, &bx, alice).await },
        ));
    }
    let mut won = 0;
    for task in tasks {
        won += usize::from(task.await.unwrap().is_some());
    }
    assert_eq!(won, 3);
}

fn caller(user_id: i64) -> Caller {
    Caller {
        user_id,
        is_admin: false,
    }
}

fn cap(user_id: i64, name: &str, max_jobs: u32, force: bool) -> Request<SetLoginCapRequest> {
    let mut request = Request::new(SetLoginCapRequest {
        name: name.to_owned(),
        max_jobs,
        force,
    });
    request.extensions_mut().insert(caller(user_id));
    request
}

#[sqlx::test]
async fn set_login_cap_refuses_a_raise_on_an_oauth_login_unless_forced(pool: PgPool) {
    let svc = FleetService::new(store(&pool).await);
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    login(&pool, alice, "work", "oauth").await;
    login(&pool, alice, "token", "token").await;
    let err = svc
        .set_login_cap(cap(alice, "work", 2, false))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(err.message(), LOGIN_OAUTH_CAP);
    let stored: Option<i16> =
        sqlx::query_scalar("SELECT max_jobs FROM credentials WHERE label = 'work'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, None);
    let forced = svc
        .set_login_cap(cap(alice, "work", 2, true))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(forced.max_jobs, 2);
    let lowered = svc
        .set_login_cap(cap(alice, "token", 5, false))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(lowered.max_jobs, 5);
    let foreign = svc
        .set_login_cap(cap(bob, "work", 1, false))
        .await
        .unwrap_err();
    assert_eq!(foreign.code(), Code::NotFound);
}

#[sqlx::test]
async fn set_login_cap_refuses_a_cap_outside_the_range(pool: PgPool) {
    let svc = FleetService::new(store(&pool).await);
    let alice = user(&pool, "alice").await;
    login(&pool, alice, "token", "token").await;
    for bad in [0, MAX_LOGIN_JOBS + 1] {
        let err = svc
            .set_login_cap(cap(alice, "token", bad, true))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument);
        assert_eq!(err.message(), LOGIN_CAP_INVALID);
    }
    let ok = svc
        .set_login_cap(cap(alice, "token", MAX_LOGIN_JOBS, false))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ok.max_jobs, MAX_LOGIN_JOBS);
}

#[sqlx::test]
async fn the_sql_default_caps_match_the_shared_constants(pool: PgPool) {
    store(&pool).await;
    let caps: (i32, i32, i32) = sqlx::query_as(
        "SELECT login_cap('token', NULL), login_cap('oauth', NULL), login_cap('oauth', 7::smallint)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        caps,
        (
            i32::try_from(DEFAULT_TOKEN_LOGIN_JOBS).unwrap(),
            i32::try_from(DEFAULT_OAUTH_LOGIN_JOBS).unwrap(),
            7
        )
    );
}

#[sqlx::test]
async fn the_default_login_ranks_load_over_cap(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    login(&pool, alice, "plain", "oauth").await;
    login(&pool, alice, "token", "token").await;
    queue(&store, alice, "plain", &["a"]).await;
    queue(&store, alice, "token", &["b"]).await;
    let logins = Logins::new(pool.clone());
    assert_eq!(
        logins.default_login(alice).await.unwrap().as_deref(),
        Some("token")
    );
    sqlx::query(
        "UPDATE credentials SET limited_until = now() + interval '1 hour' WHERE label = 'token'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        logins.default_login(alice).await.unwrap().as_deref(),
        Some("plain")
    );
}

#[sqlx::test]
async fn a_report_with_a_token_auth_creates_a_token_login_with_cap_three(pool: PgPool) {
    store(&pool).await;
    let alice = user(&pool, "alice").await;
    let bx = managed_box(&pool, alice).await;
    let logins = Logins::new(pool.clone());
    let name = LoginName::new("work").unwrap();
    let created = logins
        .report_authed(
            alice,
            bx.as_str(),
            &name,
            fleet_server::cred::logins::LoginStateKind::Ready,
            None,
            Some(fleet_server::cred::logins::LoginAuthKind::Token),
        )
        .await
        .unwrap();
    assert_eq!(created.max_jobs, DEFAULT_TOKEN_LOGIN_JOBS);
    let again = logins
        .report(
            alice,
            bx.as_str(),
            &name,
            fleet_server::cred::logins::LoginStateKind::Ready,
            None,
        )
        .await
        .unwrap();
    assert_eq!(again.max_jobs, DEFAULT_TOKEN_LOGIN_JOBS);
}

struct Backoff {
    pool: PgPool,
    store: Store,
    creds: CredentialStore,
    clock: Arc<ManualClock>,
    bx: BoxName,
    alice: i64,
}

async fn backoff_world(pool: PgPool) -> Backoff {
    let start = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let clock = Arc::new(ManualClock::new(
        UNIX_EPOCH + Duration::from_millis(u64::try_from(start).unwrap()),
    ));
    let store = Store::new(pool.clone()).with_clock(clock.clone());
    store.migrate().await.unwrap();
    let alice = user(&pool, "alice").await;
    let bx = managed_box(&pool, alice).await;
    login(&pool, alice, "work", "token").await;
    let path = std::env::temp_dir().join(format!("{}-{}", std::process::id(), KEY_FILE));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    let creds =
        CredentialStore::new(pool.clone(), Arc::new(sealer.unwrap())).with_clock(clock.clone());
    Backoff {
        pool,
        store,
        creds,
        clock,
        bx,
        alice,
    }
}

impl Backoff {
    fn exhausted(&self, reset_in_ms: Option<i64>) -> LimitObservation {
        let now = self.clock.now_ms();
        let wire = CredentialLimitObservation {
            kind: "claude_subscription_token".to_owned(),
            window: LimitWindow::FiveHour.into(),
            status: LimitStatus::Exhausted.into(),
            remaining: Some(0),
            limit: Some(100),
            utilization_bp: Some(10_000),
            reset_at_ms: reset_in_ms.map(|d| u64::try_from(now + d).unwrap()),
            observed_at_ms: u64::try_from(now).unwrap(),
            source: LimitSource::Header.into(),
            reason: LimitReason::RateLimited.into(),
        };
        LimitObservation::from_wire(&wire, self.clock.now()).unwrap()
    }

    async fn fail(&self, job_id: &str, attempt: u32, limits: Vec<LimitObservation>) {
        self.fail_as(job_id, attempt, limits, Some(ErrorClass::CredentialLimit))
            .await;
    }

    async fn fail_as(
        &self,
        job_id: &str,
        attempt: u32,
        limits: Vec<LimitObservation>,
        class: Option<ErrorClass>,
    ) {
        let request = ReportJobRequest {
            job_id: job_id.to_owned(),
            attempt,
            r#box: self.bx.as_str().to_owned(),
            phase: "reported".to_owned(),
            terminal_state: Some(JobState::Failed.into()),
            error: Some("agent stopped".to_owned()),
            ..Default::default()
        };
        let hook = self.creds.report_hook(limits, class);
        self.store
            .report_job_with(&self.bx, &request, Some(&hook))
            .await
            .unwrap();
    }

    async fn job(&self, job_id: &str) -> (String, i16, Option<i64>, Option<String>) {
        sqlx::query_as(
            "SELECT state, credential_requeues, \
             (EXTRACT(EPOCH FROM not_before) * 1000)::bigint, error FROM jobs WHERE job_id = $1",
        )
        .bind(job_id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn limited_until(&self) -> Option<i64> {
        sqlx::query_scalar(
            "SELECT (EXTRACT(EPOCH FROM limited_until) * 1000)::bigint FROM credentials \
             WHERE label = 'work'",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
}

#[sqlx::test]
async fn an_exhausted_failure_limits_the_login_and_requeues_the_job_behind_it(pool: PgPool) {
    let w = backoff_world(pool).await;
    let ids = queue(&w.store, w.alice, "work", &["a"]).await;
    let job = w
        .store
        .claim_job_for(&w.bx, Some(w.alice))
        .await
        .unwrap()
        .unwrap();
    let reset = 7_200_000;
    w.fail(&ids[0], job.attempt, vec![w.exhausted(Some(reset))])
        .await;
    let until = w.limited_until().await.unwrap();
    let (state, requeues, not_before, _) = w.job(&ids[0]).await;
    assert_eq!((state.as_str(), requeues), ("QUEUED", 1));
    assert_eq!(not_before, Some(until));
    assert!((until - (w.clock.now_ms() + reset)).abs() <= 1_000);
    assert_eq!(claimed(&w.store, &w.bx, w.alice).await, None);
    w.clock
        .advance(Duration::from_millis(u64::try_from(reset).unwrap() + 1_000));
    sqlx::query("UPDATE credentials SET limited_until = now() - interval '1 second'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        claimed(&w.store, &w.bx, w.alice).await.as_deref(),
        Some("work")
    );
}

#[sqlx::test]
async fn an_exhausted_failure_without_a_reset_waits_the_doubling_base(pool: PgPool) {
    let w = backoff_world(pool).await;
    let ids = queue(&w.store, w.alice, "work", &["a"]).await;
    let job = w
        .store
        .claim_job_for(&w.bx, Some(w.alice))
        .await
        .unwrap()
        .unwrap();
    w.fail(&ids[0], job.attempt, vec![w.exhausted(None)]).await;
    let base = i64::try_from(LOGIN_BACKOFF_BASE.as_millis()).unwrap();
    let until = w.limited_until().await.unwrap();
    assert!((until - (w.clock.now_ms() + base)).abs() <= 1_000);
}

#[sqlx::test]
async fn the_requeues_stop_at_the_cap_and_the_job_fails(pool: PgPool) {
    let w = backoff_world(pool).await;
    let ids = queue(&w.store, w.alice, "work", &["a"]).await;
    sqlx::query("UPDATE jobs SET credential_requeues = 3")
        .execute(&w.pool)
        .await
        .unwrap();
    let job = w
        .store
        .claim_job_for(&w.bx, Some(w.alice))
        .await
        .unwrap()
        .unwrap();
    w.fail(&ids[0], job.attempt, vec![w.exhausted(None)]).await;
    let (state, _, _, error) = w.job(&ids[0]).await;
    assert_eq!(state, "FAILED");
    assert_eq!(error.as_deref(), Some(ERR_LIMITS_EXHAUSTED));
}

#[sqlx::test]
async fn an_exhausted_observation_on_an_unrelated_failure_changes_nothing(pool: PgPool) {
    let w = backoff_world(pool).await;
    let ids = queue(&w.store, w.alice, "work", &["a"]).await;
    let job = w
        .store
        .claim_job_for(&w.bx, Some(w.alice))
        .await
        .unwrap()
        .unwrap();
    w.fail_as(&ids[0], job.attempt, vec![w.exhausted(None)], None)
        .await;
    assert_eq!(w.job(&ids[0]).await.0, "FAILED");
    assert_eq!(w.limited_until().await, None);
}
