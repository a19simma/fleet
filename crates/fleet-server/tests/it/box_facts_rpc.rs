//! The box facts RPCs (ADR-0110): `ReportBoxFacts` with a per-Box token keeps the latest snapshot,
//! refuses a bad report, and `GetBoxFacts` reads a box the caller owns, or any box for an admin.
//! The tests need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use fleet_core::box_facts::{MAX_FACT_TEXT, MAX_FACT_TOOLS, MAX_FACTS_BYTES};
use fleet_proto::v1::fleet_box_facts_server::FleetBoxFacts;
use fleet_proto::v1::{BoxFacts, GetBoxFactsRequest, ReportBoxFactsRequest, ToolFact, ToolState};
use fleet_server::auth::{BoxCaller, Caller, Credential};
use fleet_server::service::{
    FACTS_BOX_NAME_REQUIRED, FACTS_BOX_NOT_OWNED, FACTS_INVALID, FACTS_NEED_USER_TOKEN,
    FACTS_NOT_FOUND, FleetService,
};
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::{Code, Request};
use tonic_prost::prost::Message;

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

fn tool(name: &str, state: ToolState, version: &str) -> ToolFact {
    ToolFact {
        name: name.to_owned(),
        state: state.into(),
        path: String::new(),
        version: version.to_owned(),
    }
}

fn facts(cpus: u32) -> BoxFacts {
    BoxFacts {
        fleetd_version: "0.6.13".to_owned(),
        os: "Debian GNU/Linux 13".to_owned(),
        cpu_count: cpus,
        memory_total_bytes: 8 << 30,
        jobs_disk_free_bytes: Some(1 << 30),
        job_slots: 1,
        login_names: vec!["work".to_owned()],
        tools: vec![
            tool("cargo", ToolState::Present, "cargo 1.90.0"),
            tool("docker", ToolState::Missing, ""),
        ],
        ..BoxFacts::default()
    }
}

fn report(user_id: i64, box_name: &str, facts: BoxFacts) -> Request<ReportBoxFactsRequest> {
    let mut request = Request::new(ReportBoxFactsRequest { facts: Some(facts) });
    request.extensions_mut().insert(BoxCaller {
        token_id: 1,
        user_id,
        box_name: box_name.to_owned(),
    });
    request
}

fn get(user_id: i64, is_admin: bool, name: &str) -> Request<GetBoxFactsRequest> {
    let mut request = Request::new(GetBoxFactsRequest {
        box_name: name.to_owned(),
    });
    request
        .extensions_mut()
        .insert(Caller { user_id, is_admin });
    request
}

async fn count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM box_facts")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn the_latest_snapshot_replaces_the_one_before_it(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_box_facts(report(alice, &sbx, facts(2)))
        .await
        .unwrap();
    svc.report_box_facts(report(alice, &sbx, facts(4)))
        .await
        .unwrap();
    assert_eq!(count(&pool).await, 1);
    let read = svc
        .get_box_facts(get(alice, false, ""))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read.box_name, sbx);
    assert_eq!(read.facts, Some(facts(4)));
    assert!(read.taken_at_ms > 0);
}

#[sqlx::test]
async fn an_oversized_or_control_character_report_is_refused_and_keeps_the_old_one(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_box_facts(report(alice, &sbx, facts(2)))
        .await
        .unwrap();
    let mut too_many = facts(9);
    too_many.tools = (0..=MAX_FACT_TOOLS)
        .map(|n| tool(&format!("t{n}"), ToolState::Missing, ""))
        .collect();
    let mut long_text = facts(9);
    long_text.os = "x".repeat(MAX_FACT_TEXT + 1);
    let mut control = facts(9);
    control.tools[0].version = "cargo\u{1b}[31m".to_owned();
    let mut newline = facts(9);
    newline.kernel = "6.8\nforged".to_owned();
    let mut bad_login = facts(9);
    bad_login.login_names = vec!["../etc".to_owned()];
    let mut unspecified = facts(9);
    unspecified.tools[0].state = 0;
    for bad in [
        too_many,
        long_text,
        control,
        newline,
        bad_login,
        unspecified,
    ] {
        let refused = svc
            .report_box_facts(report(alice, &sbx, bad))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument);
        assert_eq!(refused.message(), FACTS_INVALID);
    }
    let missing = svc
        .report_box_facts({
            let mut request = report(alice, &sbx, facts(9));
            request.get_mut().facts = None;
            request
        })
        .await
        .unwrap_err();
    assert_eq!(missing.code(), Code::InvalidArgument);
    let read = svc
        .get_box_facts(get(alice, false, &sbx))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read.facts.unwrap().cpu_count, 2);
}

#[sqlx::test]
async fn a_report_without_a_box_token_or_for_a_box_not_owned_is_refused(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let sbx = managed_box(&pool, alice).await;
    let mut user_token = report(alice, &sbx, facts(2));
    user_token.extensions_mut().remove::<BoxCaller>();
    user_token.extensions_mut().insert(Caller {
        user_id: alice,
        is_admin: true,
    });
    let refused = svc.report_box_facts(user_token).await.unwrap_err();
    assert_eq!(refused.code(), Code::PermissionDenied);
    assert_eq!(refused.message(), FACTS_BOX_NOT_OWNED);
    let foreign = svc
        .report_box_facts(report(bob, &sbx, facts(2)))
        .await
        .unwrap_err();
    assert_eq!(foreign.code(), Code::PermissionDenied);
    assert_eq!(count(&pool).await, 0);
}

#[sqlx::test]
async fn another_users_box_is_refused_for_a_user_and_readable_for_an_admin(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let admin = user(&pool, "root").await;
    let sbx = managed_box(&pool, alice).await;
    svc.report_box_facts(report(alice, &sbx, facts(2)))
        .await
        .unwrap();
    let refused = svc.get_box_facts(get(bob, false, &sbx)).await.unwrap_err();
    assert_eq!(refused.code(), Code::NotFound);
    assert_eq!(refused.message(), FACTS_NOT_FOUND);
    let unknown = svc
        .get_box_facts(get(bob, false, "sbx-none"))
        .await
        .unwrap_err();
    assert_eq!(unknown.message(), refused.message());
    let seen = svc
        .get_box_facts(get(admin, true, &sbx))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(seen.box_name, sbx);
    assert_eq!(
        svc.get_box_facts(get(admin, true, ""))
            .await
            .unwrap_err()
            .code(),
        Code::NotFound
    );
}

#[sqlx::test]
async fn an_empty_name_reads_the_live_box_and_two_live_boxes_ask_for_a_name_and_a_shared_token_is_refused(
    pool: PgPool,
) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let first = managed_box(&pool, alice).await;
    sqlx::query("UPDATE managed_box SET state = 'gone' WHERE name = $1")
        .bind(&first)
        .execute(&pool)
        .await
        .unwrap();
    let second = managed_box(&pool, alice).await;
    sqlx::query(
        "INSERT INTO box_facts (owner_user_id, box_name, facts) VALUES ($1, $2, '{}'::jsonb)",
    )
    .bind(alice)
    .bind(&first)
    .execute(&pool)
    .await
    .unwrap();
    svc.report_box_facts(report(alice, &second, facts(2)))
        .await
        .unwrap();
    let read = svc
        .get_box_facts(get(alice, false, ""))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read.box_name, second);
    let stale = svc
        .get_box_facts(get(alice, false, &first))
        .await
        .unwrap_err();
    assert_eq!(stale.code(), Code::NotFound);
    let own: String = sqlx::query_scalar(
        "INSERT INTO own_box (owner_user_id, state) VALUES ($1, 'enrolled') RETURNING name",
    )
    .bind(alice)
    .fetch_one(&pool)
    .await
    .unwrap();
    svc.report_box_facts(report(alice, &own, facts(2)))
        .await
        .unwrap();
    let ambiguous = svc.get_box_facts(get(alice, false, "")).await.unwrap_err();
    assert_eq!(ambiguous.code(), Code::InvalidArgument);
    assert_eq!(ambiguous.message(), FACTS_BOX_NAME_REQUIRED);
    let mut shared = get(alice, false, &second);
    shared
        .extensions_mut()
        .insert(Credential::SharedClientToken);
    let refused = svc.get_box_facts(shared).await.unwrap_err();
    assert_eq!(refused.code(), Code::PermissionDenied);
    assert_eq!(refused.message(), FACTS_NEED_USER_TOKEN);
}

fn wide_tool(index: usize) -> ToolFact {
    let fill = |c: char| c.to_string().repeat(MAX_FACT_TEXT);
    ToolFact {
        name: format!("{index:02}{}", fill('n').split_off(2)),
        state: ToolState::Present.into(),
        path: fill('p'),
        version: fill('v'),
    }
}

#[sqlx::test]
async fn the_encoded_size_cap_alone_refuses_a_report_one_tool_over_it(pool: PgPool) {
    let svc = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let sbx = managed_box(&pool, alice).await;
    let mut within = facts(2);
    within.tools.clear();
    while within.tools.len() < MAX_FACT_TOOLS {
        let mut next = within.clone();
        next.tools.push(wide_tool(next.tools.len()));
        if next.encoded_len() > MAX_FACTS_BYTES {
            let refused = svc
                .report_box_facts(report(alice, &sbx, next))
                .await
                .unwrap_err();
            assert_eq!(refused.code(), Code::InvalidArgument);
            assert_eq!(refused.message(), FACTS_INVALID);
            svc.report_box_facts(report(alice, &sbx, within.clone()))
                .await
                .unwrap();
            let read = svc
                .get_box_facts(get(alice, false, &sbx))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(read.facts, Some(within));
            return;
        }
        within = next;
    }
    panic!("the size cap was never reached");
}
