//! The box log RPCs (ADR-0128): `ReportBoxLog` with a per-Box token stores a redacted tail under
//! the box the token names, `GetBoxLogs` reads a box the caller owns or any box for an admin, and
//! a failed job report carries a tail that stays with the job row. The tests need a Postgres
//! superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use fleet_core::box_log::{MAX_BOX_LOG_LINE_BYTES, MAX_BOX_LOG_LINES, MAX_JOB_TAIL_LINES};
use fleet_core::{BoxName, Redactor};
use fleet_proto::v1::fleet_box_logs_server::FleetBoxLogs;
use fleet_proto::v1::fleet_worker_server::FleetWorker;
use fleet_proto::v1::{
    BoxLogLevel, BoxLogLine, BoxLogTail, BoxLogUnit, GetBoxLogsRequest, JobState,
    ReportBoxLogRequest, ReportJobRequest, SubmitJobRequest,
};
use fleet_server::auth::{BoxCaller, Caller, Credential};
use fleet_server::box_log::{BoxLogStore, LogPolicy};
use fleet_server::service::{
    FleetService, LOG_BOX_NOT_OWNED, LOG_INVALID, LOG_NEED_USER_TOKEN, LOG_NOT_FOUND,
};
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::{Code, Request};

const CANARY: &str = "canary-secret-value-4711";

async fn user(pool: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(username)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn managed_box(pool: &PgPool, owner: i64) -> String {
    sqlx::query_scalar(
        "INSERT INTO managed_box (owner_user_id, name, state) \
         VALUES ($1, 'sbx-' || substr(md5(random()::text), 1, 6), 'ready') RETURNING name",
    )
    .bind(owner)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn service(pool: &PgPool) -> FleetService {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    FleetService::new(store).with_work_redactor(
        Redactor::new([CANARY])
            .with_installation_tokens()
            .with_box_tokens(),
    )
}

fn line(text: &str) -> BoxLogLine {
    BoxLogLine {
        level: BoxLogLevel::Info.into(),
        text: text.to_owned(),
    }
}

fn lines(texts: &[&str]) -> Vec<BoxLogLine> {
    texts.iter().map(|text| line(text)).collect()
}

fn report(
    user_id: i64,
    box_name: &str,
    unit: BoxLogUnit,
    lines: Vec<BoxLogLine>,
) -> Request<ReportBoxLogRequest> {
    let mut request = Request::new(ReportBoxLogRequest {
        unit: unit.into(),
        lines,
    });
    request.extensions_mut().insert(BoxCaller {
        token_id: 1,
        user_id,
        box_name: box_name.to_owned(),
    });
    request
}

fn get(user_id: i64, is_admin: bool, name: &str) -> Request<GetBoxLogsRequest> {
    let mut request = Request::new(GetBoxLogsRequest {
        box_name: name.to_owned(),
        ..GetBoxLogsRequest::default()
    });
    request
        .extensions_mut()
        .insert(Caller { user_id, is_admin });
    request
}

async fn texts(svc: &FleetService, user_id: i64, name: &str) -> Vec<String> {
    svc.get_box_logs(get(user_id, false, name))
        .await
        .unwrap()
        .into_inner()
        .entries
        .into_iter()
        .map(|entry| entry.text)
        .collect()
}

async fn stored_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM box_log")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_report_is_stored_in_order_and_read_back_with_unit_and_since_filters(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_box_log(report(
        alice,
        &sbx,
        BoxLogUnit::Fleetd,
        lines(&["one", "two", "three"]),
    ))
    .await
    .unwrap();
    svc.report_box_log(report(alice, &sbx, BoxLogUnit::Enrol, lines(&["four"])))
        .await
        .unwrap();
    let all = svc
        .get_box_logs(get(alice, false, ""))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(all.box_name, sbx);
    let seen: Vec<&str> = all.entries.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(seen, ["one", "two", "three", "four"]);
    assert!(all.entries.iter().all(|e| e.at_ms > 0));
    let mut only_enrol = get(alice, false, &sbx);
    only_enrol.get_mut().unit = BoxLogUnit::Enrol.into();
    let enrol = svc.get_box_logs(only_enrol).await.unwrap().into_inner();
    assert_eq!(enrol.entries.len(), 1);
    assert_eq!(enrol.entries[0].unit, i32::from(BoxLogUnit::Enrol));
    sqlx::query("UPDATE box_log SET logged_at = now() - interval '2 hours' WHERE line <> 'four'")
        .execute(&pool)
        .await
        .unwrap();
    let mut recent = get(alice, false, &sbx);
    recent.get_mut().since_seconds = 3600;
    let fresh = svc.get_box_logs(recent).await.unwrap().into_inner();
    assert_eq!(fresh.entries.len(), 1);
    let mut capped = get(alice, false, &sbx);
    capped.get_mut().limit = 2;
    let newest = svc.get_box_logs(capped).await.unwrap().into_inner();
    let seen: Vec<&str> = newest.entries.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(seen, ["three", "four"]);
}

#[sqlx::test]
async fn a_write_without_a_box_token_or_for_a_box_not_owned_is_refused(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let sbx = managed_box(&pool, alice).await;
    let mut user_token = report(alice, &sbx, BoxLogUnit::Fleetd, lines(&["x"]));
    user_token.extensions_mut().remove::<BoxCaller>();
    user_token.extensions_mut().insert(Caller {
        user_id: alice,
        is_admin: true,
    });
    let refused = svc.report_box_log(user_token).await.unwrap_err();
    assert_eq!(refused.code(), Code::PermissionDenied);
    assert_eq!(refused.message(), LOG_BOX_NOT_OWNED);
    let foreign = svc
        .report_box_log(report(bob, &sbx, BoxLogUnit::Fleetd, lines(&["x"])))
        .await
        .unwrap_err();
    assert_eq!(foreign.code(), Code::PermissionDenied);
    assert_eq!(foreign.message(), LOG_BOX_NOT_OWNED);
    sqlx::query("UPDATE managed_box SET state = 'gone' WHERE name = $1")
        .bind(&sbx)
        .execute(&pool)
        .await
        .unwrap();
    let gone = svc
        .report_box_log(report(alice, &sbx, BoxLogUnit::Fleetd, lines(&["x"])))
        .await
        .unwrap_err();
    assert_eq!(gone.code(), Code::PermissionDenied);
    assert_eq!(stored_rows(&pool).await, 0);
}

#[sqlx::test]
async fn another_users_box_is_not_found_for_a_user_and_readable_for_an_admin(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let admin = user(&pool, "root").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_box_log(report(alice, &sbx, BoxLogUnit::Fleetd, lines(&["private"])))
        .await
        .unwrap();
    let refused = svc.get_box_logs(get(bob, false, &sbx)).await.unwrap_err();
    assert_eq!(refused.code(), Code::NotFound);
    assert_eq!(refused.message(), LOG_NOT_FOUND);
    let unknown = svc
        .get_box_logs(get(bob, false, "sbx-none"))
        .await
        .unwrap_err();
    assert_eq!(unknown.message(), refused.message());
    let by_job = {
        let mut request = get(bob, false, "");
        request.get_mut().job_id = "job-not-yours".to_owned();
        svc.get_box_logs(request).await.unwrap_err()
    };
    assert_eq!(by_job.code(), Code::NotFound);
    let seen = svc
        .get_box_logs(get(admin, true, &sbx))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(seen.entries.len(), 1);
    assert_eq!(
        svc.get_box_logs(get(admin, true, ""))
            .await
            .unwrap_err()
            .code(),
        Code::NotFound
    );
    let mut shared = get(alice, false, &sbx);
    shared
        .extensions_mut()
        .insert(Credential::SharedClientToken);
    let refused = svc.get_box_logs(shared).await.unwrap_err();
    assert_eq!(refused.code(), Code::PermissionDenied);
    assert_eq!(refused.message(), LOG_NEED_USER_TOKEN);
}

#[sqlx::test]
async fn a_canary_secret_and_escapes_never_reach_storage_or_the_read(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    let box_token = format!("fbx_{}", "ab".repeat(32));
    let installation = "ghs_0123456789abcdefABCDEF";
    let near_cap = format!(
        "{}{CANARY}",
        "x".repeat(MAX_BOX_LOG_LINE_BYTES - CANARY.len() / 2)
    );
    let spaced = format!("start \u{1b}[31m{CANARY}\u{1b}[0m end");
    let carrying = [
        format!("token {box_token} and {installation}"),
        spaced,
        near_cap.clone(),
    ];
    let refused = svc
        .report_box_log(report(
            alice,
            &sbx,
            BoxLogUnit::Fleetd,
            lines(&[&carrying[0], &carrying[1], &near_cap]),
        ))
        .await;
    assert_eq!(refused.unwrap_err().code(), Code::InvalidArgument);
    let straddling = format!(
        "{}{CANARY}",
        "x".repeat(MAX_BOX_LOG_LINE_BYTES - CANARY.len() - 1)
    );
    svc.report_box_log(report(
        alice,
        &sbx,
        BoxLogUnit::Fleetd,
        lines(&[&carrying[0], &carrying[1], &straddling]),
    ))
    .await
    .unwrap();
    let read = texts(&svc, alice, &sbx).await;
    assert_eq!(read.len(), 3);
    for secret in [CANARY, box_token.as_str(), installation] {
        assert!(read.iter().all(|text| !text.contains(secret)));
    }
    assert!(read.iter().all(|text| !text.contains('\u{1b}')));
    assert!(read.iter().all(|text| text.len() <= MAX_BOX_LOG_LINE_BYTES));
    let stored: Vec<String> = sqlx::query_scalar("SELECT line FROM box_log")
        .fetch_all(&pool)
        .await
        .unwrap();
    for secret in [CANARY, box_token.as_str(), installation] {
        assert!(stored.iter().all(|text| !text.contains(secret)));
    }
}

#[sqlx::test]
async fn the_report_cap_refuses_one_byte_over_with_a_fixed_message(pool: PgPool) {
    let svc = service(&pool).await.with_box_log_report_cap(10);
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_box_log(report(
        alice,
        &sbx,
        BoxLogUnit::Fleetd,
        lines(&["12345", "67890"]),
    ))
    .await
    .unwrap();
    let over = svc
        .report_box_log(report(
            alice,
            &sbx,
            BoxLogUnit::Fleetd,
            lines(&["12345", "678901"]),
        ))
        .await
        .unwrap_err();
    assert_eq!(over.code(), Code::InvalidArgument);
    assert_eq!(over.message(), LOG_INVALID);
    let too_long = "z".repeat(MAX_BOX_LOG_LINE_BYTES + 1);
    let long_line = svc
        .report_box_log(report(
            alice,
            &sbx,
            BoxLogUnit::Fleetd,
            lines(&[too_long.as_str()]),
        ))
        .await
        .unwrap_err();
    assert_eq!(long_line.message(), LOG_INVALID);
    let many = svc
        .report_box_log(report(
            alice,
            &sbx,
            BoxLogUnit::Fleetd,
            vec![line(""); MAX_BOX_LOG_LINES + 1],
        ))
        .await
        .unwrap_err();
    assert_eq!(many.message(), LOG_INVALID);
    assert_eq!(stored_rows(&pool).await, 2);
}

#[sqlx::test]
async fn an_unknown_unit_or_level_is_refused_and_stores_nothing(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    for unit in [0, 99, -1] {
        let mut request = report(alice, &sbx, BoxLogUnit::Fleetd, lines(&["x"]));
        request.get_mut().unit = unit;
        let refused = svc.report_box_log(request).await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument);
        assert_eq!(refused.message(), LOG_INVALID);
    }
    for level in [0, 99] {
        let mut request = report(alice, &sbx, BoxLogUnit::Fleetd, lines(&["x"]));
        request.get_mut().lines[0].level = level;
        let refused = svc.report_box_log(request).await.unwrap_err();
        assert_eq!(refused.message(), LOG_INVALID);
    }
    let mut filter = get(alice, false, &sbx);
    filter.get_mut().unit = 99;
    let refused = svc.get_box_logs(filter).await.unwrap_err();
    assert_eq!(refused.code(), Code::InvalidArgument);
    assert_eq!(stored_rows(&pool).await, 0);
}

async fn insert_aged(pool: &PgPool, owner: i64, name: &str, text: &str, hours_old: i32) {
    sqlx::query(
        "INSERT INTO box_log (owner_user_id, box_name, unit, level, line, bytes, logged_at) \
         VALUES ($1, $2, 1, 3, $3, octet_length($3), now() - make_interval(hours => $4))",
    )
    .bind(owner)
    .bind(name)
    .bind(text)
    .bind(hours_old)
    .execute(pool)
    .await
    .unwrap();
}

#[sqlx::test]
async fn the_sweep_prunes_by_age_and_by_size_and_keeps_job_tails(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    let store = BoxLogStore::new(pool.clone()).with_policy(LogPolicy {
        max_age_secs: 7 * 24 * 3600,
        max_bytes: 10,
        ..LogPolicy::default()
    });
    insert_aged(&pool, alice, &sbx, "ancient", 24 * 7 + 1).await;
    insert_aged(&pool, alice, &sbx, "aaaaa", 3).await;
    insert_aged(&pool, alice, &sbx, "bbbbb", 2).await;
    insert_aged(&pool, alice, &sbx, "ccccc", 1).await;
    assert_eq!(store.prune().await.unwrap(), 2);
    assert_eq!(texts(&svc, alice, &sbx).await, ["bbbbb", "ccccc"]);
    assert_eq!(store.prune().await.unwrap(), 0);
    let tight = BoxLogStore::new(pool.clone()).with_policy(LogPolicy {
        max_age_secs: 3600,
        max_bytes: 10,
        ..LogPolicy::default()
    });
    sqlx::query("UPDATE box_log SET logged_at = now() - interval '30 days'")
        .execute(&pool)
        .await
        .unwrap();
    let job: String = sqlx::query_scalar(
        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state) \
         VALUES ('job-tail', 'p', 'r', 'main', 'b', false, 'FAILED') RETURNING job_id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO box_log (owner_user_id, box_name, job_id, unit, level, line, bytes, logged_at) \
         VALUES ($1, $2, $3, 2, 1, 'attached', 8, now() - interval '30 days')",
    )
    .bind(alice)
    .bind(&sbx)
    .bind(&job)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(tight.prune().await.unwrap(), 2);
    assert_eq!(stored_rows(&pool).await, 1);
    sqlx::query("DELETE FROM jobs WHERE job_id = $1")
        .bind(&job)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(stored_rows(&pool).await, 0);
}

struct Running {
    job: String,
    bx: String,
}

async fn running_job(pool: &PgPool, owner: i64, key: &str) -> Running {
    let bx = format!("box-{}", 1);
    let name = BoxName::new(&bx).unwrap();
    let store = Store::new(pool.clone());
    let job = store
        .submit_job_for(
            Some(owner),
            &SubmitJobRequest {
                idempotency_key: key.to_owned(),
                prompt: "p".to_owned(),
                repo: "https://example.com/o/r.git".to_owned(),
                base_ref: "main".to_owned(),
                ..SubmitJobRequest::default()
            },
        )
        .await
        .unwrap()
        .job_id;
    store
        .claim_job_for(&name, Some(owner))
        .await
        .unwrap()
        .unwrap();
    Running { job, bx }
}

fn job_report(
    run: &Running,
    owner: i64,
    state: Option<JobState>,
    lines: Vec<BoxLogLine>,
    unit: BoxLogUnit,
) -> Request<ReportJobRequest> {
    let mut request = Request::new(ReportJobRequest {
        job_id: run.job.clone(),
        attempt: 1,
        r#box: run.bx.clone(),
        phase: "run".to_owned(),
        progress: "x".to_owned(),
        terminal_state: state.map(|state| state as i32),
        failure_log: Some(BoxLogTail {
            unit: unit.into(),
            lines,
        }),
        ..ReportJobRequest::default()
    });
    request.extensions_mut().insert(BoxCaller {
        token_id: 1,
        user_id: owner,
        box_name: run.bx.clone(),
    });
    request
}

#[sqlx::test]
async fn a_failed_job_report_stores_its_tail_with_the_job_masked(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let run = running_job(&pool, alice, "k").await;
    svc.report_job(job_report(
        &run,
        alice,
        Some(JobState::Failed),
        lines(&["workspace could not be prepared", CANARY]),
        BoxLogUnit::Job,
    ))
    .await
    .unwrap();
    let mut by_job = get(alice, false, "");
    by_job.get_mut().job_id = run.job.clone();
    let read = svc.get_box_logs(by_job).await.unwrap().into_inner();
    assert_eq!(read.box_name, run.bx);
    let seen: Vec<&str> = read.entries.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(seen[0], "workspace could not be prepared");
    assert!(!seen[1].contains(CANARY));
    assert!(read.entries.iter().all(|e| e.job_id == run.job));
    assert_eq!(stored_rows(&pool).await, 2);
}

#[sqlx::test]
async fn an_invalid_tail_or_a_tail_on_a_non_failure_report_is_dropped_and_the_report_lands(
    pool: PgPool,
) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let run = running_job(&pool, alice, "k").await;
    let invalid = [
        (vec![line("x"); MAX_JOB_TAIL_LINES + 1], BoxLogUnit::Job),
        (lines(&["x"]), BoxLogUnit::Unspecified),
        (lines(&[""]), BoxLogUnit::Job),
    ];
    for (tail, unit) in invalid {
        svc.report_job(job_report(&run, alice, None, tail, unit))
            .await
            .unwrap();
    }
    for state in [None, Some(JobState::Succeeded)] {
        svc.report_job(job_report(
            &run,
            alice,
            state,
            lines(&["x"]),
            BoxLogUnit::Job,
        ))
        .await
        .unwrap();
        assert_eq!(stored_rows(&pool).await, 0);
    }
    let failing = running_job(&pool, alice, "k2").await;
    svc.report_job(job_report(
        &failing,
        alice,
        Some(JobState::Failed),
        vec![line("x"); MAX_JOB_TAIL_LINES + 1],
        BoxLogUnit::Job,
    ))
    .await
    .unwrap();
    assert_eq!(stored_rows(&pool).await, 0);
}

#[sqlx::test]
async fn a_tail_is_replaced_per_job_and_the_oldest_tails_go_past_the_user_budget(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    for job in ["job-a", "job-b"] {
        sqlx::query(
            "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state) \
             VALUES ($1, 'p', 'r', 'main', 'b', false, 'FAILED')",
        )
        .bind(job)
        .execute(&pool)
        .await
        .unwrap();
    }
    let store = BoxLogStore::new(pool.clone()).with_policy(LogPolicy {
        max_tail_rows: 2,
        ..LogPolicy::default()
    });
    let stored = |text: &str| fleet_server::box_log::StoredLine {
        level: BoxLogLevel::Info.into(),
        text: text.to_owned(),
    };
    store
        .attach_tail(alice, &sbx, "job-a", 2, &[stored("a1")])
        .await
        .unwrap();
    store
        .attach_tail(alice, &sbx, "job-a", 2, &[stored("a2")])
        .await
        .unwrap();
    assert_eq!(stored_rows(&pool).await, 1);
    store
        .attach_tail(alice, &sbx, "job-b", 2, &[stored("b1"), stored("b2")])
        .await
        .unwrap();
    let left: Vec<String> = sqlx::query_scalar("SELECT line FROM box_log ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(left, ["b1", "b2"]);
    drop(svc);
}

#[sqlx::test]
async fn an_empty_line_is_refused_and_a_short_line_is_charged_the_row_floor(pool: PgPool) {
    let alice_pool = pool.clone();
    let svc = service(&pool).await.with_box_log_policy(LogPolicy {
        max_bytes: 640,
        max_rows: 4,
        ..LogPolicy::default()
    });
    let alice = user(&alice_pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    let empty = svc
        .report_box_log(report(alice, &sbx, BoxLogUnit::Fleetd, lines(&["a", ""])))
        .await
        .unwrap_err();
    assert_eq!(empty.code(), Code::InvalidArgument);
    assert_eq!(empty.message(), LOG_INVALID);
    assert_eq!(stored_rows(&pool).await, 0);
    let one_byte: Vec<&str> = vec!["x"; 8];
    svc.report_box_log(report(alice, &sbx, BoxLogUnit::Fleetd, lines(&one_byte)))
        .await
        .unwrap();
    assert_eq!(stored_rows(&pool).await, 4);
    let floor: i32 = sqlx::query_scalar("SELECT min(bytes) FROM box_log")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(floor, 64);
    let tight = BoxLogStore::new(pool.clone()).with_policy(LogPolicy {
        max_rows: 2,
        ..LogPolicy::default()
    });
    assert_eq!(tight.prune().await.unwrap(), 2);
    assert_eq!(stored_rows(&pool).await, 2);
}

#[sqlx::test]
async fn a_credential_of_each_shape_is_masked_before_storage(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    let hex = "0123456789abcdef".repeat(4);
    let secrets = [
        format!("flt_{hex}"),
        "sk-ant-api03-abcdefghijklmnop".to_owned(),
        "ghp_abcdefghijklmnop1234".to_owned(),
        "github_pat_11ABCDEFG0abcdefghij_klmnop".to_owned(),
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.c2lnbmF0dXJl".to_owned(),
        "abcdef0123456789abcd".to_owned(),
    ];
    let texts: Vec<String> = secrets
        .iter()
        .enumerate()
        .map(|(n, secret)| {
            if n == secrets.len() - 1 {
                format!("Authorization: Bearer {secret}")
            } else {
                format!("token {secret} end")
            }
        })
        .collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    svc.report_box_log(report(alice, &sbx, BoxLogUnit::Fleetd, lines(&refs)))
        .await
        .unwrap();
    let stored: Vec<String> = sqlx::query_scalar("SELECT line FROM box_log ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(stored.len(), secrets.len());
    for (line, secret) in stored.iter().zip(&secrets) {
        assert!(!line.contains(secret.as_str()), "{line}");
        assert!(line.contains("[REDACTED]"), "{line}");
    }
}
