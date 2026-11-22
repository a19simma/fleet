//! Credential limit requeue inside the `ReportJob` transaction (ADR-0086), driven through
//! `Store::report_job_with` and the `CredentialStore` report hook with an injected clock.
//! The tests need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_core::BoxName;
use fleet_core::credential::{CredentialKind, CredentialShape, Secret};
use fleet_core::pool::{COOLDOWN_BASE, CredentialLabel};
use fleet_proto::pool::ErrorClass;
use fleet_proto::v1::{
    CredentialLimitObservation, JobState, LimitReason, LimitSource, LimitStatus, LimitWindow,
    ReportJobReply, ReportJobRequest, SubmitJobRequest, TranscriptChunk,
};
use fleet_server::cred::FileSealer;
use fleet_server::cred::clock::{Clock, ManualClock};
use fleet_server::cred::limit::LimitObservation;
use fleet_server::cred::store::{
    CredentialStore, ERR_LIMITS_EXHAUSTED, ERR_NO_USABLE, MAX_CREDENTIAL_REQUEUES,
    MAX_EXHAUSTED_WAIT,
};
use fleet_server::store::{Store, StoreError};
use sqlx::PgPool;

const REPO: &str = "https://github.com/org/repo.git";
const PAT: &str = "github_pat_11ABCDEFG0abcdefghijklmnop";
const ANT: &str = "sk-ant-api03-abcdefghijklmnopqrstuv";
const OAT_A: &str = "sk-ant-oat01-abcdefghijklmnopqrstuv";
const OAT_B: &str = "sk-ant-oat01-zyxwvutsrqponmlkjihgfe";
const SUB: CredentialKind = CredentialKind::ClaudeSubscriptionToken;
const API: CredentialKind = CredentialKind::AnthropicApiKey;
const HOUR_MS: i64 = 3_600_000;
const BOX_ERROR: &str = "agent stopped";

static KEY_FILES: AtomicUsize = AtomicUsize::new(0);

struct World {
    pool: PgPool,
    store: Store,
    creds: CredentialStore,
    clock: Arc<ManualClock>,
    bx: BoxName,
    alice: i64,
    job_id: String,
}

fn start() -> SystemTime {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).unwrap())
}

async fn world(
    pool: PgPool,
    members: &[(CredentialKind, &str, Option<&str>)],
    caps: Option<(i16, Duration)>,
) -> World {
    let clock = Arc::new(ManualClock::new(start()));
    let store = Store::new(pool.clone()).with_clock(clock.clone());
    store.migrate().await.unwrap();
    let alice: i64 =
        sqlx::query_scalar("INSERT INTO users (username) VALUES ('alice') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let path = std::env::temp_dir().join(format!(
        "fleet-requeue-store-{}-{}.keys",
        std::process::id(),
        KEY_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    let mut creds =
        CredentialStore::new(pool.clone(), Arc::new(sealer.unwrap())).with_clock(clock.clone());
    if let Some((requeues, wait)) = caps {
        creds = creds.with_requeue_caps(requeues, wait);
    }
    let mut all = vec![(CredentialKind::GithubPat, PAT, None)];
    all.extend_from_slice(members);
    for (kind, value, label) in all {
        let label = label.map(|l| CredentialLabel::new(l).unwrap());
        creds
            .put_labelled(
                alice,
                "github.com",
                kind,
                label.as_ref(),
                CredentialShape::StaticSecret,
                Secret::new(value.into()),
                None,
                None,
            )
            .await
            .unwrap();
    }
    let job = store
        .submit_job_for(
            Some(alice),
            &SubmitJobRequest {
                idempotency_key: "k1".to_owned(),
                prompt: "add hello.txt".to_owned(),
                repo: REPO.to_owned(),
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
        .unwrap();
    sqlx::query("UPDATE jobs SET agent = 'claude'")
        .execute(&pool)
        .await
        .unwrap();
    World {
        pool,
        store,
        creds,
        clock,
        bx: BoxName::new(&format!("box-{}", 1)).unwrap(),
        alice,
        job_id: job.job_id,
    }
}

fn wire(
    kind: CredentialKind,
    status: LimitStatus,
    reset_at_ms: Option<i64>,
    observed_at_ms: i64,
) -> CredentialLimitObservation {
    CredentialLimitObservation {
        kind: kind.wire_name().to_owned(),
        window: LimitWindow::FiveHour.into(),
        status: status.into(),
        remaining: Some(0),
        limit: Some(100),
        utilization_bp: Some(10_000),
        reset_at_ms: reset_at_ms.map(|ms| u64::try_from(ms).unwrap()),
        observed_at_ms: u64::try_from(observed_at_ms).unwrap(),
        source: LimitSource::Header.into(),
        reason: LimitReason::RateLimited.into(),
    }
}

impl World {
    fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    fn obs(
        &self,
        kind: CredentialKind,
        status: LimitStatus,
        reset_in_ms: Option<i64>,
    ) -> LimitObservation {
        let now = self.now_ms();
        LimitObservation::from_wire(
            &wire(kind, status, reset_in_ms.map(|d| now + d), now),
            self.clock.now(),
        )
        .unwrap()
    }

    async fn claim(&self) -> Option<u32> {
        self.store
            .claim_job(&self.bx)
            .await
            .unwrap()
            .map(|job| job.attempt)
    }

    async fn fetch(&self, attempt: u32) {
        self.creds
            .release_for_job(&self.job_id, attempt, self.bx.as_str())
            .await
            .unwrap();
    }

    async fn report(
        &self,
        attempt: u32,
        limits: Vec<LimitObservation>,
        class: Option<ErrorClass>,
    ) -> Result<(), StoreError> {
        let request = ReportJobRequest {
            job_id: self.job_id.clone(),
            attempt,
            r#box: self.bx.as_str().to_owned(),
            phase: "reported".to_owned(),
            terminal_state: Some(JobState::Failed.into()),
            error: Some(BOX_ERROR.to_owned()),
            ..Default::default()
        };
        let hook = self.creds.report_hook(limits, class);
        self.store
            .report_job_with(&self.bx, &request, Some(&hook))
            .await
            .map(|_| ())
    }

    async fn send(
        &self,
        request: ReportJobRequest,
        limits: Vec<LimitObservation>,
        class: Option<ErrorClass>,
    ) -> ReportJobReply {
        let hook = self.creds.report_hook(limits, class);
        self.store
            .report_job_with(&self.bx, &request, Some(&hook))
            .await
            .unwrap()
    }

    fn chunks_request(&self, attempt: u32, chunks: &[(u64, &str)]) -> ReportJobRequest {
        ReportJobRequest {
            job_id: self.job_id.clone(),
            attempt,
            r#box: self.bx.as_str().to_owned(),
            phase: "running".to_owned(),
            chunks: chunks
                .iter()
                .map(|(seq, text)| TranscriptChunk {
                    seq: *seq,
                    ts_ms: 1,
                    text: (*text).to_owned(),
                    truncated: false,
                })
                .collect(),
            ..Default::default()
        }
    }

    async fn count(&self, table_query: &'static str) -> i64 {
        sqlx::query_scalar(table_query)
            .bind(&self.job_id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn credential(&self, kind: CredentialKind, label: &str) -> i64 {
        sqlx::query_scalar("SELECT id FROM credentials WHERE kind = $1 AND label = $2")
            .bind(kind.wire_name())
            .bind(label)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn picks(&self, attempt: i32) -> Vec<(i64, String)> {
        sqlx::query_as(
            "SELECT credential_id, kind FROM job_credential_pick \
             WHERE job_id = $1 AND attempt = $2 ORDER BY kind",
        )
        .bind(&self.job_id)
        .bind(attempt)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn job(&self) -> (String, i32, i16, Option<i64>, Option<String>, String) {
        sqlx::query_as(
            "SELECT state, attempt, credential_requeues, \
             round(extract(epoch FROM not_before) * 1000)::bigint, error, phase \
             FROM jobs WHERE job_id = $1",
        )
        .bind(&self.job_id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn limit_rows(&self) -> Vec<(i64, String)> {
        sqlx::query_as("SELECT credential_id, status FROM credential_limits ORDER BY credential_id")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    async fn limit_detail(&self) -> Vec<(i64, String, String, Option<i64>, String)> {
        sqlx::query_as(
            "SELECT credential_id, \"window\", status, \
             round(extract(epoch FROM reset_at) * 1000)::bigint, reason \
             FROM credential_limits ORDER BY credential_id, \"window\"",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn set_requeues(&self, n: i16) {
        sqlx::query("UPDATE jobs SET credential_requeues = $1")
            .bind(n)
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

async fn two_subs(pool: PgPool) -> World {
    world(
        pool,
        &[(SUB, OAT_A, None), (SUB, OAT_B, Some("second"))],
        None,
    )
    .await
}

#[sqlx::test]
async fn another_usable_member_requeues_with_not_before_now(pool: PgPool) {
    let w = two_subs(pool).await;
    assert_eq!(w.claim().await, Some(1));
    w.fetch(1).await;
    let a = w.credential(SUB, "default").await;
    assert_eq!(w.picks(1).await, vec![(a, SUB.wire_name().to_owned())]);
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS));
    w.report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    let (state, attempt, requeues, not_before, error, phase) = w.job().await;
    assert_eq!(state, "QUEUED");
    assert_eq!(attempt, 1);
    assert_eq!(requeues, 1);
    assert_eq!(not_before, Some(w.now_ms()));
    assert_eq!(error, None);
    assert_eq!(phase, "reported");
    assert_eq!(w.limit_rows().await, vec![(a, "exhausted".to_owned())]);
}

fn cooldown_ms() -> i64 {
    i64::try_from(COOLDOWN_BASE.as_millis()).unwrap()
}

#[sqlx::test]
async fn a_cooldown_without_reset_counts_from_receive_time_not_a_lagging_observed_at(pool: PgPool) {
    let w = world(pool, &[(SUB, OAT_A, None)], None).await;
    w.claim().await;
    w.fetch(1).await;
    let a = w.credential(SUB, "default").await;
    let now = w.now_ms();
    let lagging = LimitObservation::from_wire(
        &wire(SUB, LimitStatus::Exhausted, None, now - 10 * 60_000),
        w.clock.now(),
    )
    .unwrap();
    w.report(1, vec![lagging], None).await.unwrap();
    assert_eq!(
        w.limit_detail().await,
        vec![(
            a,
            "five_hour".to_owned(),
            "exhausted".to_owned(),
            Some(now + cooldown_ms()),
            "cooldown".to_owned()
        )]
    );
}

#[sqlx::test]
async fn a_limit_failure_with_no_blocking_observation_cools_the_picked_credential(pool: PgPool) {
    let w = two_subs(pool).await;
    w.claim().await;
    w.fetch(1).await;
    let a = w.credential(SUB, "default").await;
    let b = w.credential(SUB, "second").await;
    let now = w.now_ms();
    w.report(1, vec![], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    assert_eq!(
        w.limit_detail().await,
        vec![(
            a,
            "unknown".to_owned(),
            "exhausted".to_owned(),
            Some(now + cooldown_ms()),
            "cooldown".to_owned()
        )]
    );
    assert_eq!(w.job().await.0, "QUEUED");
    assert_eq!(w.claim().await, Some(2));
    w.fetch(2).await;
    assert_eq!(w.picks(2).await, vec![(b, SUB.wire_name().to_owned())]);
}

#[sqlx::test]
async fn a_limit_failure_with_only_a_non_blocking_observation_cools_the_picked_credential(
    pool: PgPool,
) {
    let w = two_subs(pool).await;
    w.claim().await;
    w.fetch(1).await;
    let a = w.credential(SUB, "default").await;
    let b = w.credential(SUB, "second").await;
    let now = w.now_ms();
    let warn = w.obs(SUB, LimitStatus::Warning, Some(HOUR_MS));
    w.report(1, vec![warn], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    let rows = w.limit_detail().await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].2, "warning");
    assert_eq!(
        rows[1],
        (
            a,
            "unknown".to_owned(),
            "exhausted".to_owned(),
            Some(now + cooldown_ms()),
            "cooldown".to_owned()
        )
    );
    assert_eq!(w.claim().await, Some(2));
    w.fetch(2).await;
    assert_eq!(w.picks(2).await, vec![(b, SUB.wire_name().to_owned())]);
}

#[sqlx::test]
async fn the_requeued_attempt_picks_afresh_without_sticky_carry_over(pool: PgPool) {
    let w = two_subs(pool).await;
    w.claim().await;
    w.fetch(1).await;
    let a = w.credential(SUB, "default").await;
    let b = w.credential(SUB, "second").await;
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS));
    w.report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    assert_eq!(w.claim().await, Some(2));
    w.fetch(2).await;
    assert_eq!(w.picks(2).await, vec![(b, SUB.wire_name().to_owned())]);
    assert_eq!(w.picks(1).await, vec![(a, SUB.wire_name().to_owned())]);
}

#[sqlx::test]
async fn no_usable_member_sets_not_before_to_the_earliest_reset_and_claim_waits(pool: PgPool) {
    let w = world(pool, &[(SUB, OAT_A, None)], None).await;
    w.claim().await;
    w.fetch(1).await;
    let reset = w.now_ms() + 2 * HOUR_MS;
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(2 * HOUR_MS));
    w.report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    let (state, _, requeues, not_before, _, _) = w.job().await;
    assert_eq!(
        (state.as_str(), requeues, not_before),
        ("QUEUED", 1, Some(reset))
    );
    w.clock.advance(Duration::from_millis(
        u64::try_from(2 * HOUR_MS - 1).unwrap(),
    ));
    assert_eq!(w.claim().await, None);
    assert_eq!(w.job().await.0, "QUEUED");
    w.clock.advance(Duration::from_millis(1));
    assert_eq!(w.claim().await, Some(2));
}

#[sqlx::test]
async fn a_wait_inside_the_cap_requeues(pool: PgPool) {
    let w = world(pool, &[(SUB, OAT_A, None)], None).await;
    w.claim().await;
    w.fetch(1).await;
    let wait = 24 * HOUR_MS - 60_000;
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(wait));
    w.report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    let (state, _, _, not_before, _, _) = w.job().await;
    assert_eq!(
        (state.as_str(), not_before),
        ("QUEUED", Some(w.now_ms() + wait))
    );
}

#[sqlx::test]
async fn a_wait_of_exactly_the_cap_requeues(pool: PgPool) {
    let w = world(pool, &[(SUB, OAT_A, None)], None).await;
    w.claim().await;
    w.fetch(1).await;
    let wait = i64::try_from(MAX_EXHAUSTED_WAIT.as_millis()).unwrap();
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(wait));
    w.report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    assert_eq!(w.job().await.0, "QUEUED");
}

#[sqlx::test]
async fn a_wait_past_the_cap_fails(pool: PgPool) {
    let w = world(pool, &[(SUB, OAT_A, None)], None).await;
    w.claim().await;
    w.fetch(1).await;
    let wait = 24 * HOUR_MS + 1_000;
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(wait));
    w.report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    let (state, _, requeues, not_before, error, _) = w.job().await;
    assert_eq!(state, "FAILED");
    assert_eq!(requeues, 0);
    assert_eq!(not_before, None);
    assert_eq!(error.as_deref(), Some(ERR_NO_USABLE));
    assert_eq!(w.limit_rows().await.len(), 1);
}

#[sqlx::test]
async fn a_shrunk_wait_cap_fails_one_millisecond_past_it(pool: PgPool) {
    let w = world(
        pool,
        &[(SUB, OAT_A, None)],
        Some((MAX_CREDENTIAL_REQUEUES, Duration::from_millis(1_000))),
    )
    .await;
    w.claim().await;
    w.fetch(1).await;
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(1_001));
    w.report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    assert_eq!(w.job().await.0, "FAILED");
}

#[sqlx::test]
async fn every_member_disabled_fails_at_once(pool: PgPool) {
    let w = two_subs(pool).await;
    let b = w.credential(SUB, "second").await;
    w.creds
        .record_limits(w.alice, b, None, &[w.obs(SUB, LimitStatus::Disabled, None)])
        .await
        .unwrap();
    w.claim().await;
    w.fetch(1).await;
    let off = w.obs(SUB, LimitStatus::Disabled, None);
    w.report(1, vec![off], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    let (state, _, requeues, not_before, error, _) = w.job().await;
    assert_eq!(state, "FAILED");
    assert_eq!(requeues, 0);
    assert_eq!(not_before, None);
    assert_eq!(error.as_deref(), Some(ERR_NO_USABLE));
}

#[sqlx::test]
async fn one_disabled_and_one_resetting_member_requeues_at_the_reset(pool: PgPool) {
    let w = two_subs(pool).await;
    let b = w.credential(SUB, "second").await;
    w.creds
        .record_limits(
            w.alice,
            b,
            None,
            &[w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS))],
        )
        .await
        .unwrap();
    w.claim().await;
    w.fetch(1).await;
    let off = w.obs(SUB, LimitStatus::Disabled, None);
    w.report(1, vec![off], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    let (state, _, _, not_before, _, _) = w.job().await;
    assert_eq!(
        (state.as_str(), not_before),
        ("QUEUED", Some(w.now_ms() + HOUR_MS))
    );
}

#[sqlx::test]
async fn the_requeue_below_the_cap_still_requeues(pool: PgPool) {
    let w = two_subs(pool).await;
    w.set_requeues(MAX_CREDENTIAL_REQUEUES - 1).await;
    w.claim().await;
    w.fetch(1).await;
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS));
    w.report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    let (state, _, requeues, _, _, _) = w.job().await;
    assert_eq!(
        (state.as_str(), requeues),
        ("QUEUED", MAX_CREDENTIAL_REQUEUES)
    );
}

#[sqlx::test]
async fn the_fourth_limit_failure_stays_failed(pool: PgPool) {
    let w = two_subs(pool).await;
    w.set_requeues(MAX_CREDENTIAL_REQUEUES).await;
    w.claim().await;
    w.fetch(1).await;
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS));
    w.report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    let (state, _, requeues, not_before, error, _) = w.job().await;
    assert_eq!(state, "FAILED");
    assert_eq!(requeues, MAX_CREDENTIAL_REQUEUES);
    assert_eq!(not_before, None);
    assert_eq!(error.as_deref(), Some(ERR_LIMITS_EXHAUSTED));
    assert_eq!(w.limit_rows().await.len(), 1);
}

#[sqlx::test]
async fn a_shrunk_requeue_cap_fails_the_second_limit_failure(pool: PgPool) {
    let w = world(
        pool,
        &[(SUB, OAT_A, None), (SUB, OAT_B, Some("second"))],
        Some((1, MAX_EXHAUSTED_WAIT)),
    )
    .await;
    w.claim().await;
    w.fetch(1).await;
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS));
    w.report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    assert_eq!(w.job().await.0, "QUEUED");
    assert_eq!(w.claim().await, Some(2));
    w.fetch(2).await;
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS));
    w.report(2, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    let (state, _, requeues, _, error, _) = w.job().await;
    assert_eq!((state.as_str(), requeues), ("FAILED", 1));
    assert_eq!(error.as_deref(), Some(ERR_LIMITS_EXHAUSTED));
    assert_eq!(w.limit_rows().await.len(), 2);
}

#[sqlx::test]
async fn a_failure_without_the_limit_class_records_limits_and_stays_failed(pool: PgPool) {
    let w = two_subs(pool).await;
    w.claim().await;
    w.fetch(1).await;
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS));
    w.report(1, vec![hit], None).await.unwrap();
    let (state, _, requeues, _, error, _) = w.job().await;
    assert_eq!((state.as_str(), requeues), ("FAILED", 0));
    assert_eq!(error.as_deref(), Some(BOX_ERROR));
    assert_eq!(w.limit_rows().await.len(), 1);
}

#[sqlx::test]
async fn a_cancel_requested_job_is_not_requeued(pool: PgPool) {
    let w = two_subs(pool).await;
    w.claim().await;
    w.fetch(1).await;
    sqlx::query("UPDATE jobs SET cancel_requested = true")
        .execute(&w.pool)
        .await
        .unwrap();
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS));
    w.report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    assert_eq!(w.job().await.0, "FAILED");
}

#[sqlx::test]
async fn a_failed_limit_write_rolls_back_the_report_and_the_requeue(pool: PgPool) {
    let w = two_subs(pool).await;
    w.claim().await;
    w.fetch(1).await;
    sqlx::query(
        "CREATE FUNCTION fail_limit_event() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'injected'; END $$",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_limit_event BEFORE INSERT ON credential_limit_events \
         FOR EACH ROW EXECUTE FUNCTION fail_limit_event()",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS));
    let err = w
        .report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Database(_)));
    let (state, _, requeues, not_before, error, phase) = w.job().await;
    assert_eq!(state, "RUNNING");
    assert_eq!(requeues, 0);
    assert_eq!(not_before, None);
    assert_eq!(error, None);
    assert_ne!(phase, "reported");
    assert_eq!(w.limit_rows().await, Vec::new());
}

#[sqlx::test]
async fn a_repick_after_the_api_keys_are_removed_leaves_only_the_subscription_row(pool: PgPool) {
    let w = world(pool, &[(SUB, OAT_A, None), (API, ANT, None)], None).await;
    let sub = w.credential(SUB, "default").await;
    let api = w.credential(API, "default").await;
    w.creds
        .record_limits(
            w.alice,
            sub,
            None,
            &[w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS))],
        )
        .await
        .unwrap();
    w.claim().await;
    w.fetch(1).await;
    assert_eq!(w.picks(1).await, vec![(api, API.wire_name().to_owned())]);
    sqlx::query("UPDATE credentials SET tombstoned_at = now() WHERE kind = $1")
        .bind(API.wire_name())
        .execute(&w.pool)
        .await
        .unwrap();
    w.clock
        .advance(Duration::from_millis(u64::try_from(HOUR_MS).unwrap()));
    w.fetch(1).await;
    assert_eq!(w.picks(1).await, vec![(sub, SUB.wire_name().to_owned())]);
}

#[sqlx::test]
async fn a_requeued_attempt_stores_its_transcript_from_seq_one(pool: PgPool) {
    let w = two_subs(pool).await;
    assert_eq!(w.claim().await, Some(1));
    w.fetch(1).await;
    let first = w
        .send(
            w.chunks_request(1, &[(1, "old one"), (2, "old two"), (3, "old three")]),
            vec![],
            None,
        )
        .await;
    assert_eq!(first.acked_through_seq, 3);
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS));
    w.report(1, vec![hit], Some(ErrorClass::CredentialLimit))
        .await
        .unwrap();
    assert_eq!(w.claim().await, Some(2));
    w.fetch(2).await;
    let fresh = "f".repeat(100);
    let reply = w
        .send(w.chunks_request(2, &[(1, &fresh)]), vec![], None)
        .await;
    assert_eq!(reply.acked_through_seq, 1);
    let stored: Vec<(i64, String)> =
        sqlx::query_as("SELECT seq, chunk FROM job_transcript WHERE job_id = $1 ORDER BY seq")
            .bind(&w.job_id)
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(stored, vec![(1, fresh.clone())]);
    let bytes: i64 = sqlx::query_scalar("SELECT transcript_bytes FROM jobs WHERE job_id = $1")
        .bind(&w.job_id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(bytes, i64::try_from(fresh.len()).unwrap());
}

#[sqlx::test]
async fn a_requeue_clears_every_per_attempt_row_and_column(pool: PgPool) {
    let w = two_subs(pool).await;
    assert_eq!(w.claim().await, Some(1));
    w.fetch(1).await;
    w.send(
        w.chunks_request(1, &[(1, "old one"), (2, "old two")]),
        vec![],
        None,
    )
    .await;
    for seed in [
        "UPDATE job_transcript SET truncated = true WHERE job_id = $1 AND seq = 2",
        "UPDATE jobs SET ci_state = 'failure', ci_checked_at = now(), \
         ci_url = 'https://ci.example/run/1' WHERE job_id = $1",
        "INSERT INTO job_ci_log (job_id, log) VALUES ($1, 'old log')",
        "INSERT INTO job_event (job_id, seq, ts_ms, kind) VALUES ($1, 1, 1, 'phase')",
        "INSERT INTO job_summary (job_id, complete, missing) VALUES ($1, true, '{}')",
        "INSERT INTO job_timing (job_id, wall_ms, api_wait_ms, tool_ms, shell_ms, idle_ms, \
         overhead_ms) VALUES ($1, 1, 0, 0, 0, 1, 0)",
        "INSERT INTO job_timing_spans (job_id, seq, kind, start_ms, end_ms, name) \
         VALUES ($1, 0, 'api', 0, 1, 'api')",
        "INSERT INTO job_shell_commands (job_id, seq, id, command, background, started_ms, \
         duration_ms, log, log_truncated) VALUES ($1, 0, 'c1', 'ls', false, 0, 0, '', false)",
        "INSERT INTO job_shell_log_chunks (job_id, command_id, seq, bytes, status) \
         VALUES ($1, 'c1', 0, 'x', 'done')",
    ] {
        sqlx::query(seed)
            .bind(&w.job_id)
            .execute(&w.pool)
            .await
            .unwrap();
    }
    let mut failed = w.chunks_request(1, &[]);
    failed.terminal_state = Some(JobState::Failed.into());
    failed.error = Some(BOX_ERROR.to_owned());
    failed.pr_url = Some("https://github.com/org/repo/pull/1".to_owned());
    let hit = w.obs(SUB, LimitStatus::Exhausted, Some(HOUR_MS));
    w.send(failed, vec![hit], Some(ErrorClass::CredentialLimit))
        .await;
    assert_eq!(w.job().await.0, "QUEUED");
    assert_eq!(
        w.count("SELECT count(*) FROM job_transcript WHERE job_id = $1")
            .await,
        0,
        "transcript rows"
    );
    assert_eq!(
        w.count("SELECT count(*) FROM job_transcript WHERE job_id = $1 AND truncated")
            .await,
        0,
        "truncation marker"
    );
    assert_eq!(
        w.count("SELECT transcript_bytes FROM jobs WHERE job_id = $1")
            .await,
        0,
        "transcript_bytes"
    );
    assert_eq!(
        w.count("SELECT count(*) FROM jobs WHERE job_id = $1 AND pr_url IS NOT NULL")
            .await,
        0,
        "pr_url"
    );
    assert_eq!(
        w.count("SELECT count(*) FROM jobs WHERE job_id = $1 AND ci_state IS NOT NULL")
            .await,
        0,
        "ci_state"
    );
    assert_eq!(
        w.count("SELECT count(*) FROM jobs WHERE job_id = $1 AND ci_checked_at IS NOT NULL")
            .await,
        0,
        "ci_checked_at"
    );
    assert_eq!(
        w.count("SELECT count(*) FROM jobs WHERE job_id = $1 AND ci_url IS NOT NULL")
            .await,
        0,
        "ci_url"
    );
    for (query, what) in [
        (
            "SELECT count(*) FROM job_ci_log WHERE job_id = $1",
            "job_ci_log",
        ),
        (
            "SELECT count(*) FROM job_event WHERE job_id = $1",
            "job_event",
        ),
        (
            "SELECT count(*) FROM job_summary WHERE job_id = $1",
            "job_summary",
        ),
        (
            "SELECT count(*) FROM job_timing WHERE job_id = $1",
            "job_timing",
        ),
        (
            "SELECT count(*) FROM job_timing_spans WHERE job_id = $1",
            "job_timing_spans",
        ),
        (
            "SELECT count(*) FROM job_shell_commands WHERE job_id = $1",
            "job_shell_commands",
        ),
        (
            "SELECT count(*) FROM job_shell_log_chunks WHERE job_id = $1",
            "job_shell_log_chunks",
        ),
    ] {
        assert_eq!(w.count(query).await, 0, "{what}");
    }
    assert_eq!(
        w.count("SELECT count(*) FROM credential_limit_events WHERE job_id = $1")
            .await,
        1,
        "limit events stay"
    );
    assert_eq!(
        w.count("SELECT count(*) FROM job_credential_pick WHERE job_id = $1")
            .await,
        1,
        "pick rows stay"
    );
}
