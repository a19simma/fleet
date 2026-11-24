//! Box lifecycle data model (ADR-0111): the `paused` state, the owner volume clocks and the
//! per-job checkpoint columns. They need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use fleet_server::ask::JobLease;
use fleet_server::box_volume::{BoxVolumes, VolumeTtls};
use fleet_server::checkpoint::{
    CheckpointBranch, CheckpointError, Checkpoints, ClaudeSessionId, CommitSha,
};
use fleet_server::cred::admin::{AdminCommand, run};
use fleet_server::cred::users::{EnrolTtl, Users};
use fleet_server::managed_box::{
    ManagedBox, ManagedBoxError, ManagedBoxState, ManagedBoxes, PodName, PodUid,
};
use sqlx::PgPool;

const UID_A: &str = "3f2b8c1e-9d4a-4e6f-8a1b-0c2d3e4f5a6b";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const EXPIRED: VolumeTtls = VolumeTtls {
    scratch_secs: -1,
    home_secs: -1,
};
const FUTURE: VolumeTtls = VolumeTtls {
    scratch_secs: 3600,
    home_secs: 7200,
};

async fn user(pool: &PgPool, name: &str) -> i64 {
    run(pool, &AdminCommand::CreateUser(name.into()), "op")
        .await
        .unwrap()
        .user_id
}

async fn ready(pool: &PgPool, owner: i64) -> ManagedBox {
    let boxes = ManagedBoxes::new(pool.clone());
    let created = boxes.create(owner, None).await.unwrap();
    let pod = PodName::new(&format!("pod-{}", created.id)).unwrap();
    let uid = PodUid::new(&format!("{}-{}", &UID_A[..30], created.id)).unwrap();
    boxes.record_pod(created.id, &pod, &uid).await.unwrap();
    Users::new(pool.clone())
        .enrol_box(&pod, &uid, None, EnrolTtl::default())
        .await
        .unwrap();
    let row = boxes.get(created.id).await.unwrap().unwrap();
    assert_eq!(row.state, ManagedBoxState::Ready);
    row
}

async fn paused(pool: &PgPool, owner: i64, ttls: VolumeTtls) -> ManagedBox {
    let row = ready(pool, owner).await;
    let boxes = ManagedBoxes::new(pool.clone());
    assert!(boxes.set_pause_deadline(row.id, Some(0)).await.unwrap());
    boxes.pause(row.id, ttls).await.unwrap()
}

async fn running_job(pool: &PgPool, owner: i64, box_name: &str, lease_secs: i64) {
    sqlx::query(
        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, box, attempt, \
         lease_expires_at, user_id) VALUES ('job-1', 'p', 'r', 'main', 'b', false, 'RUNNING', $1, \
         1, now() + $2 * interval '1 second', $3)",
    )
    .bind(box_name)
    .bind(lease_secs)
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();
}

fn lease(owner: i64, box_name: &str, attempt: i32) -> JobLease<'_> {
    JobLease {
        job_id: "job-1",
        attempt,
        box_name,
        user_id: owner,
    }
}

async fn active_tokens(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM box_tokens WHERE revoked_at IS NULL")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[test]
fn the_state_machine_has_exactly_the_planned_paused_edges() {
    use ManagedBoxState::{Creating, Draining, Gone, Lost, Paused, Ready};
    let edges: Vec<_> = ManagedBoxState::ALL
        .into_iter()
        .flat_map(|from| ManagedBoxState::ALL.into_iter().map(move |to| (from, to)))
        .filter(|(from, to)| (*from == Paused || *to == Paused) && from.can_move_to(*to))
        .collect();
    assert_eq!(edges, [(Ready, Paused), (Paused, Creating), (Paused, Gone)]);
    assert!(!Paused.is_terminal());
    assert!(!Paused.can_move_to(Lost));
    assert!(!Paused.can_move_to(Draining));
    assert_eq!(ManagedBoxState::parse("paused"), Some(Paused));
}

#[sqlx::test]
async fn pause_and_resume_move_the_box_and_its_clocks_and_set_state_refuses_both(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let volumes = BoxVolumes::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let row = ready(&pool, alice).await;
    assert_eq!(active_tokens(&pool).await, 1);

    assert!(matches!(
        boxes.set_state(row.id, ManagedBoxState::Paused, None).await,
        Err(ManagedBoxError::BadTransition)
    ));
    assert!(matches!(
        boxes.pause(row.id, FUTURE).await,
        Err(ManagedBoxError::BadTransition)
    ));
    boxes.set_pause_deadline(row.id, Some(3600)).await.unwrap();
    assert_eq!(boxes.past_pause_deadline().await.unwrap().len(), 0);
    assert!(matches!(
        boxes.pause(row.id, FUTURE).await,
        Err(ManagedBoxError::BadTransition)
    ));

    boxes.set_pause_deadline(row.id, Some(0)).await.unwrap();
    assert_eq!(boxes.past_pause_deadline().await.unwrap(), [row.id]);
    let paused = boxes.pause(row.id, FUTURE).await.unwrap();
    assert_eq!(paused.state, ManagedBoxState::Paused);
    assert_eq!(active_tokens(&pool).await, 0);
    let clocks = volumes.get(row.id).await.unwrap().unwrap();
    assert!(clocks.scratch_expires_at.is_some());
    assert!(clocks.home_expires_at.is_some());
    assert!(clocks.paused_at.is_some());
    assert_eq!(boxes.past_pause_deadline().await.unwrap().len(), 0);

    assert!(matches!(
        boxes
            .set_state(row.id, ManagedBoxState::Creating, None)
            .await,
        Err(ManagedBoxError::BadTransition)
    ));
    let resumed = boxes.resume(row.id).await.unwrap();
    assert_eq!(resumed.state, ManagedBoxState::Creating);
    assert_eq!(
        volumes
            .get(row.id)
            .await
            .unwrap()
            .unwrap()
            .scratch_expires_at,
        None
    );
    assert!(matches!(
        boxes.resume(row.id).await,
        Err(ManagedBoxError::BadTransition)
    ));
}

#[sqlx::test]
async fn a_paused_box_holds_no_slot_but_keeps_a_place_in_the_owners_set(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    ready(&pool, bob).await;
    let row = paused(&pool, alice, FUTURE).await;
    assert_eq!(boxes.count_live().await.unwrap(), 1);
    let live = boxes.live_for_owner(alice).await.unwrap();
    assert_eq!(live.iter().map(|b| b.id).collect::<Vec<_>>(), [row.id]);
    boxes.create(alice, None).await.unwrap();
    boxes.create(alice, None).await.unwrap();
    assert!(matches!(
        boxes.create(alice, None).await,
        Err(ManagedBoxError::OwnerHasLiveBox)
    ));
    assert_eq!(boxes.live_with_age().await.unwrap().len(), 4);
}

#[sqlx::test]
async fn box_clocks_expire_only_when_due_and_a_resume_wins_the_race(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let volumes = BoxVolumes::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let first = boxes.create(alice, None).await.unwrap().id;

    volumes.pod_gone(first, FUTURE).await.unwrap();
    assert_eq!(volumes.scratch_due().await.unwrap().len(), 0);
    assert!(!volumes.expire_scratch(first).await.unwrap());
    assert!(!volumes.expire_home(first).await.unwrap());
    assert!(matches!(
        volumes.pod_gone(i64::MAX, FUTURE).await,
        Err(ManagedBoxError::NoSuchBox)
    ));

    volumes.pod_gone(first, EXPIRED).await.unwrap();
    assert_eq!(volumes.scratch_due().await.unwrap(), [first]);
    assert_eq!(volumes.home_due().await.unwrap(), [first]);
    volumes.pod_created(first).await.unwrap();
    assert!(!volumes.expire_scratch(first).await.unwrap());
    assert!(!volumes.expire_home(first).await.unwrap());

    let row = paused(&pool, alice, EXPIRED).await;
    assert!(volumes.expire_scratch(row.id).await.unwrap());
    assert!(!volumes.expire_scratch(row.id).await.unwrap());
    assert!(volumes.expire_home(row.id).await.unwrap());
    let gone = boxes.get(row.id).await.unwrap().unwrap();
    assert_eq!(gone.state, ManagedBoxState::Gone);
    assert_eq!(gone.retire_reason.as_deref(), Some("home_expired"));
    assert!(boxes.create(alice, None).await.is_ok());

    let bob = user(&pool, "bob").await;
    let row = paused(&pool, bob, EXPIRED).await;
    boxes.resume(row.id).await.unwrap();
    assert!(!volumes.expire_home(row.id).await.unwrap());
    assert_eq!(
        boxes.get(row.id).await.unwrap().unwrap().state,
        ManagedBoxState::Creating
    );
}

#[sqlx::test]
async fn two_boxes_of_one_owner_keep_separate_clocks_and_pause_state(pool: PgPool) {
    let boxes = ManagedBoxes::new(pool.clone());
    let volumes = BoxVolumes::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let first = ready(&pool, alice).await;
    let second = ready(&pool, alice).await;
    assert_ne!(first.id, second.id);

    boxes.set_pause_deadline(first.id, Some(0)).await.unwrap();
    boxes.pause(first.id, EXPIRED).await.unwrap();
    assert_eq!(
        boxes.get(second.id).await.unwrap().unwrap().state,
        ManagedBoxState::Ready
    );
    assert_eq!(volumes.get(second.id).await.unwrap(), None);
    assert_eq!(active_tokens(&pool).await, 1);

    assert_eq!(volumes.home_due().await.unwrap(), [first.id]);
    assert!(volumes.expire_home(first.id).await.unwrap());
    assert_eq!(
        boxes.get(first.id).await.unwrap().unwrap().state,
        ManagedBoxState::Gone
    );
    assert_eq!(
        boxes.get(second.id).await.unwrap().unwrap().state,
        ManagedBoxState::Ready
    );
}

#[sqlx::test]
async fn a_checkpoint_ack_needs_the_lease_and_survives_a_requeue(pool: PgPool) {
    let alice = user(&pool, "alice").await;
    let mallory = user(&pool, "mallory").await;
    let checkpoints = Checkpoints::new(pool.clone());
    let branch = CheckpointBranch::new("fleet/wip/job-1").unwrap();
    let sha = CommitSha::new(SHA).unwrap();
    let session = ClaudeSessionId::new("3f2b8c1e-9d4a-4e6f-8a1b-0c2d3e4f5a6b").unwrap();
    running_job(&pool, alice, "sbx-1", 60).await;

    for refused in [
        lease(mallory, "sbx-1", 1),
        lease(alice, "sbx-2", 1),
        lease(alice, "sbx-1", 2),
    ] {
        assert!(matches!(
            checkpoints.ack(refused, &branch, &sha, None).await,
            Err(CheckpointError::Lease)
        ));
    }
    let before = checkpoints.get("job-1").await.unwrap().unwrap();
    assert_eq!(before.branch, None);
    assert!(checkpoints.mark_missing("job-1").await.unwrap());

    checkpoints
        .ack(lease(alice, "sbx-1", 1), &branch, &sha, Some(&session))
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET state = 'QUEUED', box = '' WHERE job_id = 'job-1'")
        .execute(&pool)
        .await
        .unwrap();
    let kept = checkpoints.get("job-1").await.unwrap().unwrap();
    assert_eq!(kept.branch.as_deref(), Some("fleet/wip/job-1"));
    assert_eq!(kept.sha.as_deref(), Some(SHA));
    assert_eq!(
        kept.claude_session_id.as_deref(),
        Some("3f2b8c1e-9d4a-4e6f-8a1b-0c2d3e4f5a6b")
    );
    assert!(kept.acked_at.is_some());
    assert!(!kept.missing);
    assert!(!checkpoints.mark_missing("job-1").await.unwrap());
    assert!(checkpoints.get("absent").await.unwrap().is_none());
}

#[sqlx::test]
async fn an_expired_lease_cannot_ack_and_the_database_refuses_half_a_checkpoint(pool: PgPool) {
    let alice = user(&pool, "alice").await;
    running_job(&pool, alice, "sbx-1", -60).await;
    let branch = CheckpointBranch::new("fleet/wip/job-1").unwrap();
    let sha = CommitSha::new(SHA).unwrap();
    assert!(matches!(
        Checkpoints::new(pool.clone())
            .ack(lease(alice, "sbx-1", 1), &branch, &sha, None)
            .await,
        Err(CheckpointError::Lease)
    ));
    for half in [
        "UPDATE jobs SET checkpoint_branch = 'b' WHERE job_id = 'job-1'",
        "UPDATE jobs SET checkpoint_sha = 'zz' WHERE job_id = 'job-1'",
        "UPDATE jobs SET claude_session_id = 'a b' WHERE job_id = 'job-1'",
    ] {
        assert!(sqlx::query(half).execute(&pool).await.is_err(), "{half}");
    }
}
