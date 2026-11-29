//! The Claude login registry RPCs (ADR-0094): `ReportLogin` with a per-Box token and
//! `ListLogins` for a signed-in User. The tests need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use fleet_proto::v1::fleet_logins_server::FleetLogins;
use fleet_proto::v1::{
    ListLoginsRequest, LoginState, PlanLoginRemovalRequest, RemoveLoginRequest, ReportLoginRequest,
    SyncLoginsRequest,
};
use fleet_server::auth::{BoxCaller, Caller};
use fleet_server::service::{
    FleetService, LOGIN_ACTIVE_JOBS, LOGIN_BOX_NOT_OWNED, LOGIN_CAP_REACHED, LOGIN_CONFIRM_NEEDED,
    LOGIN_NAME_TAKEN, LOGIN_NOT_FOUND,
};
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::{Code, Request};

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
    FleetService::new(store)
}

fn report(
    user_id: i64,
    box_name: &str,
    name: &str,
    state: LoginState,
) -> Request<ReportLoginRequest> {
    let mut request = Request::new(ReportLoginRequest {
        name: name.to_owned(),
        state: state.into(),
        expires_at_ms: Some(4_102_444_800_000),
        ..ReportLoginRequest::default()
    });
    request.extensions_mut().insert(BoxCaller {
        token_id: 1,
        user_id,
        box_name: box_name.to_owned(),
    });
    request
}

async fn rows(pool: &PgPool) -> Vec<(String, String, Option<String>, bool, bool)> {
    sqlx::query_as(
        "SELECT label, login_state, shape, ciphertext IS NULL, key_id IS NULL \
         FROM credentials WHERE kind = 'claude_login' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn a_report_completes_a_login_row_without_ciphertext(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_login(report(alice, &sbx, "work", LoginState::Pending))
        .await
        .unwrap();
    let done = svc
        .report_login(report(alice, &sbx, "work", LoginState::Ready))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(done.state, i32::from(LoginState::Ready));
    assert_eq!(done.expires_at_ms, Some(4_102_444_800_000));
    assert!(done.last_checked_at_ms.is_some());
    assert_eq!(
        rows(&pool).await,
        vec![(
            "work".to_owned(),
            "ready".to_owned(),
            Some("resident".to_owned()),
            true,
            true
        )]
    );
    let mut list = Request::new(ListLoginsRequest {});
    list.extensions_mut().insert(Caller {
        user_id: alice,
        is_admin: false,
    });
    let listed = svc.list_logins(list).await.unwrap().into_inner();
    assert_eq!(listed.logins.len(), 1);
}

#[sqlx::test]
async fn a_sixth_login_is_refused(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    for n in 0..5 {
        svc.report_login(report(alice, &sbx, &format!("l{n}"), LoginState::Ready))
            .await
            .unwrap();
    }
    let refused = svc
        .report_login(report(alice, &sbx, "l5", LoginState::Ready))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::ResourceExhausted);
    assert_eq!(refused.message(), LOGIN_CAP_REACHED);
    assert_eq!(rows(&pool).await.len(), 5);
}

#[sqlx::test]
async fn a_pending_report_for_an_existing_name_is_refused(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_login(report(alice, &sbx, "work", LoginState::Ready))
        .await
        .unwrap();
    let refused = svc
        .report_login(report(alice, &sbx, "work", LoginState::Pending))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::AlreadyExists);
    assert_eq!(refused.message(), LOGIN_NAME_TAKEN);
    let state: String =
        sqlx::query_scalar("SELECT login_state FROM credentials WHERE label = 'work'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "ready");
}

#[sqlx::test]
async fn a_token_of_another_user_cannot_report_for_the_box(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let bobs_box = managed_box(&pool, bob).await;
    svc.report_login(report(bob, &bobs_box, "work", LoginState::Ready))
        .await
        .unwrap();
    let before = rows(&pool).await;
    let refused = svc
        .report_login(report(alice, &bobs_box, "work", LoginState::AuthFailed))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::PermissionDenied);
    assert_eq!(refused.message(), LOGIN_BOX_NOT_OWNED);
    let fresh = svc
        .report_login(report(alice, &bobs_box, "other", LoginState::Ready))
        .await
        .unwrap_err();
    assert_eq!(fresh.code(), Code::PermissionDenied);
    assert_eq!(rows(&pool).await, before);
}

#[sqlx::test]
async fn concurrent_reports_at_four_logins_end_at_the_cap(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    for n in 0..4 {
        svc.report_login(report(alice, &sbx, &format!("l{n}"), LoginState::Ready))
            .await
            .unwrap();
    }
    let attempts: Vec<_> = ["x", "y", "z"]
        .into_iter()
        .map(|name| {
            let svc = svc.clone();
            let request = report(alice, &sbx, name, LoginState::Ready);
            tokio::spawn(async move { svc.report_login(request).await })
        })
        .collect();
    let mut won = 0;
    for attempt in attempts {
        match attempt.await.unwrap() {
            Ok(_) => won += 1,
            Err(refused) => {
                assert_eq!(refused.code(), Code::ResourceExhausted);
                assert_eq!(refused.message(), LOGIN_CAP_REACHED);
            }
        }
    }
    assert_eq!(won, 1);
    assert_eq!(rows(&pool).await.len(), 5);
}

#[sqlx::test]
async fn an_unreadable_login_is_stored_listed_and_never_the_default(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_login(report(alice, &sbx, "vp", LoginState::Unreadable))
        .await
        .unwrap();
    let mut list = Request::new(ListLoginsRequest {});
    list.extensions_mut().insert(Caller {
        user_id: alice,
        is_admin: false,
    });
    let reply = svc.list_logins(list).await.unwrap().into_inner();
    assert_eq!(reply.logins.len(), 1);
    assert_eq!(reply.logins[0].state, LoginState::Unreadable as i32);
    assert_eq!(reply.default_login, "");
}

#[sqlx::test]
async fn the_default_login_is_the_ready_one_with_the_fewest_active_jobs(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    for (name, state) in [
        ("broken", LoginState::AuthFailed),
        ("busy", LoginState::Ready),
        ("quiet", LoginState::Ready),
        ("fresh", LoginState::Ready),
    ] {
        svc.report_login(report(alice, &sbx, name, state))
            .await
            .unwrap();
    }
    for (job, login, state) in [
        ("j1", "busy", "RUNNING"),
        ("j2", "busy", "QUEUED"),
        ("j3", "quiet", "RUNNING"),
        ("j4", "quiet", "SUCCEEDED"),
        ("j5", "fresh", "SUCCEEDED"),
    ] {
        sqlx::query(
            "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, user_id, \
             claude_login) VALUES ($1, 'p', 'r', 'main', 'b', false, $2, $3, $4)",
        )
        .bind(job)
        .bind(state)
        .bind(alice)
        .bind(login)
        .execute(&pool)
        .await
        .unwrap();
    }
    let default = || async {
        let mut list = Request::new(ListLoginsRequest {});
        list.extensions_mut().insert(Caller {
            user_id: alice,
            is_admin: false,
        });
        svc.list_logins(list)
            .await
            .unwrap()
            .into_inner()
            .default_login
    };
    assert_eq!(default().await, "fresh");
    sqlx::query("UPDATE jobs SET state = 'RUNNING' WHERE job_id = 'j5'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET state = 'SUCCEEDED' WHERE job_id IN ('j1', 'j2')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(default().await, "busy");
}

#[sqlx::test]
async fn no_default_login_exists_while_none_is_ready(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_login(report(alice, &sbx, "old", LoginState::Ready))
        .await
        .unwrap();
    sqlx::query("UPDATE credentials SET expires_at = now() - interval '1 hour'")
        .execute(&pool)
        .await
        .unwrap();
    let mut list = Request::new(ListLoginsRequest {});
    list.extensions_mut().insert(Caller {
        user_id: alice,
        is_admin: false,
    });
    let listed = svc.list_logins(list).await.unwrap().into_inner();
    assert_eq!(listed.logins.len(), 1);
    assert_eq!(listed.default_login, "");
}

fn sync(user_id: i64, box_name: &str, names: &[&str]) -> Request<SyncLoginsRequest> {
    let mut request = Request::new(SyncLoginsRequest {
        names: names.iter().map(|n| (*n).to_owned()).collect(),
    });
    request.extensions_mut().insert(BoxCaller {
        token_id: 1,
        user_id,
        box_name: box_name.to_owned(),
    });
    request
}

fn remove_with(
    user_id: i64,
    name: &str,
    confirm: bool,
    force: bool,
) -> Request<RemoveLoginRequest> {
    let mut request = Request::new(RemoveLoginRequest {
        name: name.to_owned(),
        confirm,
        force,
    });
    request.extensions_mut().insert(Caller {
        user_id,
        is_admin: false,
    });
    request
}

fn remove(user_id: i64, name: &str) -> Request<RemoveLoginRequest> {
    remove_with(user_id, name, true, false)
}

async fn labels(pool: &PgPool) -> Vec<String> {
    rows(pool).await.into_iter().map(|row| row.0).collect()
}

#[sqlx::test]
async fn a_sync_removes_the_logins_whose_directory_is_gone_and_keeps_pending_ones(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    for (name, state) in [
        ("kept", LoginState::Ready),
        ("vanished", LoginState::Ready),
        ("expired", LoginState::AuthFailed),
        ("naming", LoginState::Pending),
    ] {
        svc.report_login(report(alice, &sbx, name, state))
            .await
            .unwrap();
    }
    let reply = svc
        .sync_logins(sync(alice, &sbx, &["kept"]))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.removed, 2);
    assert_eq!(labels(&pool).await, vec!["kept", "naming"]);
}

#[sqlx::test]
async fn a_sync_removes_only_the_syncing_boxs_logins(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let first = managed_box(&pool, alice).await;
    let second = managed_box(&pool, alice).await;
    svc.report_login(report(alice, &first, "one", LoginState::Ready))
        .await
        .unwrap();
    svc.report_login(report(alice, &second, "two", LoginState::Ready))
        .await
        .unwrap();
    let reply = svc
        .sync_logins(sync(alice, &second, &[]))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.removed, 1);
    assert_eq!(labels(&pool).await, vec!["one"]);
}

#[sqlx::test]
async fn a_sync_from_another_users_box_token_removes_nothing(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let sbx = managed_box(&pool, alice).await;
    let bobs_box = managed_box(&pool, bob).await;
    svc.report_login(report(alice, &sbx, "work", LoginState::Ready))
        .await
        .unwrap();
    let refused = svc
        .sync_logins(sync(alice, &bobs_box, &[]))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), Code::PermissionDenied);
    assert_eq!(refused.message(), LOGIN_BOX_NOT_OWNED);
    svc.sync_logins(sync(bob, &bobs_box, &[])).await.unwrap();
    assert_eq!(labels(&pool).await, vec!["work"]);
}

#[sqlx::test]
async fn removing_a_login_deletes_only_the_callers_own_row(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let sbx = managed_box(&pool, alice).await;
    let bobs_box = managed_box(&pool, bob).await;
    svc.report_login(report(alice, &sbx, "work", LoginState::Ready))
        .await
        .unwrap();
    svc.report_login(report(bob, &bobs_box, "work", LoginState::Ready))
        .await
        .unwrap();
    let unknown = svc
        .remove_login(remove(alice, "nothing"))
        .await
        .unwrap_err();
    assert_eq!(unknown.code(), Code::NotFound);
    assert_eq!(unknown.message(), LOGIN_NOT_FOUND);
    sqlx::query("UPDATE managed_box SET state = 'gone' WHERE name = $1")
        .bind(&sbx)
        .execute(&pool)
        .await
        .unwrap();
    let reply = svc
        .remove_login(remove(alice, "work"))
        .await
        .unwrap()
        .into_inner();
    assert!(reply.removed);
    let owners: Vec<i64> =
        sqlx::query_scalar("SELECT user_id FROM credentials WHERE kind = 'claude_login'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(owners, vec![bob]);
    let again = svc.remove_login(remove(alice, "work")).await.unwrap_err();
    assert_eq!(again.message(), LOGIN_NOT_FOUND);
}

#[sqlx::test]
async fn removing_a_login_keeps_the_row_when_the_box_cannot_be_reached(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_login(report(alice, &sbx, "work", LoginState::Ready))
        .await
        .unwrap();
    let reply = svc
        .remove_login(remove(alice, "work"))
        .await
        .unwrap()
        .into_inner();
    assert!(!reply.removed);
    assert_eq!(reply.kept, vec![sbx]);
    assert_eq!(labels(&pool).await, vec!["work"]);
    let held: bool = sqlx::query_scalar(
        "SELECT login_removing_at IS NOT NULL FROM credentials WHERE kind = 'claude_login'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(held);
}

#[sqlx::test]
async fn planning_a_removal_lists_the_boxes_and_changes_nothing(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_login(report(alice, &sbx, "work", LoginState::Ready))
        .await
        .unwrap();
    let mut request = Request::new(PlanLoginRemovalRequest {
        name: "work".to_owned(),
    });
    request.extensions_mut().insert(Caller {
        user_id: alice,
        is_admin: false,
    });
    let reply = svc.plan_login_removal(request).await.unwrap().into_inner();
    assert_eq!(reply.boxes, vec![sbx]);
    assert_eq!(labels(&pool).await, vec!["work"]);
    let held: bool = sqlx::query_scalar(
        "SELECT login_removing_at IS NOT NULL FROM credentials WHERE kind = 'claude_login'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!held);
}

#[sqlx::test]
async fn a_removal_without_confirm_is_refused_and_changes_nothing(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_login(report(alice, &sbx, "work", LoginState::Ready))
        .await
        .unwrap();
    for force in [false, true] {
        let refused = svc
            .remove_login(remove_with(alice, "work", false, force))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument);
        assert_eq!(refused.message(), LOGIN_CONFIRM_NEEDED);
    }
    assert_eq!(labels(&pool).await, vec!["work"]);
}

#[sqlx::test]
async fn a_sync_keeps_a_removing_login_and_its_pending_boxes(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_login(report(alice, &sbx, "work", LoginState::Ready))
        .await
        .unwrap();
    svc.remove_login(remove(alice, "work")).await.unwrap();
    svc.sync_logins(sync(alice, &sbx, &[])).await.unwrap();
    assert_eq!(labels(&pool).await, vec!["work"]);
    let pending: Vec<String> =
        sqlx::query_scalar("SELECT login_removing_boxes FROM credentials WHERE label = 'work'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pending, vec![sbx]);
}

#[sqlx::test]
async fn force_removes_the_row_although_a_box_kept_its_files(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_login(report(alice, &sbx, "work", LoginState::Ready))
        .await
        .unwrap();
    let reply = svc
        .remove_login(remove_with(alice, "work", true, true))
        .await
        .unwrap()
        .into_inner();
    assert!(reply.removed);
    assert_eq!(reply.kept, vec![sbx]);
    assert_eq!(labels(&pool).await.len(), 0);
}

#[sqlx::test]
async fn removing_a_login_with_a_running_job_is_refused_and_removes_nothing(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_login(report(alice, &sbx, "work", LoginState::Ready))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, user_id, \
         claude_login) VALUES ('j1', 'p', 'r', 'main', 'b', false, 'RUNNING', $1, 'work')",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE managed_box SET state = 'gone' WHERE name = $1")
        .bind(&sbx)
        .execute(&pool)
        .await
        .unwrap();
    let refused = svc.remove_login(remove(alice, "work")).await.unwrap_err();
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert_eq!(refused.message(), LOGIN_ACTIVE_JOBS);
    assert_eq!(labels(&pool).await, vec!["work"]);
}

#[sqlx::test]
async fn the_list_carries_the_active_jobs_and_the_last_day_of_use_per_login(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    for name in ["busy", "idle"] {
        svc.report_login(report(alice, &sbx, name, LoginState::Ready))
            .await
            .unwrap();
    }
    for (job, state, age_hours, tokens_in, tokens_out, cost) in [
        ("j1", "RUNNING", 1, 100_i64, 50_i64, 0.5_f64),
        ("j2", "SUCCEEDED", 2, 10, 5, 0.25),
        ("j3", "SUCCEEDED", 30, 1000, 1000, 9.0),
    ] {
        sqlx::query(
            "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, user_id, \
             claude_login, created_at) VALUES ($1, 'p', 'r', 'main', 'b', false, $2, $3, 'busy', \
             now() - make_interval(hours => $4))",
        )
        .bind(job)
        .bind(state)
        .bind(alice)
        .bind(age_hours)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO job_summary (job_id, tokens_in, tokens_out, cost_est_usd, complete, missing) \
             VALUES ($1, $2, $3, $4, true, '{}')",
        )
        .bind(job)
        .bind(tokens_in)
        .bind(tokens_out)
        .bind(cost)
        .execute(&pool)
        .await
        .unwrap();
    }
    let mut list = Request::new(ListLoginsRequest {});
    list.extensions_mut().insert(Caller {
        user_id: alice,
        is_admin: false,
    });
    let listed = svc.list_logins(list).await.unwrap().into_inner();
    let busy = listed.logins.iter().find(|l| l.name == "busy").unwrap();
    assert_eq!(
        (busy.active_jobs, busy.jobs_24h, busy.tokens_24h),
        (1, 2, 165)
    );
    assert!((busy.cost_24h_usd - 0.75).abs() < 1e-9);
    let idle = listed.logins.iter().find(|l| l.name == "idle").unwrap();
    assert_eq!(
        (idle.active_jobs, idle.jobs_24h, idle.tokens_24h),
        (0, 0, 0)
    );
}
