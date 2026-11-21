//! Credential limit observation, limit Clock and limit state store tests (ADR-0086). The store
//! tests need a Postgres superuser URL in `DATABASE_URL`, which `#[sqlx::test]` reads.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_core::credential::{CredentialKind, CredentialShape, Secret};
use fleet_core::pool::{
    COOLDOWN_BASE, COOLDOWN_CAP, LimitReason, LimitSource, LimitStatus, MAX_LIMIT_OBSERVATIONS,
    MAX_RESET_AHEAD, MAX_UTILIZATION_BP, Window,
};
use fleet_proto::v1::{self, CredentialLimitObservation};
use fleet_server::cred::FileSealer;
use fleet_server::cred::clock::{Clock, ManualClock, SystemClock, unix_ms};
use fleet_server::cred::limit::{
    LimitError, LimitObservation, MAX_OBSERVED_AGE, REASON_KIND, REASON_LIMIT, REASON_OBSERVED_AT,
    REASON_REASON, REASON_REMAINING, REASON_RESET_AT, REASON_SOURCE, REASON_STATUS,
    REASON_TOO_MANY, REASON_UTILIZATION, REASON_WINDOW, parse_report, parse_report_capped,
};
use fleet_server::cred::store::{
    CredentialStore, PRIOR_HITS, STREAK_SCAN_CAP, StoreError, cooldown_for,
};
use sqlx::PgPool;

const RECEIVED_MS: u64 = 1_800_000_000_000;

fn received() -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(RECEIVED_MS)
}

fn ahead_ms() -> u64 {
    u64::try_from(MAX_RESET_AHEAD.as_millis()).unwrap_or(u64::MAX)
}

fn good() -> CredentialLimitObservation {
    CredentialLimitObservation {
        kind: CredentialKind::ClaudeSubscriptionToken
            .wire_name()
            .to_owned(),
        window: v1::LimitWindow::FiveHour as i32,
        status: v1::LimitStatus::Exhausted as i32,
        remaining: Some(0),
        limit: Some(1000),
        utilization_bp: Some(10_000),
        reset_at_ms: Some(RECEIVED_MS + 60_000),
        observed_at_ms: RECEIVED_MS - 1_000,
        source: v1::LimitSource::Header as i32,
        reason: v1::LimitReason::UsageLimit as i32,
    }
}

fn refused(wire: &CredentialLimitObservation, want: LimitError, reason: &str) {
    let got = LimitObservation::from_wire(wire, received());
    assert_eq!(got, Err(want));
    assert_eq!(want.reason(), reason);
    assert_eq!(want.to_string(), reason);
}

#[test]
fn positive_control_accepts_every_field() {
    let obs = LimitObservation::from_wire(&good(), received());
    let want_reset = i64::try_from(RECEIVED_MS + 60_000).ok();
    let want_observed = i64::try_from(RECEIVED_MS - 1_000).ok();
    assert!(obs.is_ok_and(|o| {
        o.kind() == CredentialKind::ClaudeSubscriptionToken
            && o.window() == Window::FiveHour
            && o.status() == LimitStatus::Exhausted
            && o.remaining() == Some(0)
            && o.limit() == Some(1000)
            && o.utilization_bp() == Some(10_000)
            && o.reset_at_ms() == want_reset
            && Some(o.observed_at_ms()) == want_observed
            && o.source() == LimitSource::Header
            && o.reason() == LimitReason::UsageLimit
    }));
}

#[test]
fn optional_fields_absent_are_accepted() {
    let wire = CredentialLimitObservation {
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms: None,
        ..good()
    };
    let obs = LimitObservation::from_wire(&wire, received());
    assert!(obs.is_ok_and(|o| o.remaining().is_none()
        && o.limit().is_none()
        && o.utilization_bp().is_none()
        && o.reset_at_ms().is_none()));
}

#[test]
fn unknown_kind_is_refused() {
    let wire = CredentialLimitObservation {
        kind: "Claude_Subscription_Token".to_owned(),
        ..good()
    };
    refused(&wire, LimitError::Kind, REASON_KIND);
    let empty = CredentialLimitObservation {
        kind: String::new(),
        ..good()
    };
    refused(&empty, LimitError::Kind, REASON_KIND);
}

#[test]
fn unspecified_and_unknown_window_are_refused() {
    for raw in [0, 999, -1, i32::MAX, i32::MIN] {
        let wire = CredentialLimitObservation {
            window: raw,
            ..good()
        };
        refused(&wire, LimitError::Window, REASON_WINDOW);
    }
}

#[test]
fn unspecified_and_unknown_status_are_refused() {
    for raw in [0, 999, -1, i32::MAX, i32::MIN] {
        let wire = CredentialLimitObservation {
            status: raw,
            ..good()
        };
        refused(&wire, LimitError::Status, REASON_STATUS);
    }
}

#[test]
fn unspecified_and_unknown_source_are_refused() {
    for raw in [0, 999, -1, i32::MAX, i32::MIN] {
        let wire = CredentialLimitObservation {
            source: raw,
            ..good()
        };
        refused(&wire, LimitError::Source, REASON_SOURCE);
    }
}

#[test]
fn unspecified_and_unknown_reason_are_refused() {
    for raw in [0, 999, -1, i32::MAX, i32::MIN] {
        let wire = CredentialLimitObservation {
            reason: raw,
            ..good()
        };
        refused(&wire, LimitError::Reason, REASON_REASON);
    }
}

#[test]
fn remaining_beyond_i64_is_refused_and_i64_max_accepted() {
    let max = CredentialLimitObservation {
        remaining: Some(i64::MAX.unsigned_abs()),
        ..good()
    };
    assert!(
        LimitObservation::from_wire(&max, received())
            .is_ok_and(|o| o.remaining() == Some(i64::MAX))
    );
    for raw in [i64::MAX.unsigned_abs() + 1, u64::MAX] {
        let wire = CredentialLimitObservation {
            remaining: Some(raw),
            ..good()
        };
        refused(&wire, LimitError::Remaining, REASON_REMAINING);
    }
}

#[test]
fn limit_beyond_i64_is_refused_and_i64_max_accepted() {
    let max = CredentialLimitObservation {
        limit: Some(i64::MAX.unsigned_abs()),
        ..good()
    };
    assert!(
        LimitObservation::from_wire(&max, received()).is_ok_and(|o| o.limit() == Some(i64::MAX))
    );
    for raw in [i64::MAX.unsigned_abs() + 1, u64::MAX] {
        let wire = CredentialLimitObservation {
            limit: Some(raw),
            ..good()
        };
        refused(&wire, LimitError::Limit, REASON_LIMIT);
    }
}

#[test]
fn utilization_over_10000_is_refused() {
    for raw in [MAX_UTILIZATION_BP + 1, 65_536, u32::MAX] {
        let wire = CredentialLimitObservation {
            utilization_bp: Some(raw),
            ..good()
        };
        refused(&wire, LimitError::Utilization, REASON_UTILIZATION);
    }
    let zero = CredentialLimitObservation {
        utilization_bp: Some(0),
        ..good()
    };
    assert!(
        LimitObservation::from_wire(&zero, received()).is_ok_and(|o| o.utilization_bp() == Some(0))
    );
}

#[test]
fn reset_at_35_days_ahead_is_accepted() {
    let edge = RECEIVED_MS + ahead_ms();
    let wire = CredentialLimitObservation {
        reset_at_ms: Some(edge),
        ..good()
    };
    let want = i64::try_from(edge).ok();
    assert!(LimitObservation::from_wire(&wire, received()).is_ok_and(|o| o.reset_at_ms() == want));
}

#[test]
fn reset_at_35_days_and_1ms_ahead_is_refused() {
    for raw in [
        RECEIVED_MS + ahead_ms() + 1,
        i64::MAX.unsigned_abs() + 1,
        u64::MAX,
    ] {
        let wire = CredentialLimitObservation {
            reset_at_ms: Some(raw),
            ..good()
        };
        refused(&wire, LimitError::ResetAt, REASON_RESET_AT);
    }
}

#[test]
fn reset_at_in_the_past_is_kept() {
    let wire = CredentialLimitObservation {
        reset_at_ms: Some(0),
        ..good()
    };
    assert!(
        LimitObservation::from_wire(&wire, received()).is_ok_and(|o| o.reset_at_ms() == Some(0))
    );
}

#[test]
fn observed_at_in_the_future_is_clamped_to_receive_time() {
    let want = i64::try_from(RECEIVED_MS).ok();
    for raw in [RECEIVED_MS + 1, i64::MAX.unsigned_abs()] {
        let wire = CredentialLimitObservation {
            observed_at_ms: raw,
            ..good()
        };
        assert!(
            LimitObservation::from_wire(&wire, received())
                .is_ok_and(|o| Some(o.observed_at_ms()) == want)
        );
    }
}

#[test]
fn observed_at_older_than_the_floor_is_clamped_to_it() {
    let age = u64::try_from(MAX_OBSERVED_AGE.as_millis()).unwrap();
    let floor = RECEIVED_MS - age;
    for (raw, want) in [
        (0, floor),
        (floor - 1, floor),
        (floor, floor),
        (floor + 1, floor + 1),
    ] {
        let wire = CredentialLimitObservation {
            observed_at_ms: raw,
            ..good()
        };
        let want = i64::try_from(want).ok();
        assert!(
            LimitObservation::from_wire(&wire, received())
                .is_ok_and(|o| Some(o.observed_at_ms()) == want)
        );
    }
}

#[test]
fn observed_at_beyond_i64_is_refused() {
    for raw in [i64::MAX.unsigned_abs() + 1, u64::MAX] {
        let wire = CredentialLimitObservation {
            observed_at_ms: raw,
            ..good()
        };
        refused(&wire, LimitError::ObservedAt, REASON_OBSERVED_AT);
    }
}

#[test]
fn report_at_shrunk_cap_is_accepted_and_one_over_refused() {
    let cap = 3;
    let at_cap = vec![good(); cap];
    assert!(parse_report_capped(&at_cap, received(), cap).is_ok_and(|v| v.len() == cap));
    let over = vec![good(); cap + 1];
    assert_eq!(
        parse_report_capped(&over, received(), cap),
        Err(LimitError::TooMany)
    );
    assert_eq!(LimitError::TooMany.reason(), REASON_TOO_MANY);
}

#[test]
fn report_default_cap_is_the_shared_32() {
    assert_eq!(MAX_LIMIT_OBSERVATIONS, 32);
    let at_cap = vec![good(); MAX_LIMIT_OBSERVATIONS];
    assert!(parse_report(&at_cap, received()).is_ok_and(|v| v.len() == MAX_LIMIT_OBSERVATIONS));
    let over = vec![good(); MAX_LIMIT_OBSERVATIONS + 1];
    assert_eq!(parse_report(&over, received()), Err(LimitError::TooMany));
}

#[test]
fn report_with_one_bad_entry_is_refused() {
    let bad = CredentialLimitObservation {
        window: 0,
        ..good()
    };
    assert_eq!(
        parse_report(&[good(), bad], received()),
        Err(LimitError::Window)
    );
}

#[test]
fn refusal_messages_never_carry_input() {
    let hostile = "claude\r\nX-Injected: 1";
    let wire = CredentialLimitObservation {
        kind: hostile.to_owned(),
        ..good()
    };
    let err = LimitObservation::from_wire(&wire, received()).err();
    assert_eq!(err, Some(LimitError::Kind));
    assert!(err.is_some_and(|e| !e.to_string().contains("Injected")));
}

#[test]
fn manual_clock_moves_only_when_told() {
    let clock = ManualClock::at_ms(RECEIVED_MS);
    assert_eq!(clock.now(), received());
    assert_eq!(clock.now_ms(), i64::try_from(RECEIVED_MS).unwrap_or(0));
    clock.advance(Duration::from_millis(5));
    assert_eq!(clock.now_ms(), i64::try_from(RECEIVED_MS + 5).unwrap_or(0));
    clock.set(UNIX_EPOCH);
    assert_eq!(clock.now_ms(), 0);
}

#[test]
fn system_clock_reads_wall_time_and_unix_ms_saturates() {
    assert!(SystemClock.now_ms() > i64::try_from(RECEIVED_MS / 2).unwrap_or(i64::MAX));
    assert_eq!(unix_ms(UNIX_EPOCH - Duration::from_secs(1)), 0);
}

const STORE_MS: u64 = 1_800_000_000_000;
const TOKEN: &str = "sk-ant-oat01-abcdefghijklmnopqrstuvwxyz";
const SUB: CredentialKind = CredentialKind::ClaudeSubscriptionToken;

static KEY_FILES: AtomicUsize = AtomicUsize::new(0);

fn creds(pool: &PgPool, clock: Arc<ManualClock>) -> CredentialStore {
    let path = std::env::temp_dir().join(format!(
        "fleet-cred-limit-{}-{}.keys",
        std::process::id(),
        KEY_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    CredentialStore::new(pool.clone(), Arc::new(sealer.unwrap())).with_clock(clock)
}

async fn user(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn put_sub(store: &CredentialStore, user_id: i64, value: &str) -> i64 {
    store
        .put_labelled(
            user_id,
            "",
            SUB,
            None,
            CredentialShape::StaticSecret,
            Secret::new(value.into()),
            None,
            None,
        )
        .await
        .unwrap()
        .id
}

struct Fixture {
    pool: PgPool,
    clock: Arc<ManualClock>,
    store: CredentialStore,
    user_id: i64,
    id: i64,
}

async fn fixture(pool: PgPool) -> Fixture {
    let clock = Arc::new(ManualClock::at_ms(STORE_MS));
    let store = creds(&pool, Arc::clone(&clock));
    let user_id = user(&pool, "alice").await;
    let id = put_sub(&store, user_id, TOKEN).await;
    Fixture {
        pool,
        clock,
        store,
        user_id,
        id,
    }
}

fn wire(
    status: v1::LimitStatus,
    reset_at_ms: Option<u64>,
    observed_at_ms: i64,
    source: v1::LimitSource,
    reason: v1::LimitReason,
) -> CredentialLimitObservation {
    CredentialLimitObservation {
        kind: SUB.wire_name().to_owned(),
        window: v1::LimitWindow::FiveHour as i32,
        status: status as i32,
        remaining: None,
        limit: None,
        utilization_bp: None,
        reset_at_ms,
        observed_at_ms: u64::try_from(observed_at_ms).unwrap(),
        source: source as i32,
        reason: reason as i32,
    }
}

impl Fixture {
    fn obs(
        &self,
        status: v1::LimitStatus,
        reset_at_ms: Option<u64>,
        source: v1::LimitSource,
        reason: v1::LimitReason,
    ) -> LimitObservation {
        let w = wire(status, reset_at_ms, self.clock.now_ms(), source, reason);
        LimitObservation::from_wire(&w, self.clock.now()).unwrap()
    }

    fn exhausted_no_reset(&self) -> LimitObservation {
        self.obs(
            v1::LimitStatus::Exhausted,
            None,
            v1::LimitSource::CliEvent,
            v1::LimitReason::UsageLimit,
        )
    }

    fn ok(&self) -> LimitObservation {
        self.obs(
            v1::LimitStatus::Ok,
            None,
            v1::LimitSource::Header,
            v1::LimitReason::None,
        )
    }

    fn disabled(&self) -> LimitObservation {
        self.obs(
            v1::LimitStatus::Disabled,
            None,
            v1::LimitSource::ErrorBody,
            v1::LimitReason::AuthFailed,
        )
    }

    async fn record(&self, obs: LimitObservation) {
        self.store
            .record_limits(self.user_id, self.id, Some("job-1"), &[obs])
            .await
            .unwrap();
    }

    async fn row(&self) -> Option<LimitRow> {
        sqlx::query_as(
            "SELECT status, source, reason, round(extract(epoch FROM reset_at) * 1000)::bigint, \
             round(extract(epoch FROM observed_at) * 1000)::bigint FROM credential_limits \
             WHERE credential_id = $1 AND \"window\" = 'five_hour'",
        )
        .bind(self.id)
        .fetch_optional(&self.pool)
        .await
        .unwrap()
    }

    async fn events(&self) -> Vec<EventRow> {
        sqlx::query_as(
            "SELECT status, source, reason, job_id, round(extract(epoch FROM reset_at) * 1000)::bigint \
             FROM credential_limit_events WHERE credential_id = $1 ORDER BY id",
        )
        .bind(self.id)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn cooldown_now(&self) -> i64 {
        let row = self.row().await.unwrap();
        assert_eq!(row.0, "exhausted");
        assert_eq!(row.2, "cooldown");
        row.3.unwrap() - row.4
    }
}

type LimitRow = (String, String, String, Option<i64>, i64);
type EventRow = (String, String, String, Option<String>, Option<i64>);

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap()
}

#[sqlx::test]
async fn a_newer_observation_replaces_the_row(pool: PgPool) {
    let f = fixture(pool).await;
    f.record(f.ok()).await;
    f.clock.advance(Duration::from_secs(1));
    let later = f.obs(
        v1::LimitStatus::Warning,
        None,
        v1::LimitSource::Probe,
        v1::LimitReason::RateLimited,
    );
    f.record(later).await;
    let row = f.row().await.unwrap();
    assert_eq!(
        (row.0.as_str(), row.1.as_str(), row.2.as_str(), row.4),
        ("warning", "probe", "rate_limited", f.clock.now_ms())
    );
}

#[sqlx::test]
async fn an_older_observation_leaves_the_row_unchanged(pool: PgPool) {
    let f = fixture(pool).await;
    let newer = f.ok();
    f.clock
        .set(UNIX_EPOCH + Duration::from_millis(STORE_MS - 60_000));
    let older = f.obs(
        v1::LimitStatus::Warning,
        None,
        v1::LimitSource::Probe,
        v1::LimitReason::RateLimited,
    );
    f.record(newer).await;
    let before = f.row().await;
    f.record(older).await;
    assert_eq!(f.row().await, before);
    assert_eq!(before.unwrap().0, "ok");
}

#[sqlx::test]
async fn an_observation_at_the_same_instant_leaves_the_row_unchanged(pool: PgPool) {
    let f = fixture(pool).await;
    f.record(f.ok()).await;
    let before = f.row().await;
    f.record(f.disabled()).await;
    assert_eq!(f.row().await, before);
}

#[sqlx::test]
async fn every_observation_is_appended_as_received(pool: PgPool) {
    let f = fixture(pool).await;
    let newer = f.ok();
    f.clock
        .set(UNIX_EPOCH + Duration::from_millis(STORE_MS - 60_000));
    let older = f.exhausted_no_reset();
    f.record(newer).await;
    f.record(older).await;
    let job = Some("job-1".to_owned());
    assert_eq!(
        f.events().await,
        vec![
            (
                "ok".into(),
                "header".into(),
                "none".into(),
                job.clone(),
                None
            ),
            (
                "exhausted".into(),
                "cli_event".into(),
                "usage_limit".into(),
                job,
                None
            ),
        ]
    );
}

#[sqlx::test]
async fn exhausted_with_a_reset_keeps_its_reset_and_reason(pool: PgPool) {
    let f = fixture(pool).await;
    let reset = STORE_MS + 120_000;
    f.record(f.obs(
        v1::LimitStatus::Exhausted,
        Some(reset),
        v1::LimitSource::Header,
        v1::LimitReason::RateLimited,
    ))
    .await;
    let row = f.row().await.unwrap();
    assert_eq!(row.2, "rate_limited");
    assert_eq!(row.3, i64::try_from(reset).ok());
}

#[test]
fn cooldown_doubles_per_hit_and_stops_at_the_cap() {
    assert_eq!(cooldown_for(0), COOLDOWN_BASE);
    assert_eq!(cooldown_for(1), COOLDOWN_BASE);
    assert_eq!(cooldown_for(2), COOLDOWN_BASE * 2);
    assert_eq!(cooldown_for(3), COOLDOWN_BASE * 4);
    assert_eq!(cooldown_for(5), COOLDOWN_BASE * 16);
    assert!(COOLDOWN_BASE * 32 > COOLDOWN_CAP);
    assert_eq!(cooldown_for(6), COOLDOWN_CAP);
    assert_eq!(cooldown_for(40), COOLDOWN_CAP);
    assert_eq!(cooldown_for(u32::MAX), COOLDOWN_CAP);
}

async fn hits(f: &Fixture, n: u32) -> Vec<i64> {
    let mut out = Vec::new();
    for _ in 0..n {
        f.record(f.exhausted_no_reset()).await;
        out.push(f.cooldown_now().await);
        f.clock.advance(Duration::from_secs(60));
    }
    out
}

#[sqlx::test]
async fn cooldown_is_base_at_hit_one(pool: PgPool) {
    let f = fixture(pool).await;
    assert_eq!(hits(&f, 1).await, vec![ms(COOLDOWN_BASE)]);
    assert_eq!(ms(COOLDOWN_BASE), 15 * 60 * 1000);
}

#[sqlx::test]
async fn cooldown_doubles_at_hits_two_and_three(pool: PgPool) {
    let f = fixture(pool).await;
    assert_eq!(
        hits(&f, 3).await,
        vec![
            ms(COOLDOWN_BASE),
            ms(COOLDOWN_BASE * 2),
            ms(COOLDOWN_BASE * 4)
        ]
    );
}

#[sqlx::test]
async fn cooldown_stops_at_the_cap(pool: PgPool) {
    let f = fixture(pool).await;
    let got = hits(&f, 7).await;
    assert_eq!(got[4], ms(COOLDOWN_BASE * 16));
    assert_eq!(got[5], ms(COOLDOWN_CAP));
    assert_eq!(got[6], ms(COOLDOWN_CAP));
    assert_eq!(ms(COOLDOWN_CAP), 6 * 60 * 60 * 1000);
}

#[sqlx::test]
async fn a_non_exhausted_observation_resets_the_streak(pool: PgPool) {
    let f = fixture(pool).await;
    hits(&f, 2).await;
    f.record(f.ok()).await;
    f.clock.advance(Duration::from_secs(60));
    assert_eq!(hits(&f, 1).await, vec![ms(COOLDOWN_BASE)]);
}

#[sqlx::test]
async fn an_exhausted_observation_with_a_reset_resets_the_streak(pool: PgPool) {
    let f = fixture(pool).await;
    hits(&f, 2).await;
    f.record(f.obs(
        v1::LimitStatus::Exhausted,
        Some(STORE_MS + 7_200_000),
        v1::LimitSource::Header,
        v1::LimitReason::RateLimited,
    ))
    .await;
    f.clock.advance(Duration::from_secs(60));
    assert_eq!(hits(&f, 1).await, vec![ms(COOLDOWN_BASE)]);
}

#[sqlx::test]
async fn the_streak_counts_one_window(pool: PgPool) {
    let f = fixture(pool).await;
    let mut other = wire(
        v1::LimitStatus::Exhausted,
        None,
        f.clock.now_ms(),
        v1::LimitSource::CliEvent,
        v1::LimitReason::UsageLimit,
    );
    other.window = v1::LimitWindow::SevenDay as i32;
    let other = LimitObservation::from_wire(&other, f.clock.now()).unwrap();
    f.record(other).await;
    f.clock.advance(Duration::from_secs(60));
    assert_eq!(hits(&f, 1).await, vec![ms(COOLDOWN_BASE)]);
}

#[sqlx::test]
async fn disabled_survives_a_newer_box_observation(pool: PgPool) {
    let f = fixture(pool).await;
    f.record(f.disabled()).await;
    let before = f.row().await;
    for source in [v1::LimitSource::Header, v1::LimitSource::Manual] {
        f.clock.advance(Duration::from_secs(60));
        f.record(f.obs(v1::LimitStatus::Ok, None, source, v1::LimitReason::None))
            .await;
        assert_eq!(f.row().await, before);
    }
    assert_eq!(before.unwrap().0, "disabled");
}

#[sqlx::test]
async fn enable_clears_disabled_with_a_manual_write(pool: PgPool) {
    let f = fixture(pool).await;
    f.record(f.disabled()).await;
    f.clock.advance(Duration::from_secs(90));
    f.store.enable(f.user_id, f.id).await.unwrap();
    assert_eq!(
        f.row().await,
        Some((
            "ok".into(),
            "manual".into(),
            "none".into(),
            None,
            f.clock.now_ms()
        ))
    );
    let last = f.events().await.pop().unwrap();
    assert_eq!((last.0.as_str(), last.1.as_str()), ("ok", "manual"));
    f.clock.advance(Duration::from_secs(60));
    f.record(f.exhausted_no_reset()).await;
    assert_eq!(f.cooldown_now().await, ms(COOLDOWN_BASE));
}

#[sqlx::test]
async fn enable_leaves_a_non_disabled_window_alone(pool: PgPool) {
    let f = fixture(pool).await;
    f.record(f.exhausted_no_reset()).await;
    let before = f.row().await;
    let events = f.events().await.len();
    f.clock.advance(Duration::from_secs(60));
    f.store.enable(f.user_id, f.id).await.unwrap();
    assert_eq!(f.row().await, before);
    assert_eq!(f.events().await.len(), events);
}

#[sqlx::test]
async fn replace_clears_disabled_with_a_manual_write(pool: PgPool) {
    let f = fixture(pool).await;
    f.record(f.disabled()).await;
    f.clock.advance(Duration::from_secs(90));
    let again = put_sub(
        &f.store,
        f.user_id,
        "sk-ant-oat01-zyxwvutsrqponmlkjihgfedcba",
    )
    .await;
    assert_eq!(again, f.id);
    assert_eq!(
        f.row().await,
        Some((
            "ok".into(),
            "manual".into(),
            "none".into(),
            None,
            f.clock.now_ms()
        ))
    );
}

#[sqlx::test]
async fn another_users_credential_is_not_found_and_unwritten(pool: PgPool) {
    let f = fixture(pool).await;
    let bob = user(&f.pool, "bob").await;
    let got = f
        .store
        .record_limits(bob, f.id, None, &[f.disabled()])
        .await;
    assert!(matches!(got, Err(StoreError::NotFound)));
    assert!(matches!(
        f.store.enable(bob, f.id).await,
        Err(StoreError::NotFound)
    ));
    assert_eq!(f.row().await, None);
    assert_eq!(f.events().await, Vec::new());
}

#[sqlx::test]
async fn an_observation_of_another_kind_is_not_found_and_unwritten(pool: PgPool) {
    let f = fixture(pool).await;
    let mut w = wire(
        v1::LimitStatus::Ok,
        None,
        f.clock.now_ms(),
        v1::LimitSource::Header,
        v1::LimitReason::None,
    );
    w.kind = CredentialKind::AnthropicApiKey.wire_name().to_owned();
    let foreign = LimitObservation::from_wire(&w, f.clock.now()).unwrap();
    let alone = f
        .store
        .record_limits(f.user_id, f.id, None, &[foreign])
        .await;
    assert!(matches!(alone, Err(StoreError::NotFound)));
    let mixed = f
        .store
        .record_limits(f.user_id, f.id, None, &[f.ok(), foreign])
        .await;
    assert!(matches!(mixed, Err(StoreError::NotFound)));
    assert_eq!(f.row().await, None);
    assert_eq!(f.events().await, Vec::new());
}

#[sqlx::test]
async fn enable_of_a_forge_credential_is_not_found(pool: PgPool) {
    let f = fixture(pool).await;
    let pat = f
        .store
        .put_labelled(
            f.user_id,
            "",
            CredentialKind::GithubPat,
            None,
            CredentialShape::StaticSecret,
            Secret::new("github_pat_11ABCDEFG0abcdefghijklmnop".into()),
            None,
            None,
        )
        .await
        .unwrap()
        .id;
    let got = f.store.enable(f.user_id, pat).await;
    assert!(matches!(got, Err(StoreError::NotFound)));
}

async fn waits_for_pool_lock<F>(pool: &PgPool, user_id: i64, work: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM credential_pools WHERE user_id = $1 AND kind = $2 FOR UPDATE")
        .bind(user_id)
        .bind(SUB.wire_name())
        .execute(&mut *hold)
        .await
        .unwrap();
    let task = tokio::spawn(work);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !task.is_finished(),
        "the write did not wait for the pool row"
    );
    hold.rollback().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[sqlx::test]
async fn a_limit_write_waits_for_the_pool_row_lock(pool: PgPool) {
    let f = fixture(pool).await;
    let obs = f.ok();
    let (store, user_id, id) = (f.store.clone(), f.user_id, f.id);
    waits_for_pool_lock(&f.pool, user_id, async move {
        store
            .record_limits(user_id, id, None, &[obs])
            .await
            .unwrap();
    })
    .await;
    assert_eq!(f.row().await.unwrap().0, "ok");
}

#[sqlx::test]
async fn an_enable_waits_for_the_pool_row_lock(pool: PgPool) {
    let f = fixture(pool).await;
    f.record(f.disabled()).await;
    f.clock.advance(Duration::from_secs(1));
    let (store, user_id, id) = (f.store.clone(), f.user_id, f.id);
    waits_for_pool_lock(&f.pool, user_id, async move {
        store.enable(user_id, id).await.unwrap();
    })
    .await;
    assert_eq!(f.row().await.unwrap().0, "ok");
}

const RAW_EVENT: &str = "INSERT INTO credential_limit_events (credential_id, \"window\", status, \
remaining, \"limit\", utilization, observed_at, source, reason) \
VALUES (1, $1, $2, $3, $4, $5, now(), $6, $7)";

struct RawEvent {
    window: &'static str,
    status: &'static str,
    remaining: Option<i64>,
    limit: Option<i64>,
    utilization: Option<i32>,
    source: &'static str,
    reason: &'static str,
}

const GOOD_EVENT: RawEvent = RawEvent {
    window: "five_hour",
    status: "ok",
    remaining: Some(0),
    limit: Some(0),
    utilization: Some(10_000),
    source: "header",
    reason: "none",
};

async fn insert_raw(pool: &PgPool, e: &RawEvent) -> Result<(), sqlx::Error> {
    sqlx::query(RAW_EVENT)
        .bind(e.window)
        .bind(e.status)
        .bind(e.remaining)
        .bind(e.limit)
        .bind(e.utilization)
        .bind(e.source)
        .bind(e.reason)
        .execute(pool)
        .await
        .map(|_| ())
}

async fn event_snapshot(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT to_jsonb(e)::text FROM credential_limit_events e ORDER BY id")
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

async fn event_check_refuses(pool: PgPool, bad: RawEvent, constraint: &str) {
    insert_raw(&pool, &GOOD_EVENT).await.unwrap();
    let before = event_snapshot(&pool).await;
    let err = insert_raw(&pool, &bad).await.unwrap_err();
    assert_eq!(
        db_error(&err),
        (Some("23514".to_owned()), Some(constraint.to_owned()))
    );
    assert_eq!(event_snapshot(&pool).await, before);
}

#[sqlx::test]
async fn event_positive_control_accepts_every_bound(pool: PgPool) {
    insert_raw(&pool, &GOOD_EVENT).await.unwrap();
    insert_raw(
        &pool,
        &RawEvent {
            utilization: Some(0),
            remaining: None,
            limit: None,
            ..GOOD_EVENT
        },
    )
    .await
    .unwrap();
    assert_eq!(event_snapshot(&pool).await.len(), 2);
}

#[sqlx::test]
async fn event_window_check_refuses_an_unknown_window(pool: PgPool) {
    let bad = RawEvent {
        window: "hourly",
        ..GOOD_EVENT
    };
    event_check_refuses(pool, bad, "credential_limit_events_window_check").await;
}

#[sqlx::test]
async fn event_status_check_refuses_an_unknown_status(pool: PgPool) {
    let bad = RawEvent {
        status: "paused",
        ..GOOD_EVENT
    };
    event_check_refuses(pool, bad, "credential_limit_events_status_check").await;
}

#[sqlx::test]
async fn event_remaining_check_refuses_a_negative_value(pool: PgPool) {
    let bad = RawEvent {
        remaining: Some(-1),
        ..GOOD_EVENT
    };
    event_check_refuses(pool, bad, "credential_limit_events_remaining_check").await;
}

#[sqlx::test]
async fn event_limit_check_refuses_a_negative_value(pool: PgPool) {
    let bad = RawEvent {
        limit: Some(-1),
        ..GOOD_EVENT
    };
    event_check_refuses(pool, bad, "credential_limit_events_limit_check").await;
}

#[sqlx::test]
async fn event_utilization_check_refuses_below_zero(pool: PgPool) {
    let bad = RawEvent {
        utilization: Some(-1),
        ..GOOD_EVENT
    };
    event_check_refuses(pool, bad, "credential_limit_events_utilization_check").await;
}

#[sqlx::test]
async fn event_utilization_check_refuses_above_10000(pool: PgPool) {
    let bad = RawEvent {
        utilization: Some(10_001),
        ..GOOD_EVENT
    };
    event_check_refuses(pool, bad, "credential_limit_events_utilization_check").await;
}

#[sqlx::test]
async fn event_source_check_refuses_an_unknown_source(pool: PgPool) {
    let bad = RawEvent {
        source: "guess",
        ..GOOD_EVENT
    };
    event_check_refuses(pool, bad, "credential_limit_events_source_check").await;
}

#[sqlx::test]
async fn event_reason_check_refuses_provider_text(pool: PgPool) {
    let bad = RawEvent {
        reason: "You've hit your limit",
        ..GOOD_EVENT
    };
    event_check_refuses(pool, bad, "credential_limit_events_reason_check").await;
}

async fn trigger_refuses(pool: PgPool, statement: &'static str) {
    insert_raw(&pool, &GOOD_EVENT).await.unwrap();
    let before = event_snapshot(&pool).await;
    let err = sqlx::query(statement).execute(&pool).await.unwrap_err();
    assert_eq!(db_error(&err), (Some("23001".to_owned()), None));
    assert_eq!(
        err.as_database_error().unwrap().message(),
        "credential_limit_events is insert-only"
    );
    assert_eq!(event_snapshot(&pool).await, before);
}

#[sqlx::test]
async fn event_insert_only_trigger_refuses_update(pool: PgPool) {
    trigger_refuses(
        pool,
        "UPDATE credential_limit_events SET status = 'warning'",
    )
    .await;
}

#[sqlx::test]
async fn event_insert_only_trigger_refuses_delete(pool: PgPool) {
    trigger_refuses(pool, "DELETE FROM credential_limit_events").await;
}

#[sqlx::test]
async fn event_no_truncate_trigger_refuses_truncate(pool: PgPool) {
    trigger_refuses(pool, "TRUNCATE credential_limit_events").await;
}

async fn set_label(pool: &PgPool, id: i64, label: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE credentials SET label = $2 WHERE id = $1")
        .bind(id)
        .bind(label)
        .execute(pool)
        .await
        .map(|_| ())
}

async fn label_of(pool: &PgPool, id: i64) -> String {
    sqlx::query_scalar("SELECT label FROM credentials WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn label_check_takes_one_and_64_bytes(pool: PgPool) {
    let f = fixture(pool).await;
    set_label(&f.pool, f.id, "a").await.unwrap();
    set_label(&f.pool, f.id, &"a".repeat(64)).await.unwrap();
    assert_eq!(label_of(&f.pool, f.id).await, "a".repeat(64));
}

#[sqlx::test]
async fn label_check_refuses_zero_and_65_bytes(pool: PgPool) {
    let f = fixture(pool).await;
    for bad in [String::new(), "a".repeat(65), "é".repeat(32) + "a"] {
        let err = set_label(&f.pool, f.id, &bad).await.unwrap_err();
        assert_eq!(
            db_error(&err),
            (
                Some("23514".to_owned()),
                Some("credentials_label_check".to_owned())
            )
        );
        assert_eq!(label_of(&f.pool, f.id).await, "default");
    }
}

#[test]
fn streak_scan_cap_is_one_past_the_first_capped_hit() {
    assert_eq!(cooldown_for(STREAK_SCAN_CAP - 1), COOLDOWN_CAP);
    assert!(cooldown_for(STREAK_SCAN_CAP - 2) < COOLDOWN_CAP);
    assert_eq!(STREAK_SCAN_CAP, 7);
}

#[sqlx::test]
async fn a_streak_longer_than_the_scan_cap_stays_at_the_cooldown_cap(pool: PgPool) {
    let f = fixture(pool).await;
    let got = hits(&f, STREAK_SCAN_CAP + 3).await;
    assert!(got.iter().rev().take(5).all(|c| *c == ms(COOLDOWN_CAP)));
}

#[sqlx::test]
async fn the_hit_count_saturates_at_the_injected_scan_cap(pool: PgPool) {
    let mut f = fixture(pool).await;
    f.store = f.store.with_streak_cap(2);
    let got = hits(&f, 5).await;
    assert_eq!(
        got,
        vec![
            ms(COOLDOWN_BASE),
            ms(COOLDOWN_BASE * 2),
            ms(COOLDOWN_BASE * 4),
            ms(COOLDOWN_BASE * 4),
            ms(COOLDOWN_BASE * 4)
        ]
    );
}

#[sqlx::test]
async fn the_streak_query_uses_the_window_index(pool: PgPool) {
    let f = fixture(pool).await;
    let mut tx = f.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    let explain: &'static str = format!("EXPLAIN {PRIOR_HITS}").leak();
    let plan: Vec<String> = sqlx::query_scalar(explain)
        .bind(f.id)
        .bind("five_hour")
        .bind(f.clock.now_ms())
        .bind(i64::from(STREAK_SCAN_CAP))
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    let plan = plan.join("\n");
    assert!(
        plan.contains("credential_limit_events_window_idx"),
        "{plan}"
    );
}

#[sqlx::test]
async fn a_late_older_observation_counts_at_its_own_observed_at(pool: PgPool) {
    let f = fixture(pool).await;
    let at = |secs: u64| UNIX_EPOCH + Duration::from_millis(STORE_MS + secs * 1000);
    f.record(f.exhausted_no_reset()).await;
    f.clock.set(at(180));
    f.record(f.exhausted_no_reset()).await;
    assert_eq!(f.cooldown_now().await, ms(COOLDOWN_BASE * 2));
    f.clock.set(at(60));
    f.record(f.ok()).await;
    f.clock.set(at(240));
    f.record(f.exhausted_no_reset()).await;
    assert_eq!(f.cooldown_now().await, ms(COOLDOWN_BASE * 2));
}
