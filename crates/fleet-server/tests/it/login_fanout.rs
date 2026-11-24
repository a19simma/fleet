//! The interactive login fan-out broker (ADR-0121): the scheduler pass over fake sessions, the
//! owner and box-set checks, the flag, and the rule that no byte of the token is stored or
//! logged. The tests need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::VecDeque;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleet_core::{BoxName, DERIVED_CREDENTIAL_MAX, DerivedCredential, LoginName};
use fleet_proto::v1::fleet_logins_server::FleetLogins;
use fleet_proto::v1::{
    FanoutMode, ListLoginFanoutRequest, LoginState, ReportLoginRequest, SetLoginModeRequest,
    SubmitJobRequest,
};
use fleet_server::auth::{BoxCaller, Caller};
use fleet_server::fanout::{
    Broker, CLAIM_MARGIN, FANOUT_OFF, FanoutLimits, FanoutStore, LOGIN_MODE_INVALID, PushRefused,
    QUEUE_LOGIN_BOX_DOWN, QUEUE_LOGIN_BOX_ONLY, QUEUE_PUSH_PENDING, SessionError, Sessions,
};
use fleet_server::service::{FleetService, ShellLimits};
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::{Code, Request};
use tracing_subscriber::fmt::MakeWriter;

const CANARY: &str = "sk-ant-oat01-CANARYCANARYCANARY";

#[derive(Default)]
struct Calls {
    derives: VecDeque<Result<Vec<u8>, SessionError>>,
    derive_count: usize,
    installs: Vec<(i64, Vec<u8>)>,
    refuse_install: Vec<i64>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Calls>>);

impl Fake {
    fn queue(&self, outcome: Result<Vec<u8>, SessionError>) {
        self.0.lock().unwrap().derives.push_back(outcome);
    }

    fn derive_count(&self) -> usize {
        self.0.lock().unwrap().derive_count
    }

    fn installs(&self) -> Vec<(i64, Vec<u8>)> {
        self.0.lock().unwrap().installs.clone()
    }

    fn refuse_installs(&self, boxes: Vec<i64>) {
        self.0.lock().unwrap().refuse_install = boxes;
    }
}

impl Sessions for Fake {
    fn derive(
        &self,
        _owner_id: i64,
        _box_id: i64,
        _login: &LoginName,
        _limit: Duration,
    ) -> impl Future<Output = Result<Vec<u8>, SessionError>> + Send {
        let mut calls = self.0.lock().unwrap();
        calls.derive_count += 1;
        ready(
            calls
                .derives
                .pop_front()
                .unwrap_or(Err(SessionError::Unavailable)),
        )
    }

    fn install(
        &self,
        _owner_id: i64,
        box_id: i64,
        _login: &LoginName,
        credential: &DerivedCredential,
        _limit: Duration,
    ) -> impl Future<Output = Result<(), SessionError>> + Send {
        let mut calls = self.0.lock().unwrap();
        let outcome = if calls.refuse_install.contains(&box_id) {
            Err(SessionError::Unavailable)
        } else {
            calls
                .installs
                .push((box_id, credential.as_bytes().to_vec()));
            Ok(())
        };
        drop(calls);
        ready(outcome)
    }
}

struct Rig {
    pool: PgPool,
    alice: i64,
    bob: i64,
    login_box: i64,
    login_box_name: String,
    targets: [i64; 2],
    foreign: i64,
    work: LoginName,
}

async fn user(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn managed_box(pool: &PgPool, owner: i64, state: &str) -> (i64, String) {
    sqlx::query_as(
        "INSERT INTO managed_box (owner_user_id, name, state) \
         VALUES ($1, 'sbx-' || substr(md5(random()::text), 1, 6), $2) RETURNING id, name",
    )
    .bind(owner)
    .bind(state)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn report(user_id: i64, box_name: &str, mode: FanoutMode) -> Request<ReportLoginRequest> {
    let mut request = Request::new(ReportLoginRequest {
        name: "work".to_owned(),
        state: LoginState::Ready.into(),
        expires_at_ms: Some(4_102_444_800_000),
        fanout_mode: mode.into(),
        ..ReportLoginRequest::default()
    });
    request.extensions_mut().insert(BoxCaller {
        token_id: 1,
        user_id,
        box_name: box_name.to_owned(),
    });
    request
}

fn credential(token: &str, expires_in_ms: i64) -> Vec<u8> {
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    format!(
        r#"{{"claudeAiOauth":{{"accessToken":"{token}","expiresAt":{}}}}}"#,
        now + expires_in_ms
    )
    .into_bytes()
}

const TEN_HOURS_MS: i64 = 10 * 60 * 60 * 1000;

/// The schema allows one live managed box per owner (migration 0060), so a fan-out target set
/// needs the index gone; this is the open design question recorded in ADR-0121.
async fn drop_one_box_per_owner(pool: &PgPool) {
    sqlx::query("DROP INDEX managed_box_one_live_per_owner")
        .execute(pool)
        .await
        .unwrap();
}

async fn rig(pool: PgPool, fanout_on: bool) -> (Rig, FleetService) {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    drop_one_box_per_owner(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let (login_box, login_box_name) = managed_box(&pool, alice, "ready").await;
    let service = FleetService::new(store)
        .with_box_shell(Some(ShellLimits::default()))
        .with_login_fanout(fanout_on.then(|| FanoutLimits {
            interval: Duration::from_secs(3600),
            ..FanoutLimits::default()
        }));
    let work = LoginName::new("work").unwrap();
    if fanout_on {
        service
            .report_login(report(
                alice,
                &login_box_name,
                FanoutMode::InteractiveFanout,
            ))
            .await
            .unwrap();
    } else {
        service
            .report_login(report(alice, &login_box_name, FanoutMode::SetupToken))
            .await
            .unwrap();
    }
    let t1 = managed_box(&pool, alice, "ready").await.0;
    let t2 = managed_box(&pool, alice, "ready").await.0;
    let foreign = managed_box(&pool, bob, "ready").await.0;
    (
        Rig {
            pool,
            alice,
            bob,
            login_box,
            login_box_name,
            targets: [t1, t2],
            foreign,
            work,
        },
        service,
    )
}

fn broker(rig: &Rig, fake: &Fake) -> Broker<Fake> {
    Broker::new(rig.pool.clone(), fake.clone(), FanoutLimits::default())
}

async fn failures(rig: &Rig) -> i16 {
    sqlx::query_scalar("SELECT derive_failures FROM login_fanout WHERE owner_id = $1")
        .bind(rig.alice)
        .fetch_one(&rig.pool)
        .await
        .unwrap()
}

async fn login_state(rig: &Rig) -> String {
    sqlx::query_scalar("SELECT login_state FROM credentials WHERE user_id = $1 AND label = 'work'")
        .bind(rig.alice)
        .fetch_one(&rig.pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_pass_derives_once_installs_on_every_other_box_and_records_the_expiry(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let fake = Fake::default();
    let frame = credential("tok-happy", TEN_HOURS_MS);
    fake.queue(Ok(frame.clone()));
    let report = broker(&rig, &fake).pass().await.unwrap();
    assert_eq!(
        (report.derived, report.installed, report.skipped),
        (1, 2, 0)
    );
    let installs = fake.installs();
    assert_eq!(fake.derive_count(), 1);
    let mut installed: Vec<i64> = installs.iter().map(|(id, _)| *id).collect();
    installed.sort_unstable();
    assert_eq!(installed, rig.targets);
    assert!(installs.iter().all(|(_, bytes)| *bytes == frame));
    let recorded: (bool, i64) = sqlx::query_as(
        "SELECT expires_at > now() + interval '9 hours', \
         (SELECT count(*) FROM login_fanout_target) FROM login_fanout",
    )
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!(recorded, (true, 2));
    let again = broker(&rig, &fake).pass().await.unwrap();
    assert_eq!(again.derived, 0, "fresh targets need no push");
}

#[sqlx::test]
async fn a_push_to_another_owners_box_is_refused(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let fake = Fake::default();
    let refused = broker(&rig, &fake)
        .authorise(rig.alice, &rig.work, rig.foreign)
        .await;
    assert_eq!(refused, Err(PushRefused::OwnerMismatch));
    let own = broker(&rig, &fake)
        .authorise(rig.alice, &rig.work, rig.targets[0])
        .await;
    assert_eq!(own, Ok(()), "positive control");
    let other_owner = broker(&rig, &fake)
        .authorise(rig.bob, &rig.work, rig.targets[0])
        .await;
    assert_eq!(other_owner, Err(PushRefused::NotInFanout));
    fake.queue(Ok(credential("tok-owner", TEN_HOURS_MS)));
    broker(&rig, &fake).pass().await.unwrap();
    let installs = fake.installs();
    assert!(installs.iter().all(|(id, _)| *id != rig.foreign));
    assert_eq!(installs.len(), 2);
}

#[sqlx::test]
async fn a_push_to_the_login_box_itself_is_refused(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let fake = Fake::default();
    let refused = broker(&rig, &fake)
        .authorise(rig.alice, &rig.work, rig.login_box)
        .await;
    assert_eq!(refused, Err(PushRefused::TargetIsLoginBox));
    fake.queue(Ok(credential("tok-self", TEN_HOURS_MS)));
    broker(&rig, &fake).pass().await.unwrap();
    let installs = fake.installs();
    assert!(installs.iter().all(|(id, _)| *id != rig.login_box));
}

#[sqlx::test]
async fn an_offline_login_box_gets_no_push_and_an_offline_target_is_skipped(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let fake = Fake::default();
    fake.queue(Ok(credential("tok-offline", TEN_HOURS_MS)));
    sqlx::query("UPDATE managed_box SET state = 'draining' WHERE id = $1")
        .bind(rig.login_box)
        .execute(&rig.pool)
        .await
        .unwrap();
    broker(&rig, &fake).pass().await.unwrap();
    assert_eq!(fake.derive_count(), 0);
    sqlx::query("UPDATE managed_box SET state = 'ready' WHERE id = $1")
        .bind(rig.login_box)
        .execute(&rig.pool)
        .await
        .unwrap();
    fake.refuse_installs(vec![rig.targets[0]]);
    let report = broker(&rig, &fake).pass().await.unwrap();
    assert_eq!((report.installed, report.skipped), (1, 1));
    fake.refuse_installs(Vec::new());
    fake.queue(Ok(credential("tok-retry", TEN_HOURS_MS)));
    let retry = broker(&rig, &fake).pass().await.unwrap();
    assert_eq!(retry.installed, 1, "the skipped target is retried");
}

#[sqlx::test]
async fn interactive_fanout_is_refused_while_the_flag_is_off_and_no_scheduler_runs(pool: PgPool) {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let alice = user(&pool, "alice").await;
    let (_, name) = managed_box(&pool, alice, "ready").await;
    let service = FleetService::new(store)
        .with_box_shell(Some(ShellLimits::default()))
        .with_login_fanout(None);
    assert!(!service.login_fanout_running());
    let refused = service
        .report_login(report(alice, &name, FanoutMode::InteractiveFanout))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert_eq!(refused.message(), FANOUT_OFF);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM login_fanout")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    service
        .report_login(report(alice, &name, FanoutMode::SetupToken))
        .await
        .unwrap();
}

#[sqlx::test]
async fn an_oversize_frame_is_refused_and_counts_as_a_derive_failure(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let fake = Fake::default();
    fake.queue(Ok(vec![b'a'; DERIVED_CREDENTIAL_MAX + 1]));
    let report = broker(&rig, &fake).pass().await.unwrap();
    assert_eq!((report.derive_failures, report.installed), (1, 0));
    assert_eq!(fake.installs().len(), 0);
    assert_eq!(failures(&rig).await, 1);
    fake.queue(Ok(vec![b'a'; DERIVED_CREDENTIAL_MAX]));
    broker(&rig, &fake).pass().await.unwrap();
    assert_eq!(
        failures(&rig).await,
        2,
        "an at-cap frame that is not a credential still fails"
    );
}

#[sqlx::test]
async fn two_derive_failures_in_a_row_mark_the_login_auth_failed(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let fake = Fake::default();
    fake.queue(Err(SessionError::Failed));
    broker(&rig, &fake).pass().await.unwrap();
    assert_eq!(login_state(&rig).await, "ready");
    fake.queue(Err(SessionError::Failed));
    let report = broker(&rig, &fake).pass().await.unwrap();
    assert_eq!(report.auth_failed, 1);
    assert_eq!(login_state(&rig).await, "auth_failed");
    let calls_before = fake.derive_count();
    broker(&rig, &fake).pass().await.unwrap();
    assert_eq!(
        fake.derive_count(),
        calls_before,
        "an auth_failed login is not derived again"
    );
}

#[sqlx::test]
async fn an_unavailable_derive_is_not_counted_against_the_login(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let fake = Fake::default();
    for _ in 0..3 {
        fake.queue(Err(SessionError::Unavailable));
        broker(&rig, &fake).pass().await.unwrap();
    }
    assert_eq!(failures(&rig).await, 0);
    assert_eq!(login_state(&rig).await, "ready");
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut held) = self.0.lock() {
            held.extend_from_slice(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Captured {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[sqlx::test]
async fn no_byte_of_the_token_reaches_a_table_or_a_log_line(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(captured.clone())
        .with_max_level(tracing::Level::TRACE)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    let fake = Fake::default();
    fake.queue(Ok(credential(CANARY, TEN_HOURS_MS)));
    let report = broker(&rig, &fake).pass().await.unwrap();
    drop(guard);
    assert_eq!(report.installed, 2, "positive control: the token moved");
    assert!(
        fake.installs()
            .iter()
            .all(|(_, bytes)| String::from_utf8_lossy(bytes).contains(CANARY))
    );
    let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("login installed"),
        "positive control: logs captured"
    );
    assert!(!logs.contains("CANARY"));
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public' \
         AND table_type = 'BASE TABLE'",
    )
    .fetch_all(&rig.pool)
    .await
    .unwrap();
    assert!(tables.iter().any(|t| t == "login_fanout"));
    for table in tables {
        let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT t::text FROM \"{table}\" t"
        )))
        .fetch_all(&rig.pool)
        .await
        .unwrap();
        assert!(
            rows.iter().all(|row| !row.contains("CANARY")),
            "token bytes in {table}"
        );
    }
}

#[sqlx::test]
async fn a_setup_token_report_drops_the_fanout_row(pool: PgPool) {
    let (rig, service) = rig(pool, true).await;
    let rows = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM login_fanout")
            .fetch_one(&rig.pool)
            .await
            .unwrap()
    };
    assert_eq!(rows().await, 1);
    service
        .report_login(report(
            rig.alice,
            &rig.login_box_name,
            FanoutMode::SetupToken,
        ))
        .await
        .unwrap();
    assert_eq!(rows().await, 0);
    let store = FanoutStore::new(rig.pool.clone());
    assert!(
        !store
            .enable(rig.bob, &rig.work, &rig.login_box_name)
            .await
            .unwrap()
    );
}

fn submit(key: &str) -> SubmitJobRequest {
    SubmitJobRequest {
        idempotency_key: key.to_owned(),
        prompt: "p".to_owned(),
        repo: "https://example.com/o/r.git".to_owned(),
        base_ref: "main".to_owned(),
        claude_login: "work".to_owned(),
        ..SubmitJobRequest::default()
    }
}

async fn box_name(rig: &Rig, id: i64) -> BoxName {
    let name: String = sqlx::query_scalar("SELECT name FROM managed_box WHERE id = $1")
        .bind(id)
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    BoxName::new(&name).unwrap()
}

async fn queue_login_job(rig: &Rig, key: &str) -> String {
    Store::new(rig.pool.clone())
        .submit_job_for(Some(rig.alice), &submit(key))
        .await
        .unwrap()
        .job_id
}

async fn claim(rig: &Rig, bx: &BoxName, margin: Option<Duration>) -> Option<String> {
    Store::new(rig.pool.clone())
        .claim_job_gated(bx, Some(rig.alice), margin)
        .await
        .unwrap()
        .map(|job| job.job_id)
}

async fn queue_reason(rig: &Rig, job_id: &str) -> String {
    Store::new(rig.pool.clone())
        .get_job(job_id)
        .await
        .unwrap()
        .queue_reason
}

async fn eventually(mut done: impl AsyncFnMut() -> bool) {
    let mut met = false;
    for _ in 0..200 {
        met = done().await;
        if met {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(met, "condition not met within 5 s");
}

fn caller(user_id: i64) -> Caller {
    Caller {
        user_id,
        is_admin: false,
    }
}

fn set_mode(user_id: i64, mode: i32) -> Request<SetLoginModeRequest> {
    let mut request = Request::new(SetLoginModeRequest {
        name: "work".to_owned(),
        mode,
    });
    request.extensions_mut().insert(caller(user_id));
    request
}

async fn fanout_rows(rig: &Rig) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM login_fanout WHERE owner_id = $1")
        .bind(rig.alice)
        .fetch_one(&rig.pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_box_with_a_fresh_token_claims_and_a_box_without_one_gets_a_push_first(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let fake = Fake::default();
    let broker = Arc::new(broker(&rig, &fake));
    let target = box_name(&rig, rig.targets[0]).await;
    let job = queue_login_job(&rig, "gate-happy").await;
    assert_eq!(claim(&rig, &target, Some(CLAIM_MARGIN)).await, None);
    fake.queue(Ok(credential("tok-gate", TEN_HOURS_MS)));
    broker
        .gate(target.as_str(), rig.alice, CLAIM_MARGIN)
        .await
        .unwrap();
    assert_eq!(queue_reason(&rig, &job).await, QUEUE_PUSH_PENDING);
    eventually(async || fake.installs().iter().any(|(id, _)| *id == rig.targets[0])).await;
    eventually(async || claim(&rig, &target, Some(CLAIM_MARGIN)).await.is_some()).await;
    assert_eq!(queue_reason(&rig, &job).await, "");
}

#[sqlx::test]
async fn a_token_inside_the_margin_keeps_the_job_queued(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let fake = Fake::default();
    fake.queue(Ok(credential("tok-short", 60 * 60 * 1000)));
    broker(&rig, &fake).pass().await.unwrap();
    let target = box_name(&rig, rig.targets[0]).await;
    queue_login_job(&rig, "gate-short").await;
    assert_eq!(claim(&rig, &target, Some(CLAIM_MARGIN)).await, None);
    assert!(
        claim(&rig, &target, None).await.is_some(),
        "positive control: no margin, no gate"
    );
}

#[sqlx::test]
async fn a_login_in_setup_token_mode_is_claimed_without_a_token_on_the_box(pool: PgPool) {
    let (rig, service) = rig(pool, true).await;
    service
        .report_login(report(
            rig.alice,
            &rig.login_box_name,
            FanoutMode::SetupToken,
        ))
        .await
        .unwrap();
    let target = box_name(&rig, rig.targets[0]).await;
    queue_login_job(&rig, "gate-mode-off").await;
    assert!(claim(&rig, &target, Some(CLAIM_MARGIN)).await.is_some());
}

#[sqlx::test]
async fn with_the_flag_off_the_claim_applies_no_gate(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let target = box_name(&rig, rig.targets[0]).await;
    queue_login_job(&rig, "gate-flag-off").await;
    assert_eq!(claim(&rig, &target, Some(CLAIM_MARGIN)).await, None);
    let off = Store::new(rig.pool.clone());
    let service = FleetService::new(off).with_login_fanout(None);
    assert!(!service.login_fanout_running());
    assert!(claim(&rig, &target, None).await.is_some());
}

#[sqlx::test]
async fn a_down_login_box_with_no_margin_left_refuses_with_a_fixed_reason(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let fake = Fake::default();
    let broker = Arc::new(broker(&rig, &fake));
    let target = box_name(&rig, rig.targets[0]).await;
    let job = queue_login_job(&rig, "gate-down").await;
    sqlx::query("UPDATE managed_box SET state = 'draining' WHERE id = $1")
        .bind(rig.login_box)
        .execute(&rig.pool)
        .await
        .unwrap();
    broker
        .gate(target.as_str(), rig.alice, CLAIM_MARGIN)
        .await
        .unwrap();
    assert_eq!(queue_reason(&rig, &job).await, QUEUE_LOGIN_BOX_DOWN);
    assert_eq!(fake.derive_count(), 0);
    assert_eq!(claim(&rig, &target, Some(CLAIM_MARGIN)).await, None);
}

#[sqlx::test]
async fn the_login_box_takes_no_job_of_a_login_in_fanout_mode(pool: PgPool) {
    let (rig, _service) = rig(pool, true).await;
    let fake = Fake::default();
    let broker = Arc::new(broker(&rig, &fake));
    let login_box = BoxName::new(&rig.login_box_name).unwrap();
    let job = queue_login_job(&rig, "gate-login-box").await;
    assert_eq!(claim(&rig, &login_box, Some(CLAIM_MARGIN)).await, None);
    broker
        .gate(login_box.as_str(), rig.alice, CLAIM_MARGIN)
        .await
        .unwrap();
    assert_eq!(queue_reason(&rig, &job).await, QUEUE_LOGIN_BOX_ONLY);
    assert_eq!(fake.derive_count(), 0);
}

#[sqlx::test]
async fn the_owner_sets_the_login_mode_and_a_foreign_user_cannot(pool: PgPool) {
    let (rig, service) = rig(pool, true).await;
    service
        .set_login_mode(set_mode(rig.alice, FanoutMode::SetupToken.into()))
        .await
        .unwrap();
    assert_eq!(fanout_rows(&rig).await, 0);
    let foreign = service
        .set_login_mode(set_mode(rig.bob, FanoutMode::InteractiveFanout.into()))
        .await
        .unwrap_err();
    assert_eq!(foreign.code(), Code::NotFound);
    assert_eq!(fanout_rows(&rig).await, 0, "the foreign call wrote nothing");
    service
        .set_login_mode(set_mode(rig.alice, FanoutMode::InteractiveFanout.into()))
        .await
        .unwrap();
    assert_eq!(fanout_rows(&rig).await, 1);
    let invalid = service
        .set_login_mode(set_mode(rig.alice, FanoutMode::Unspecified.into()))
        .await
        .unwrap_err();
    assert_eq!(invalid.message(), LOGIN_MODE_INVALID);
}

#[sqlx::test]
async fn set_login_mode_to_fanout_is_refused_while_the_flag_is_off(pool: PgPool) {
    let (rig, service) = rig(pool, false).await;
    let refused = service
        .set_login_mode(set_mode(rig.alice, FanoutMode::InteractiveFanout.into()))
        .await
        .unwrap_err();
    assert_eq!(
        (refused.code(), refused.message()),
        (Code::FailedPrecondition, FANOUT_OFF)
    );
    assert_eq!(fanout_rows(&rig).await, 0);
}

#[sqlx::test]
async fn the_fanout_status_lists_mode_expiry_failures_and_each_box_reached(pool: PgPool) {
    let (rig, service) = rig(pool, true).await;
    let fake = Fake::default();
    fake.queue(Ok(credential("tok-status", TEN_HOURS_MS)));
    broker(&rig, &fake).pass().await.unwrap();
    let mut request = Request::new(ListLoginFanoutRequest {});
    request.extensions_mut().insert(caller(rig.alice));
    let reply = service
        .list_login_fanout(request)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.logins.len(), 1);
    let login = reply.logins.first().unwrap();
    assert_eq!(login.mode, i32::from(FanoutMode::InteractiveFanout));
    assert_eq!(login.login_box, rig.login_box_name);
    assert_eq!(login.derive_failures, 0);
    assert_eq!(login.targets.len(), 2);
    assert!(login.expires_at_ms.is_some());
    let mut foreign = Request::new(ListLoginFanoutRequest {});
    foreign.extensions_mut().insert(caller(rig.bob));
    let theirs = service
        .list_login_fanout(foreign)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(theirs.logins.len(), 0);
}
