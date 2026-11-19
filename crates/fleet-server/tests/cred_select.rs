//! Credential selection under the pool row lock and `job_credential_pick` schema guards
//! (ADR-0086). Needs a Postgres superuser URL in `DATABASE_URL`, which `#[sqlx::test]` reads.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use fleet_core::credential::{CredentialKind, CredentialShape, Secret};
use fleet_core::pool::CredentialLabel;
use fleet_server::cred::FileSealer;
use fleet_server::cred::clock::ManualClock;
use fleet_server::cred::store::{CredentialStore, ERR_NO_USABLE, StoreError};
use sqlx::PgPool;

const SUB: CredentialKind = CredentialKind::ClaudeSubscriptionToken;
const NOW_MS: u64 = 1_800_000_000_000;
const MINUTE_MS: i64 = 60_000;
const JOB: &str = "job-1";

static KEY_FILES: AtomicUsize = AtomicUsize::new(0);

fn now() -> i64 {
    i64::try_from(NOW_MS).unwrap()
}

fn creds(pool: &PgPool) -> CredentialStore {
    let path = std::env::temp_dir().join(format!(
        "fleet-cred-select-{}-{}.keys",
        std::process::id(),
        KEY_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    CredentialStore::new(pool.clone(), Arc::new(sealer.unwrap()))
}

async fn user(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn job(pool: &PgPool, user_id: i64, job_id: &str) {
    sqlx::query(
        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, user_id) \
         VALUES ($1, 'p', 'https://github.com/o/r', 'main', 'swarm/x', false, $2)",
    )
    .bind(job_id)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
}

struct Fixture {
    pool: PgPool,
    clock: ManualClock,
    store: CredentialStore,
    user_id: i64,
}

async fn fixture(pool: PgPool) -> Fixture {
    let store = creds(&pool);
    let user_id = user(&pool, "alice").await;
    job(&pool, user_id, JOB).await;
    Fixture {
        pool,
        clock: ManualClock::at_ms(NOW_MS),
        store,
        user_id,
    }
}

impl Fixture {
    async fn put(&self, label: &str) -> i64 {
        self.put_for(self.user_id, label).await
    }

    async fn put_for(&self, user_id: i64, label: &str) -> i64 {
        let label = CredentialLabel::new(label).unwrap();
        self.store
            .put_labelled(
                user_id,
                "",
                SUB,
                Some(&label),
                CredentialShape::StaticSecret,
                Secret::new(format!("sk-ant-oat01-{label}bcdefghijklmnopqrstuvwxyz")),
                None,
                None,
            )
            .await
            .unwrap()
            .id
    }

    async fn exec(&self, sql: &'static str, id: i64, value: Option<i64>) {
        sqlx::query(sql)
            .bind(id)
            .bind(value)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn priority(&self, id: i64, priority: i64) {
        self.exec(
            "UPDATE credentials SET priority = $2::bigint::smallint WHERE id = $1",
            id,
            Some(priority),
        )
        .await;
    }

    async fn picked_at(&self, id: i64, ms: i64) {
        self.exec(
            "UPDATE credentials SET last_picked_at = to_timestamp($2::bigint / 1000.0) WHERE id = $1",
            id,
            Some(ms),
        )
        .await;
    }

    async fn expires(&self, id: i64, ms: i64) {
        self.exec(
            "UPDATE credentials SET expires_at = to_timestamp($2::bigint / 1000.0) WHERE id = $1",
            id,
            Some(ms),
        )
        .await;
    }

    async fn tombstone(&self, id: i64) {
        self.exec(
            "UPDATE credentials SET tombstoned_at = now() WHERE id = $1 AND $2::bigint IS NULL",
            id,
            None,
        )
        .await;
    }

    async fn limit(
        &self,
        id: i64,
        window: &str,
        status: &str,
        utilization: Option<i32>,
        reset_ms: Option<i64>,
    ) {
        sqlx::query(
            "INSERT INTO credential_limits (credential_id, \"window\", status, utilization, \
             reset_at, observed_at, source, reason) \
             VALUES ($1, $2, $3, $4, to_timestamp($5::bigint / 1000.0), now(), 'header', 'none')",
        )
        .bind(id)
        .bind(window)
        .bind(status)
        .bind(utilization)
        .bind(reset_ms)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn select(&self) -> Result<i64, StoreError> {
        self.select_attempt(0).await
    }

    async fn select_attempt(&self, attempt: i32) -> Result<i64, StoreError> {
        self.store
            .select_for_job(JOB, attempt, SUB, &self.clock)
            .await
    }

    async fn last_picked(&self, id: i64) -> Option<i64> {
        sqlx::query_scalar(
            "SELECT (extract(epoch FROM last_picked_at) * 1000)::bigint FROM credentials WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn picks(&self) -> Vec<(String, i32, String, i64)> {
        picks(&self.pool).await
    }
}

async fn picks(pool: &PgPool) -> Vec<(String, i32, String, i64)> {
    sqlx::query_as(
        "SELECT job_id, attempt, kind, credential_id FROM job_credential_pick \
         ORDER BY job_id, attempt, kind",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn pick(id: i64, attempt: i32) -> (String, i32, String, i64) {
    (JOB.to_owned(), attempt, SUB.wire_name().to_owned(), id)
}

fn earliest(got: &Result<i64, StoreError>) -> Option<i64> {
    assert!(
        matches!(got, Err(StoreError::NoUsable { .. })),
        "expected NoUsable, got {got:?}"
    );
    match got {
        Err(StoreError::NoUsable {
            earliest_reset_ms, ..
        }) => *earliest_reset_ms,
        _ => None,
    }
}

#[sqlx::test]
async fn the_only_member_is_picked_and_the_pick_written(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    assert_eq!(f.select().await.unwrap(), a);
    assert_eq!(f.picks().await, vec![pick(a, 0)]);
    assert_eq!(f.last_picked(a).await, Some(now()));
}

#[sqlx::test]
async fn order_lower_priority_decides(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    f.priority(a, 200).await;
    f.priority(b, 100).await;
    f.limit(b, "five_hour", "ok", Some(9_000), None).await;
    f.picked_at(b, now() - MINUTE_MS).await;
    assert_eq!(f.select().await.unwrap(), b);
}

#[sqlx::test]
async fn order_lowest_max_utilization_decides(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    f.limit(a, "five_hour", "ok", Some(0), None).await;
    f.limit(a, "seven_day", "warning", Some(6_000), None).await;
    f.limit(b, "five_hour", "warning", Some(5_000), None).await;
    f.picked_at(b, now() - MINUTE_MS).await;
    assert_eq!(f.select().await.unwrap(), b);
}

#[sqlx::test]
async fn order_counts_unknown_utilization_as_zero(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    f.limit(a, "five_hour", "ok", Some(1), None).await;
    f.limit(b, "five_hour", "ok", None, None).await;
    f.picked_at(b, now() - MINUTE_MS).await;
    assert_eq!(f.select().await.unwrap(), b);
}

#[sqlx::test]
async fn order_oldest_last_picked_decides(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    f.picked_at(a, now() - MINUTE_MS).await;
    f.picked_at(b, now() - 2 * MINUTE_MS).await;
    assert_eq!(f.select().await.unwrap(), b);
}

#[sqlx::test]
async fn order_never_picked_counts_as_oldest(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    f.picked_at(a, now() - MINUTE_MS).await;
    assert_eq!(f.select().await.unwrap(), b);
}

#[sqlx::test]
async fn order_lowest_id_decides(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    f.picked_at(a, now() - MINUTE_MS).await;
    f.picked_at(b, now() - MINUTE_MS).await;
    assert!(a < b);
    assert_eq!(f.select().await.unwrap(), a);
}

async fn preferred_and_fallback(f: &Fixture) -> (i64, i64) {
    let a = f.put("a").await;
    let b = f.put("b").await;
    f.priority(a, 1).await;
    (a, b)
}

#[sqlx::test]
async fn usable_excludes_a_tombstoned_member(pool: PgPool) {
    let f = fixture(pool).await;
    let (a, b) = preferred_and_fallback(&f).await;
    f.tombstone(a).await;
    assert_eq!(f.select().await.unwrap(), b);
}

#[sqlx::test]
async fn usable_excludes_a_member_expiring_now(pool: PgPool) {
    let f = fixture(pool).await;
    let (a, b) = preferred_and_fallback(&f).await;
    f.expires(a, now()).await;
    assert_eq!(f.select().await.unwrap(), b);
}

#[sqlx::test]
async fn usable_keeps_a_member_expiring_after_now(pool: PgPool) {
    let f = fixture(pool).await;
    let (a, _) = preferred_and_fallback(&f).await;
    f.expires(a, now() + 1).await;
    assert_eq!(f.select().await.unwrap(), a);
}

#[sqlx::test]
async fn usable_excludes_a_member_with_any_disabled_window(pool: PgPool) {
    let f = fixture(pool).await;
    let (a, b) = preferred_and_fallback(&f).await;
    f.limit(a, "five_hour", "ok", Some(0), None).await;
    f.limit(a, "balance", "disabled", None, None).await;
    assert_eq!(f.select().await.unwrap(), b);
}

#[sqlx::test]
async fn usable_excludes_exhausted_with_reset_after_now(pool: PgPool) {
    let f = fixture(pool).await;
    let (a, b) = preferred_and_fallback(&f).await;
    f.limit(a, "five_hour", "exhausted", Some(10_000), Some(now() + 1))
        .await;
    assert_eq!(f.select().await.unwrap(), b);
}

#[sqlx::test]
async fn usable_keeps_exhausted_with_reset_at_now(pool: PgPool) {
    let f = fixture(pool).await;
    let (a, _) = preferred_and_fallback(&f).await;
    f.limit(a, "five_hour", "exhausted", Some(10_000), Some(now()))
        .await;
    assert_eq!(f.select().await.unwrap(), a);
}

#[sqlx::test]
async fn usable_excludes_exhausted_with_no_reset(pool: PgPool) {
    let f = fixture(pool).await;
    let (a, b) = preferred_and_fallback(&f).await;
    f.limit(a, "five_hour", "exhausted", None, None).await;
    assert_eq!(f.select().await.unwrap(), b);
}

#[sqlx::test]
async fn another_users_member_is_never_picked(pool: PgPool) {
    let f = fixture(pool).await;
    let bob = user(&f.pool, "bob").await;
    let theirs = f.put_for(bob, "a").await;
    f.priority(theirs, 1).await;
    let mine = f.put("b").await;
    assert_eq!(f.select().await.unwrap(), mine);
}

#[sqlx::test]
async fn sticky_pick_is_returned_while_usable(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    assert_eq!(f.select().await.unwrap(), a);
    f.priority(b, 1).await;
    f.clock.advance(Duration::from_secs(60));
    assert_eq!(f.select().await.unwrap(), a);
    assert_eq!(f.picks().await, vec![pick(a, 0)]);
    assert_eq!(f.last_picked(a).await, Some(now()));
    assert_eq!(f.last_picked(b).await, None);
}

#[sqlx::test]
async fn sticky_pick_is_replaced_when_no_longer_usable(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    assert_eq!(f.select().await.unwrap(), a);
    f.clock.advance(Duration::from_secs(60));
    f.limit(
        a,
        "five_hour",
        "exhausted",
        None,
        Some(now() + 2 * MINUTE_MS),
    )
    .await;
    assert_eq!(f.select().await.unwrap(), b);
    assert_eq!(f.picks().await, vec![pick(b, 0)]);
    assert_eq!(f.last_picked(b).await, Some(now() + MINUTE_MS));
}

#[sqlx::test]
async fn sticky_pick_is_per_attempt(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    assert_eq!(f.select_attempt(0).await.unwrap(), a);
    f.priority(b, 1).await;
    assert_eq!(f.select_attempt(1).await.unwrap(), b);
    assert_eq!(f.picks().await, vec![pick(a, 0), pick(b, 1)]);
}

#[sqlx::test]
async fn no_usable_reports_the_earliest_member_reset(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    let disabled = f.put("c").await;
    let expired = f.put("d").await;
    let tombstoned = f.put("e").await;
    f.limit(
        a,
        "five_hour",
        "exhausted",
        None,
        Some(now() + 5 * MINUTE_MS),
    )
    .await;
    f.limit(
        a,
        "seven_day",
        "exhausted",
        None,
        Some(now() + 20 * MINUTE_MS),
    )
    .await;
    f.limit(
        b,
        "five_hour",
        "exhausted",
        None,
        Some(now() + 15 * MINUTE_MS),
    )
    .await;
    f.limit(
        disabled,
        "five_hour",
        "exhausted",
        None,
        Some(now() + MINUTE_MS),
    )
    .await;
    f.limit(disabled, "balance", "disabled", None, None).await;
    f.limit(
        expired,
        "five_hour",
        "exhausted",
        None,
        Some(now() + MINUTE_MS),
    )
    .await;
    f.expires(expired, now()).await;
    f.limit(
        tombstoned,
        "five_hour",
        "exhausted",
        None,
        Some(now() + MINUTE_MS),
    )
    .await;
    f.tombstone(tombstoned).await;
    let got = f.select().await;
    assert!(got.as_ref().is_err_and(|e| e.to_string() == ERR_NO_USABLE));
    assert!(
        got.as_ref()
            .is_err_and(|e| e.code() == tonic::Code::FailedPrecondition)
    );
    assert_eq!(earliest(&got), Some(now() + 15 * MINUTE_MS));
    assert_eq!(f.picks().await, vec![]);
}

#[sqlx::test]
async fn no_usable_with_a_member_stuck_without_reset_reports_none(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    f.limit(a, "five_hour", "exhausted", None, None).await;
    f.limit(a, "seven_day", "exhausted", None, Some(now() + MINUTE_MS))
        .await;
    assert_eq!(earliest(&f.select().await), None);
}

#[sqlx::test]
async fn no_usable_with_every_member_disabled_reports_none(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    f.limit(a, "five_hour", "disabled", None, None).await;
    f.limit(b, "five_hour", "exhausted", None, Some(now() + MINUTE_MS))
        .await;
    f.limit(b, "balance", "disabled", None, None).await;
    assert_eq!(earliest(&f.select().await), None);
    assert_eq!(f.picks().await, vec![]);
}

#[sqlx::test]
async fn no_usable_with_no_member_reports_none(pool: PgPool) {
    let f = fixture(pool).await;
    assert_eq!(earliest(&f.select().await), None);
    assert_eq!(f.picks().await, vec![]);
}

#[sqlx::test]
async fn an_unknown_job_is_not_found(pool: PgPool) {
    let f = fixture(pool).await;
    f.put("a").await;
    let got = f.store.select_for_job("job-x", 0, SUB, &f.clock).await;
    assert!(matches!(got, Err(StoreError::NotFound)));
    assert_eq!(f.picks().await, vec![]);
}

#[sqlx::test]
async fn a_forge_kind_is_not_found(pool: PgPool) {
    let f = fixture(pool).await;
    let got = f
        .store
        .select_for_job(JOB, 0, CredentialKind::GithubPat, &f.clock)
        .await;
    assert!(matches!(got, Err(StoreError::NotFound)));
    assert_eq!(f.picks().await, vec![]);
}

#[sqlx::test]
async fn selection_waits_for_the_pool_row_and_sees_the_holders_write(pool: PgPool) {
    let f = fixture(pool).await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    let mut hold = f.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM credential_pools WHERE user_id = $1 AND kind = $2 FOR UPDATE")
        .bind(f.user_id)
        .bind(SUB.wire_name())
        .execute(&mut *hold)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO credential_limits (credential_id, \"window\", status, reset_at, observed_at, \
         source, reason) VALUES ($1, 'five_hour', 'exhausted', \
         to_timestamp($2::bigint / 1000.0), now(), 'header', 'usage_limit')",
    )
    .bind(a)
    .bind(now() + MINUTE_MS)
    .execute(&mut *hold)
    .await
    .unwrap();
    let store = f.store.clone();
    let task = tokio::spawn(async move {
        let clock = ManualClock::at_ms(NOW_MS);
        store.select_for_job(JOB, 0, SUB, &clock).await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !task.is_finished(),
        "selection did not wait for the pool row"
    );
    hold.commit().await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.unwrap(), b);
}

#[sqlx::test]
async fn two_concurrent_jobs_pick_distinct_members(pool: PgPool) {
    let f = fixture(pool).await;
    job(&f.pool, f.user_id, "job-2").await;
    let a = f.put("a").await;
    let b = f.put("b").await;
    let run = |job_id: &'static str| {
        let store = f.store.clone();
        tokio::spawn(async move {
            let clock = ManualClock::at_ms(NOW_MS);
            store.select_for_job(job_id, 0, SUB, &clock).await
        })
    };
    let (one, two) = (run(JOB), run("job-2"));
    let both = tokio::time::timeout(Duration::from_secs(5), async {
        (one.await.unwrap().unwrap(), two.await.unwrap().unwrap())
    })
    .await
    .unwrap();
    let mut got: [i64; 2] = both.into();
    got.sort_unstable();
    assert_eq!(got, [a, b]);
}

const RAW_PICK: &str = "INSERT INTO job_credential_pick (job_id, attempt, kind, credential_id) VALUES ($1, $2, $3, $4)";

async fn insert_pick(
    pool: &PgPool,
    job_id: &str,
    attempt: i32,
    kind: &str,
    credential_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(RAW_PICK)
        .bind(job_id)
        .bind(attempt)
        .bind(kind)
        .bind(credential_id)
        .execute(pool)
        .await
        .map(|_| ())
}

async fn pick_snapshot(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT to_jsonb(p)::text FROM job_credential_pick p ORDER BY job_id, attempt, kind",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn db_error(err: &sqlx::Error) -> (Option<String>, Option<String>) {
    let db = err.as_database_error().unwrap();
    (
        db.code().map(std::borrow::Cow::into_owned),
        db.constraint().map(str::to_owned),
    )
}

async fn pick_refused(
    pool: PgPool,
    bad: (&str, i32, &str, Option<i64>),
    code: &str,
    constraint: &str,
) {
    let f = fixture(pool).await;
    let id = f.put("a").await;
    insert_pick(&f.pool, JOB, 0, SUB.wire_name(), id)
        .await
        .unwrap();
    let before = pick_snapshot(&f.pool).await;
    let err = insert_pick(&f.pool, bad.0, bad.1, bad.2, bad.3.unwrap_or(id))
        .await
        .unwrap_err();
    assert_eq!(
        db_error(&err),
        (Some(code.to_owned()), Some(constraint.to_owned()))
    );
    assert_eq!(pick_snapshot(&f.pool).await, before);
}

#[sqlx::test]
async fn pick_positive_control_accepts_every_agent_kind_and_attempt_zero(pool: PgPool) {
    let f = fixture(pool).await;
    let id = f.put("a").await;
    for (n, kind) in [
        "anthropic_api_key",
        "claude_subscription_token",
        "codex_api_key",
        "kimi_membership_key",
        "kimi_platform_key",
    ]
    .into_iter()
    .enumerate()
    {
        insert_pick(&f.pool, JOB, i32::try_from(n).unwrap(), kind, id)
            .await
            .unwrap();
    }
    assert_eq!(pick_snapshot(&f.pool).await.len(), 5);
}

#[sqlx::test]
async fn pick_attempt_check_refuses_a_negative_attempt(pool: PgPool) {
    pick_refused(
        pool,
        (JOB, -1, SUB.wire_name(), None),
        "23514",
        "job_credential_pick_attempt_check",
    )
    .await;
}

#[sqlx::test]
async fn pick_kind_check_refuses_a_forge_kind(pool: PgPool) {
    pick_refused(
        pool,
        (JOB, 1, "github_pat", None),
        "23514",
        "job_credential_pick_kind_check",
    )
    .await;
}

#[sqlx::test]
async fn pick_kind_check_refuses_a_case_variant(pool: PgPool) {
    pick_refused(
        pool,
        (JOB, 1, "Claude_Subscription_Token", None),
        "23514",
        "job_credential_pick_kind_check",
    )
    .await;
}

#[sqlx::test]
async fn pick_job_fkey_refuses_an_unknown_job(pool: PgPool) {
    pick_refused(
        pool,
        ("job-x", 1, SUB.wire_name(), None),
        "23503",
        "job_credential_pick_job_id_fkey",
    )
    .await;
}

#[sqlx::test]
async fn pick_credential_fkey_refuses_an_unknown_credential(pool: PgPool) {
    pick_refused(
        pool,
        (JOB, 1, SUB.wire_name(), Some(i64::MAX)),
        "23503",
        "job_credential_pick_credential_id_fkey",
    )
    .await;
}

#[sqlx::test]
async fn pick_primary_key_refuses_a_second_row_for_one_attempt_and_kind(pool: PgPool) {
    pick_refused(
        pool,
        (JOB, 0, SUB.wire_name(), None),
        "23505",
        "job_credential_pick_pkey",
    )
    .await;
}
