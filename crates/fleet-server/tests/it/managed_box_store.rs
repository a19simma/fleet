//! Managed Box rows and the enrolment exchange store (ADR-0088, ADR-0089). They need a
//! Postgres superuser URL in `DATABASE_URL`.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code asserts by panicking"
)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use fleet_core::BoxName;
use fleet_core::box_token::ENROL_MAX_HOURS;
use fleet_server::cred::admin::{AdminCommand, run};
use fleet_server::cred::users::{
    BoxTokenLabel, BoxTokenTtl, EnrolError, EnrolReason, EnrolTtl, Enrolled, MAX_ACTIVE_BOX_TOKENS,
    UserError, Users,
};
use fleet_server::managed_box::{
    ManagedBox, ManagedBoxError, ManagedBoxState, ManagedBoxes, NAME_ATTEMPTS, PodName, PodUid,
    RetireReason, UuidSource,
};
use sqlx::PgPool;
use uuid::Uuid;

const UID_A: &str = "3f2b8c1e-9d4a-4e6f-8a1b-0c2d3e4f5a6b";
const UID_B: &str = "7a1d2c3b-0e9f-4a8b-9c7d-6e5f4a3b2c1d";

async fn user(pool: &PgPool, name: &str) -> i64 {
    run(pool, &AdminCommand::CreateUser(name.into()), "op")
        .await
        .unwrap()
        .user_id
}

fn static_name(n: u32) -> BoxName {
    BoxName::new(&format!("box-{n}")).unwrap()
}

fn pod(name: &str) -> PodName {
    PodName::new(name).unwrap()
}

fn uid(raw: &str) -> PodUid {
    PodUid::new(raw).unwrap()
}

async fn starting(boxes: &ManagedBoxes, owner: i64, pod_name: &str, pod_uid: &str) -> ManagedBox {
    let created = boxes.create(owner, None).await.unwrap();
    boxes
        .record_pod(created.id, &pod(pod_name), &uid(pod_uid))
        .await
        .unwrap()
}

async fn enrol(
    users: &Users,
    pod_name: &str,
    pod_uid: &str,
    presented: Option<&[u8]>,
) -> Result<Enrolled, EnrolError> {
    users
        .enrol_box(
            &pod(pod_name),
            &uid(pod_uid),
            presented,
            EnrolTtl::default(),
        )
        .await
}

fn refused(result: Result<Enrolled, EnrolError>) -> EnrolReason {
    match result {
        Err(EnrolError::Refused(reason)) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

async fn audit(pool: &PgPool) -> Vec<(String, Option<i64>, String)> {
    sqlx::query_as("SELECT outcome, managed_box_id, reason FROM box_enrol_audit ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn create_names_the_row_with_a_short_id_and_allows_boxes_up_to_the_cap_per_owner(
    pool: PgPool,
) {
    let boxes = ManagedBoxes::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let first = boxes.create(alice, None).await.unwrap();
    let tail = first.name.as_str().strip_prefix("sbx-").unwrap();
    assert_eq!(tail.len(), 6);
    assert!(
        tail.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    assert_eq!(first.state, ManagedBoxState::Requested);
    assert!(first.name.is_managed());
    boxes.create(alice, None).await.unwrap();
    boxes.create(alice, None).await.unwrap();
    assert_eq!(boxes.live_for_owner(alice).await.unwrap().len(), 3);
    assert!(matches!(
        boxes.create(alice, None).await,
        Err(ManagedBoxError::OwnerHasLiveBox)
    ));
    let other = boxes.create(bob, None).await.unwrap();
    assert_ne!(other.id, first.id);
    assert!(matches!(
        boxes.create(i64::MAX, None).await,
        Err(ManagedBoxError::NoSuchOwner)
    ));
}

#[sqlx::test]
async fn a_terminal_box_frees_the_owners_slot_and_every_live_state_holds_it(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let alice = user(&pool, "alice").await;
    for terminal in ["gone", "failed_start", "lost"] {
        let row = boxes.create(alice, None).await.unwrap();
        sqlx::query("UPDATE managed_box SET state = $2 WHERE id = $1")
            .bind(row.id)
            .bind(terminal)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(boxes.live_for_owner(alice).await.unwrap().len(), 0);
    }
    for live in [
        "requested",
        "creating",
        "starting",
        "ready",
        "draining",
        "paused",
    ] {
        let row = boxes.create(alice, None).await.unwrap();
        sqlx::query("UPDATE managed_box SET state = $2 WHERE id = $1")
            .bind(row.id)
            .bind(live)
            .execute(&pool)
            .await
            .unwrap();
        let live = boxes.live_for_owner(alice).await.unwrap();
        assert_eq!(live.iter().map(|b| b.id).collect::<Vec<_>>(), [row.id]);
        sqlx::query("UPDATE managed_box SET state = 'gone' WHERE id = $1")
            .bind(row.id)
            .execute(&pool)
            .await
            .unwrap();
    }
    assert_eq!(boxes.list_for_owner(alice).await.unwrap().len(), 9);
}

#[sqlx::test]
async fn record_pod_moves_requested_and_creating_to_starting_once(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let row = boxes.create(alice, None).await.unwrap();
    let recorded = boxes
        .record_pod(row.id, &pod("sbx-pod"), &uid(UID_A))
        .await
        .unwrap();
    assert_eq!(recorded.state, ManagedBoxState::Starting);
    assert_eq!(recorded.pod_name.as_deref(), Some("sbx-pod"));
    assert_eq!(recorded.pod_uid.as_deref(), Some(UID_A));
    assert!(matches!(
        boxes.record_pod(row.id, &pod("sbx-pod"), &uid(UID_A)).await,
        Err(ManagedBoxError::BadTransition)
    ));
    assert!(matches!(
        boxes.record_pod(i64::MAX, &pod("p"), &uid(UID_B)).await,
        Err(ManagedBoxError::NoSuchBox)
    ));
    let second = boxes.create(bob, None).await.unwrap();
    assert!(matches!(
        boxes
            .record_pod(second.id, &pod("other"), &uid(UID_A))
            .await,
        Err(ManagedBoxError::PodUidTaken)
    ));
    let creating = boxes
        .set_state(second.id, ManagedBoxState::Creating, None)
        .await
        .unwrap();
    assert_eq!(creating.state, ManagedBoxState::Creating);
    let moved = boxes
        .record_pod(second.id, &pod("other"), &uid(UID_B))
        .await
        .unwrap();
    assert_eq!(moved.state, ManagedBoxState::Starting);
}

#[sqlx::test]
async fn set_state_follows_the_table_and_never_reaches_ready(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let row = starting(&boxes, alice, "p", UID_A).await;
    for target in [
        ManagedBoxState::Ready,
        ManagedBoxState::Requested,
        ManagedBoxState::Creating,
    ] {
        assert!(matches!(
            boxes.set_state(row.id, target, None).await,
            Err(ManagedBoxError::BadTransition)
        ));
    }
    let reason = RetireReason::new("idle_timeout").unwrap();
    let drained = boxes
        .set_state(row.id, ManagedBoxState::Draining, Some(&reason))
        .await
        .unwrap();
    assert_eq!(drained.retire_reason.as_deref(), Some("idle_timeout"));
    let gone = boxes
        .set_state(row.id, ManagedBoxState::Gone, None)
        .await
        .unwrap();
    assert_eq!(gone.retire_reason.as_deref(), Some("idle_timeout"));
    assert!(matches!(
        boxes.set_state(row.id, ManagedBoxState::Lost, None).await,
        Err(ManagedBoxError::BadTransition)
    ));
    assert!(matches!(
        boxes.set_state(i64::MAX, ManagedBoxState::Gone, None).await,
        Err(ManagedBoxError::NoSuchBox)
    ));
}

#[sqlx::test]
async fn the_name_and_pod_columns_reject_hostile_text(pool: PgPool) {
    let alice = user(&pool, "alice").await;
    for (column, value) in [
        ("pod_uid", "a b"),
        ("pod_uid", "a\n"),
        ("pod_name", "A"),
        ("pod_name", "a_b"),
        ("retire_reason", "Bad"),
    ] {
        let sql = format!(
            "INSERT INTO managed_box (owner_user_id, name, {column}) VALUES ($1, 'sbx-aaaaaa', $2)"
        );
        assert!(
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(alice)
                .bind(value)
                .execute(&pool)
                .await
                .is_err(),
            "{column} {value:?}"
        );
    }
    for name in [
        "sbx-",
        "sbx-xyz",
        concat!("box-", "1"),
        "own-1",
        "Dev",
        "dev-",
        "a b",
        "sbx-1\n",
    ] {
        assert!(
            sqlx::query("INSERT INTO managed_box (owner_user_id, name) VALUES ($1, $2)")
                .bind(alice)
                .bind(name)
                .execute(&pool)
                .await
                .is_err(),
            "{name:?}"
        );
    }
    for name in ["sbx-9", "dev"] {
        sqlx::query("INSERT INTO managed_box (owner_user_id, name, state) VALUES ($1, $2, 'gone')")
            .bind(alice)
            .bind(name)
            .execute(&pool)
            .await
            .unwrap();
    }
}

#[sqlx::test]
async fn first_enrol_issues_a_system_token_and_moves_to_ready(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let users = Users::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let row = starting(&boxes, alice, "sbx-pod", UID_A).await;
    let enrolled = enrol(&users, "sbx-pod", UID_A, None).await.unwrap();
    assert_eq!(enrolled.box_name, row.name);
    assert!(!enrolled.renewal);
    let plain = enrolled.token.token.expose().to_vec();
    let owner = users.resolve_box_token(&plain).await.unwrap().unwrap();
    assert_eq!(owner.user_id, alice);
    assert_eq!(owner.box_name, row.name.as_str());
    let system: bool = sqlx::query_scalar("SELECT system_issued FROM box_tokens WHERE id = $1")
        .bind(enrolled.token.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(system);
    let now: i64 = sqlx::query_scalar("SELECT extract(epoch FROM now())::bigint")
        .fetch_one(&pool)
        .await
        .unwrap();
    let ttl = enrolled.expires_at_unix - now;
    assert!((24 * 3600 - 120..=24 * 3600 + 120).contains(&ttl), "{ttl}");
    let after = boxes.get(row.id).await.unwrap().unwrap();
    assert_eq!(after.state, ManagedBoxState::Ready);
    assert!(after.ready_at.is_some());
    assert_eq!(
        audit(&pool).await,
        [("issued".to_owned(), Some(row.id), "first_enrol".to_owned())]
    );
    let actions: Vec<String> = sqlx::query_scalar("SELECT action FROM box_token_audit ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(actions, ["issue"]);
}

#[sqlx::test]
async fn an_unknown_pod_uid_or_a_wrong_pod_name_is_refused_and_audited(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let users = Users::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let row = starting(&boxes, alice, "sbx-pod", UID_A).await;
    assert_eq!(
        refused(enrol(&users, "sbx-pod", UID_B, None).await),
        EnrolReason::NoSuchPod
    );
    assert_eq!(
        refused(enrol(&users, "evil-pod", UID_A, None).await),
        EnrolReason::PodMismatch
    );
    assert_eq!(
        audit(&pool).await,
        [
            ("refused".to_owned(), None, "no_such_pod".to_owned()),
            (
                "refused".to_owned(),
                Some(row.id),
                "pod_mismatch".to_owned()
            ),
        ]
    );
    assert_eq!(
        boxes.get(row.id).await.unwrap().unwrap().state,
        ManagedBoxState::Starting
    );
    let tokens: i64 = sqlx::query_scalar("SELECT count(*) FROM box_tokens")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(tokens, 0);
}

#[sqlx::test]
async fn a_box_in_any_other_state_is_refused(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let users = Users::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let row = starting(&boxes, alice, "sbx-pod", UID_A).await;
    for state in [
        "requested",
        "creating",
        "draining",
        "paused",
        "gone",
        "failed_start",
        "lost",
    ] {
        sqlx::query("UPDATE managed_box SET state = $2 WHERE id = $1")
            .bind(row.id)
            .bind(state)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            refused(enrol(&users, "sbx-pod", UID_A, None).await),
            EnrolReason::WrongState,
            "{state}"
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM box_tokens")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
}

#[sqlx::test]
async fn renewal_needs_the_current_box_token_and_replaces_it(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let users = Users::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let row = starting(&boxes, alice, "sbx-pod", UID_A).await;
    let first = enrol(&users, "sbx-pod", UID_A, None).await.unwrap();
    let first_plain = first.token.token.expose().to_vec();

    assert_eq!(
        refused(enrol(&users, "sbx-pod", UID_A, None).await),
        EnrolReason::BoxTokenRequired
    );
    assert_eq!(
        refused(enrol(&users, "sbx-pod", UID_A, Some(b"fbx_nonsense")).await),
        EnrolReason::BoxTokenInvalid
    );
    let foreign = users
        .issue_box_token(
            bob,
            &static_name(5),
            &BoxTokenLabel::new("").unwrap(),
            BoxTokenTtl::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        refused(enrol(&users, "sbx-pod", UID_A, Some(foreign.token.expose())).await),
        EnrolReason::BoxTokenInvalid
    );
    assert!(
        users
            .resolve_box_token(&first_plain)
            .await
            .unwrap()
            .is_some()
    );

    let renewed = enrol(&users, "sbx-pod", UID_A, Some(&first_plain))
        .await
        .unwrap();
    assert!(renewed.renewal);
    assert_eq!(renewed.box_name, row.name);
    assert!(
        users
            .resolve_box_token(&first_plain)
            .await
            .unwrap()
            .is_none()
    );
    let second_plain = renewed.token.token.expose().to_vec();
    assert_eq!(
        users
            .resolve_box_token(&second_plain)
            .await
            .unwrap()
            .unwrap()
            .user_id,
        alice
    );
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM box_tokens WHERE box_name = $1 AND revoked_at IS NULL",
    )
    .bind(row.name.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active, 1);
    assert_eq!(
        refused(enrol(&users, "sbx-pod", UID_A, Some(&first_plain)).await),
        EnrolReason::BoxTokenInvalid
    );
    let reasons: Vec<String> = audit(&pool).await.into_iter().map(|a| a.2).collect();
    assert_eq!(
        reasons,
        [
            "first_enrol",
            "box_token_required",
            "box_token_invalid",
            "box_token_invalid",
            "renewal",
            "box_token_invalid"
        ]
    );
    let actions: Vec<String> =
        sqlx::query_scalar("SELECT action FROM box_token_audit WHERE box_name = $1 ORDER BY id")
            .bind(row.name.as_str())
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(actions, ["issue", "revoke", "issue"]);
}

#[sqlx::test]
async fn an_expired_box_token_cannot_renew_and_a_gone_box_cannot_replay(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let users = Users::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let row = starting(&boxes, alice, "sbx-pod", UID_A).await;
    let first = enrol(&users, "sbx-pod", UID_A, None).await.unwrap();
    let plain = first.token.token.expose().to_vec();
    sqlx::query("UPDATE box_tokens SET created_at = now() - interval '2 days', expires_at = now() - interval '1 hour' WHERE id = $1")
        .bind(first.token.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        refused(enrol(&users, "sbx-pod", UID_A, Some(&plain)).await),
        EnrolReason::BoxTokenInvalid
    );
    sqlx::query("UPDATE managed_box SET state = 'gone' WHERE id = $1")
        .bind(row.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        refused(enrol(&users, "sbx-pod", UID_A, Some(&plain)).await),
        EnrolReason::WrongState
    );
    assert_eq!(
        refused(enrol(&users, "sbx-pod", UID_A, None).await),
        EnrolReason::WrongState
    );
}

#[sqlx::test]
async fn two_first_enrols_of_one_pod_issue_one_token(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let users = Users::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let row = starting(&boxes, alice, "sbx-pod", UID_A).await;
    let (a, b) = tokio::join!(
        enrol(&users, "sbx-pod", UID_A, None),
        enrol(&users, "sbx-pod", UID_A, None)
    );
    let oks = [a.is_ok(), b.is_ok()].into_iter().filter(|ok| *ok).count();
    assert_eq!(oks, 1);
    let loser = if a.is_ok() { b } else { a };
    assert_eq!(refused(loser), EnrolReason::BoxTokenRequired);
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM box_tokens WHERE box_name = $1 AND revoked_at IS NULL",
    )
    .bind(row.name.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(active, 1);
}

#[sqlx::test]
async fn system_tokens_are_exempt_from_the_cap_and_do_not_use_it_up(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let users = Users::new(pool.clone());
    let alice = user(&pool, "alice").await;
    for n in 0..u32::try_from(MAX_ACTIVE_BOX_TOKENS).unwrap() {
        users
            .issue_box_token(
                alice,
                &static_name(n),
                &BoxTokenLabel::new("").unwrap(),
                BoxTokenTtl::default(),
            )
            .await
            .unwrap();
    }
    starting(&boxes, alice, "sbx-pod", UID_A).await;
    enrol(&users, "sbx-pod", UID_A, None).await.unwrap();
    let over = users
        .issue_box_token(
            alice,
            &static_name(999),
            &BoxTokenLabel::new("").unwrap(),
            BoxTokenTtl::default(),
        )
        .await;
    assert!(matches!(over, Err(UserError::TooManyBoxTokens)));

    let bob = user(&pool, "bob").await;
    starting(&boxes, bob, "bob-pod", UID_B).await;
    enrol(&users, "bob-pod", UID_B, None).await.unwrap();
    for n in 0..u32::try_from(MAX_ACTIVE_BOX_TOKENS).unwrap() {
        users
            .issue_box_token(
                bob,
                &static_name(100 + n),
                &BoxTokenLabel::new("").unwrap(),
                BoxTokenTtl::default(),
            )
            .await
            .unwrap();
    }
}

#[sqlx::test]
async fn a_user_cannot_issue_a_token_for_a_managed_box_name(pool: PgPool) {
    let users = Users::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let result = users
        .issue_box_token(
            alice,
            &BoxName::new("sbx-7").unwrap(),
            &BoxTokenLabel::new("").unwrap(),
            BoxTokenTtl::default(),
        )
        .await;
    assert!(matches!(result, Err(UserError::BoxNameTaken)));
}

#[sqlx::test]
async fn the_enrol_audit_is_insert_only_and_closed_over_its_codes(pool: PgPool) {
    let users = Users::new(pool.clone());
    users
        .audit_enrol_refusal(EnrolReason::Identity)
        .await
        .unwrap();
    assert_eq!(
        audit(&pool).await,
        [("refused".to_owned(), None, "identity".to_owned())]
    );
    assert!(
        sqlx::query("UPDATE box_enrol_audit SET reason = 'renewal'")
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM box_enrol_audit")
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("TRUNCATE box_enrol_audit")
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query(
            "INSERT INTO box_enrol_audit (outcome, reason) VALUES ('refused', 'free text')"
        )
        .execute(&pool)
        .await
        .is_err()
    );
}

#[test]
fn the_enrolment_lifetime_is_typed_in_hours() {
    assert_eq!(EnrolTtl::default().as_hours(), 24);
    assert_eq!(EnrolTtl::hours(1).unwrap().as_hours(), 1);
    assert_eq!(
        EnrolTtl::hours(ENROL_MAX_HOURS).unwrap().as_hours(),
        ENROL_MAX_HOURS
    );
    assert!(matches!(EnrolTtl::hours(0), Err(UserError::InvalidTtl)));
    assert!(matches!(
        EnrolTtl::hours(ENROL_MAX_HOURS + 1),
        Err(UserError::InvalidTtl)
    ));
}

fn sequence(ids: Vec<Uuid>) -> UuidSource {
    let queue = Mutex::new(VecDeque::from(ids));
    Arc::new(move || queue.lock().unwrap().pop_front().unwrap())
}

fn tailed(tail: u8) -> Uuid {
    let mut bytes = [0x11; 16];
    bytes[13..].fill(tail);
    Uuid::from_bytes(bytes)
}

#[sqlx::test]
async fn a_clashing_generated_name_is_replaced_and_the_insert_retried(pool: PgPool) {
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let boxes = ManagedBoxes::new(pool.clone()).with_uuid_source(sequence(vec![
        tailed(0xa1),
        tailed(0xa1),
        tailed(0xb2),
    ]));
    let first = boxes.create(alice, None).await.unwrap();
    assert_eq!(first.name.as_str(), "sbx-a1a1a1");
    let second = boxes.create(bob, None).await.unwrap();
    assert_eq!(second.name.as_str(), "sbx-b2b2b2");
}

#[sqlx::test]
async fn generated_names_that_all_clash_give_up(pool: PgPool) {
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let same = vec![tailed(0xc3); NAME_ATTEMPTS + 1];
    let boxes = ManagedBoxes::new(pool.clone()).with_uuid_source(sequence(same));
    boxes.create(alice, None).await.unwrap();
    assert!(matches!(
        boxes.create(bob, None).await,
        Err(ManagedBoxError::NameTaken)
    ));
}

#[sqlx::test]
async fn a_failed_box_does_not_change_the_next_name(pool: PgPool) {
    let alice = user(&pool, "alice").await;
    let boxes = ManagedBoxes::new(pool.clone())
        .with_uuid_source(sequence(vec![tailed(0x01), tailed(0x02)]));
    let failed = boxes.create(alice, None).await.unwrap();
    boxes
        .set_state(failed.id, ManagedBoxState::FailedStart, None)
        .await
        .unwrap();
    let next = boxes.create(alice, None).await.unwrap();
    assert_eq!(failed.name.as_str(), "sbx-010101");
    assert_eq!(next.name.as_str(), "sbx-020202");
    assert!(next.id > failed.id);
}

#[sqlx::test]
async fn a_chosen_name_is_used_and_refused_when_taken(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let chosen = BoxName::custom("scratch-dev").unwrap();
    let row = boxes.create(alice, Some(&chosen)).await.unwrap();
    assert_eq!(row.name, chosen);
    assert!(row.name.is_managed());
    assert!(matches!(
        boxes.create(bob, Some(&chosen)).await,
        Err(ManagedBoxError::NameTaken)
    ));
    assert_eq!(boxes.live_for_owner(bob).await.unwrap(), Vec::new());
    assert!(matches!(
        boxes
            .create(alice, Some(&BoxName::custom("other").unwrap()))
            .await,
        Err(ManagedBoxError::OwnerHasLiveBox)
    ));
}

#[sqlx::test]
async fn concurrent_creates_of_one_owner_never_pass_the_cap(pool: PgPool) {
    let alice = user(&pool, "alice").await;
    let attempts: Vec<_> = (0..8)
        .map(|_| {
            let boxes = ManagedBoxes::new(pool.clone());
            tokio::spawn(async move { boxes.create(alice, None).await })
        })
        .collect();
    let mut won = 0;
    for attempt in attempts {
        match attempt.await.unwrap() {
            Ok(_) => won += 1,
            Err(ManagedBoxError::OwnerHasLiveBox) => {}
            Err(other) => panic!("{other:?}"),
        }
    }
    assert_eq!(won, 3);
    let boxes = ManagedBoxes::new(pool);
    assert_eq!(boxes.live_for_owner(alice).await.unwrap().len(), 3);
}
