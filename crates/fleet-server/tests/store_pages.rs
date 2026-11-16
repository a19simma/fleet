//! Boxes page and jobs list queries. They need a Postgres superuser URL in `DATABASE_URL`,
//! which `#[sqlx::test]` reads to create one database per test.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use fleet_server::store::Store;
use fleet_server::store::boxes_page::BoxPageState;
use fleet_server::store::jobs_page::{JobsPageFilters, LIST_LIMIT};
use sqlx::PgPool;

async fn setup(pool: &PgPool) -> Store {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    store
}

async fn user(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn box_name(n: u32) -> String {
    format!("box-{n}")
}

async fn token(pool: &PgPool, user: i64, name: &str, revoked: bool, expired: bool) {
    sqlx::query(
        "INSERT INTO box_tokens (user_id, box_name, hash, created_at, expires_at, revoked_at) \
         VALUES ($1, $2, sha256(convert_to($2 || $1::text, 'UTF8')), \
         now() - interval '2 days', \
         CASE WHEN $4 THEN now() - interval '1 day' ELSE now() + interval '1 day' END, \
         CASE WHEN $3 THEN now() - interval '12 hours' END)",
    )
    .bind(user)
    .bind(name)
    .bind(revoked)
    .bind(expired)
    .execute(pool)
    .await
    .unwrap();
}

async fn heartbeat(pool: &PgPool, name: &str, age: Option<&str>) {
    sqlx::query(
        "INSERT INTO boxes (box, hostname, machine_id, boot_id, fleetd_version, last_heartbeat_at) \
         VALUES ($1, 'h', 'm', 'b', '1.2.3', CASE WHEN $2::text IS NULL THEN NULL \
         ELSE now() - $2::interval END)",
    )
    .bind(name)
    .bind(age)
    .execute(pool)
    .await
    .unwrap();
}

async fn job(
    pool: &PgPool,
    id: &str,
    owner: i64,
    state: &str,
    boxn: &str,
    repo: &str,
    finished: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO jobs (job_id, idempotency_key, prompt, repo, base_ref, branch, open_pr, \
         state, box, user_id, claimed_at, finished_at) \
         VALUES ($1, $1, 'p', $2, 'main', 'swarm/' || $1, false, $3, $4, $5, \
         now() - interval '3 hours', CASE WHEN $6::text IS NULL THEN NULL \
         ELSE now() - $6::interval END)",
    )
    .bind(id)
    .bind(repo)
    .bind(state)
    .bind(boxn)
    .bind(owner)
    .bind(finished)
    .execute(pool)
    .await
    .unwrap();
}

fn names(rows: &[fleet_server::store::boxes_page::BoxPageRow]) -> Vec<&str> {
    rows.iter().map(|r| r.name.as_str()).collect()
}

fn ids(rows: &[fleet_server::store::jobs_page::JobPageRow]) -> Vec<&str> {
    rows.iter().map(|r| r.job_id.as_str()).collect()
}

#[sqlx::test]
async fn token_only_name_is_never_for_its_owner(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    let name = box_name(1);
    token(&pool, alice, &name, false, false).await;
    let page = store.list_boxes_page(alice).await.unwrap();
    assert_eq!(names(&page.rows), [name.as_str()]);
    assert_eq!(page.rows[0].state, BoxPageState::Never);
    assert_eq!(page.rows[0].heartbeat_age_s, None);
    assert!(!page.rows[0].busy);
    assert_eq!(page.rows[0].fleetd_version, "");
}

#[sqlx::test]
async fn boxes_row_without_heartbeat_is_never(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    let name = box_name(1);
    token(&pool, alice, &name, false, false).await;
    heartbeat(&pool, &name, None).await;
    let page = store.list_boxes_page(alice).await.unwrap();
    assert_eq!(page.rows[0].state, BoxPageState::Never);
}

#[sqlx::test]
async fn revoked_and_expired_token_names_do_not_appear(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    token(&pool, alice, &box_name(1), true, false).await;
    token(&pool, alice, &box_name(2), false, true).await;
    token(&pool, alice, &box_name(3), false, false).await;
    heartbeat(&pool, &box_name(1), Some("1 second")).await;
    heartbeat(&pool, &box_name(2), Some("1 second")).await;
    let page = store.list_boxes_page(alice).await.unwrap();
    assert_eq!(names(&page.rows), [box_name(3).as_str()]);
}

#[sqlx::test]
async fn state_maps_by_heartbeat_age(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    for (n, age) in [
        (1, "30 seconds"),
        (2, "5 minutes"),
        (3, "20 minutes"),
        (4, "89 seconds"),
        (5, "11 minutes"),
        (6, "100 seconds"),
    ] {
        token(&pool, alice, &box_name(n), false, false).await;
        heartbeat(&pool, &box_name(n), Some(age)).await;
    }
    let page = store.list_boxes_page(alice).await.unwrap();
    let state = |n: u32| {
        page.rows
            .iter()
            .find(|r| r.name == box_name(n))
            .unwrap()
            .state
    };
    assert_eq!(state(1), BoxPageState::Live);
    assert_eq!(state(2), BoxPageState::Stale);
    assert_eq!(state(3), BoxPageState::Lost);
    assert_eq!(state(4), BoxPageState::Live);
    assert_eq!(state(5), BoxPageState::Lost);
    assert_eq!(state(6), BoxPageState::Stale);
    let live = &page.rows[0];
    assert_eq!(live.fleetd_version, "1.2.3");
    assert!((29..=40).contains(&live.heartbeat_age_s.unwrap()));
}

#[sqlx::test]
async fn another_users_box_and_running_job_never_appear(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let mine = box_name(1);
    let theirs = box_name(2);
    token(&pool, alice, &mine, false, false).await;
    token(&pool, bob, &theirs, false, false).await;
    heartbeat(&pool, &mine, Some("1 second")).await;
    heartbeat(&pool, &theirs, Some("1 second")).await;
    job(&pool, "job-bob", bob, "RUNNING", &mine, "r", None).await;
    job(&pool, "job-bob-own", bob, "RUNNING", &theirs, "r", None).await;
    let page = store.list_boxes_page(alice).await.unwrap();
    assert_eq!(names(&page.rows), [mine.as_str()]);
    assert!(page.rows[0].busy);
    assert_eq!(page.rows[0].running_job_id, None);
    let debug = format!("{page:?}");
    assert!(!debug.contains("job-bob"));
    assert!(!debug.contains(&theirs));
}

#[sqlx::test]
async fn running_job_id_shows_for_its_owner_only_while_running(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    let mine = box_name(1);
    let idle = box_name(2);
    token(&pool, alice, &mine, false, false).await;
    token(&pool, alice, &idle, false, false).await;
    heartbeat(&pool, &mine, Some("1 second")).await;
    heartbeat(&pool, &idle, Some("1 second")).await;
    job(&pool, "job-run", alice, "RUNNING", &mine, "r", None).await;
    job(
        &pool,
        "job-done",
        alice,
        "SUCCEEDED",
        &idle,
        "r",
        Some("1 hour"),
    )
    .await;
    let page = store.list_boxes_page(alice).await.unwrap();
    assert_eq!(page.rows[0].running_job_id.as_deref(), Some("job-run"));
    assert!(page.rows[0].busy);
    assert_eq!(page.rows[1].running_job_id, None);
    assert!(!page.rows[1].busy);
}

#[sqlx::test]
async fn as_of_comes_from_the_database_clock(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    let db: i64 =
        sqlx::query_scalar("SELECT (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let page = store.list_boxes_page(alice).await.unwrap();
    assert!(page.as_of_ms.abs_diff(db.unsigned_abs()) < 60_000);
}

#[sqlx::test]
async fn jobs_page_is_owner_scoped(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    job(&pool, "job-a", alice, "QUEUED", "", "r", None).await;
    job(&pool, "job-b", bob, "QUEUED", "", "r", None).await;
    let rows = store
        .list_jobs_page(alice, &JobsPageFilters::default())
        .await
        .unwrap();
    assert_eq!(ids(&rows), ["job-a"]);
}

#[sqlx::test]
async fn each_filter_narrows(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    job(&pool, "job-1", alice, "RUNNING", "alpha", "repo-x", None).await;
    job(
        &pool,
        "job-2",
        alice,
        "FAILED",
        "alpha",
        "repo-y",
        Some("1 hour"),
    )
    .await;
    job(&pool, "job-3", alice, "RUNNING", "beta", "repo-x", None).await;
    sqlx::query("UPDATE jobs SET created_at = now() - interval '2 days' WHERE job_id = 'job-3'")
        .execute(&pool)
        .await
        .unwrap();
    let run = |f: JobsPageFilters| {
        let store = store.clone();
        async move {
            let rows = store.list_jobs_page(alice, &f).await.unwrap();
            let mut got: Vec<String> = rows.into_iter().map(|r| r.job_id).collect();
            got.sort();
            got
        }
    };
    let base = JobsPageFilters::default();
    assert_eq!(run(base.clone()).await, ["job-1", "job-2", "job-3"]);
    let f = JobsPageFilters {
        status: Some("RUNNING".into()),
        ..base.clone()
    };
    assert_eq!(run(f).await, ["job-1", "job-3"]);
    let f = JobsPageFilters {
        r#box: Some("alpha".into()),
        ..base.clone()
    };
    assert_eq!(run(f).await, ["job-1", "job-2"]);
    let f = JobsPageFilters {
        repo: Some("repo-x".into()),
        ..base.clone()
    };
    assert_eq!(run(f).await, ["job-1", "job-3"]);
    let day_ago: i64 =
        sqlx::query_scalar("SELECT (EXTRACT(EPOCH FROM now() - interval '1 day') * 1000)::bigint")
            .fetch_one(&pool)
            .await
            .unwrap();
    let f = JobsPageFilters {
        since_ms: Some(day_ago),
        ..base.clone()
    };
    assert_eq!(run(f).await, ["job-1", "job-2"]);
    let f = JobsPageFilters {
        status: Some("RUNNING".into()),
        r#box: Some("alpha".into()),
        repo: Some("repo-x".into()),
        since_ms: Some(day_ago),
        archived: false,
    };
    assert_eq!(run(f).await, ["job-1"]);
}

#[sqlx::test]
async fn hostile_filter_strings_bind_as_data(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    job(&pool, "job-1", alice, "RUNNING", "alpha", "repo-x", None).await;
    let hostile = "x' OR '1'='1'; DROP TABLE jobs; --";
    for f in [
        JobsPageFilters {
            status: Some(hostile.into()),
            ..Default::default()
        },
        JobsPageFilters {
            r#box: Some(hostile.into()),
            ..Default::default()
        },
        JobsPageFilters {
            repo: Some(hostile.into()),
            ..Default::default()
        },
    ] {
        let rows = store.list_jobs_page(alice, &f).await.unwrap();
        assert_eq!(rows.len(), 0);
    }
    assert_eq!(
        store
            .list_jobs_page(alice, &JobsPageFilters::default())
            .await
            .unwrap()
            .len(),
        1
    );
}

#[sqlx::test]
async fn archive_boundary_uses_seven_days_by_the_database_clock(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    job(
        &pool,
        "job-under",
        alice,
        "SUCCEEDED",
        "alpha",
        "r",
        Some("6 days 23 hours"),
    )
    .await;
    job(
        &pool,
        "job-over",
        alice,
        "FAILED",
        "alpha",
        "r",
        Some("7 days 1 hour"),
    )
    .await;
    job(&pool, "job-running", alice, "RUNNING", "alpha", "r", None).await;
    job(&pool, "job-queued", alice, "QUEUED", "", "r", None).await;
    job(&pool, "job-lost-open", alice, "LOST", "alpha", "r", None).await;
    job(
        &pool,
        "job-cancelled-old",
        alice,
        "CANCELLED",
        "alpha",
        "r",
        Some("30 days"),
    )
    .await;
    job(
        &pool,
        "job-lost-old",
        alice,
        "LOST",
        "alpha",
        "r",
        Some("8 days"),
    )
    .await;
    let live = store
        .list_jobs_page(alice, &JobsPageFilters::default())
        .await
        .unwrap();
    let mut got = ids(&live);
    got.sort_unstable();
    assert_eq!(
        got,
        ["job-lost-open", "job-queued", "job-running", "job-under"]
    );
    let old = store
        .list_jobs_page(
            alice,
            &JobsPageFilters {
                archived: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut got = ids(&old);
    got.sort_unstable();
    assert_eq!(got, ["job-cancelled-old", "job-lost-old", "job-over"]);
}

#[sqlx::test]
async fn running_job_over_seven_days_old_stays_live(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    job(
        &pool,
        "job-run",
        alice,
        "RUNNING",
        "alpha",
        "r",
        Some("30 days"),
    )
    .await;
    let live = store
        .list_jobs_page(alice, &JobsPageFilters::default())
        .await
        .unwrap();
    assert_eq!(ids(&live), ["job-run"]);
}

#[sqlx::test]
async fn row_carries_label_repo_times_and_duration(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    job(
        &pool,
        "job-1",
        alice,
        "SUCCEEDED",
        "alpha",
        "repo-x",
        Some("1 hour"),
    )
    .await;
    let rows = store
        .list_jobs_page(alice, &JobsPageFilters::default())
        .await
        .unwrap();
    let row = &rows[0];
    assert_eq!(
        (row.state.as_str(), row.r#box.as_str(), row.repo.as_str()),
        ("SUCCEEDED", "alpha", "repo-x")
    );
    assert!(row.finished_ms.unwrap() > 0 && row.created_ms > 0);
    assert!((7200 - 5..=7200 + 5).contains(&row.duration_s.unwrap()));
}

#[sqlx::test]
async fn page_is_capped_at_the_list_limit(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    sqlx::query(
        "INSERT INTO jobs (job_id, idempotency_key, prompt, repo, base_ref, branch, open_pr, user_id) \
         SELECT 'job-' || g, 'job-' || g, 'p', 'r', 'main', 'swarm/job-' || g, false, $1 \
         FROM generate_series(1, 101) g",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    let rows = store
        .list_jobs_page(alice, &JobsPageFilters::default())
        .await
        .unwrap();
    assert_eq!(rows.len(), 100);
    assert_eq!(LIST_LIMIT, 100);
}

#[sqlx::test]
async fn rows_come_newest_first(pool: PgPool) {
    let store = setup(&pool).await;
    let alice = user(&pool, "alice").await;
    job(&pool, "job-old", alice, "QUEUED", "", "r", None).await;
    job(&pool, "job-new", alice, "QUEUED", "", "r", None).await;
    sqlx::query("UPDATE jobs SET created_at = now() - interval '1 hour' WHERE job_id = 'job-old'")
        .execute(&pool)
        .await
        .unwrap();
    let rows = store
        .list_jobs_page(alice, &JobsPageFilters::default())
        .await
        .unwrap();
    assert_eq!(ids(&rows), ["job-new", "job-old"]);
}

#[sqlx::test]
async fn boxes_running_lookup_uses_partial_index(pool: PgPool) {
    let store = setup(&pool).await;
    store.migrate().await.unwrap();
    let alice = user(&pool, "alice").await;
    sqlx::query(
        "INSERT INTO jobs (job_id, idempotency_key, prompt, repo, base_ref, branch, open_pr, \
         state, box, user_id, claimed_at, finished_at) \
         SELECT 'seed-' || g, 'seed-' || g, 'p', 'r', 'main', 'swarm/seed-' || g, false, \
         CASE WHEN g % 1000 = 0 THEN 'RUNNING' ELSE 'SUCCEEDED' END, 'bench-' || (g % 50), $1, \
         now(), CASE WHEN g % 1000 = 0 THEN NULL ELSE now() END \
         FROM generate_series(1, 5000) g",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE jobs").execute(&pool).await.unwrap();

    let plan: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT EXISTS (SELECT 1 FROM jobs j WHERE j.box = 'bench-0' AND j.state = 'RUNNING')",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let plan = plan.join("\n");
    assert!(plan.contains("jobs_running_box_idx"), "plan:\n{plan}");

    let applied: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 56")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(applied, 1);
    let indexes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_indexes WHERE indexname = 'jobs_running_box_idx'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(indexes, 1);
}
