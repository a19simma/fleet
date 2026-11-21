//! Layer pins: submit pins the newest Platform layer unless the Profile turns it off, and a
//! claim through a per-Box token pins the Job owner's newest Box layer for that Box. The tests
//! need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use fleet_core::BoxName;
use fleet_proto::v1::fleet_jobs_server::FleetJobs;
use fleet_proto::v1::fleet_worker_server::FleetWorker;
use fleet_proto::v1::{
    BoxLayerMode as WireMode, ClaimJobRequest, GetJobLayersRequest, JobLayerPins, LayerPin,
    SubmitBatchRequest, SubmitJobRequest,
};
use fleet_server::auth::{BoxCaller, Caller};
use fleet_server::layers::{self, BoxLayerMode};
use fleet_server::profiles::{self, ProfileContent};
use fleet_server::service::FleetService;
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::Request;

const REPO: &str = "https://example.com/org/repo.git";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const ON: &str = r#"{"claude_md":"on"}"#;
const OFF: &str = r#"{"claude_md":"off","platform_layer":"off"}"#;
const HOLDER: &str = concat!("box-", "1");
const OTHER: &str = concat!("box-", "2");

type Pins = (
    Option<i32>,
    Option<String>,
    bool,
    Option<i32>,
    Option<String>,
);

async fn store(pool: &PgPool) -> Store {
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

async fn token(pool: &PgPool, owner: i64, box_name: &str, seed: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO box_tokens (user_id, box_name, hash, expires_at) \
         VALUES ($1, $2, sha256(convert_to($3, 'UTF8')), now() + interval '1 day') RETURNING id",
    )
    .bind(owner)
    .bind(box_name)
    .bind(seed)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn profile(pool: &PgPool, owner: i64, name: &str, json: &str) {
    profiles::create_owned(pool, Some(owner), None, name, ProfileContent::Json(json))
        .await
        .unwrap();
}

async fn platform(pool: &PgPool, text: &str) -> layers::PlatformLayerVersion {
    let admin: i64 = sqlx::query_scalar("SELECT system_user_id()")
        .fetch_one(pool)
        .await
        .unwrap();
    layers::insert_platform(pool, admin, text).await.unwrap()
}

async fn box_layer(
    pool: &PgPool,
    owner: i64,
    box_name: &str,
    text: &str,
) -> layers::BoxLayerVersion {
    layers::insert_box(pool, owner, box_name, BoxLayerMode::Append, text)
        .await
        .unwrap()
}

fn request(key: &str, profile: &str) -> SubmitJobRequest {
    SubmitJobRequest {
        idempotency_key: key.to_owned(),
        prompt: "add hello.txt".to_owned(),
        repo: REPO.to_owned(),
        base_ref: "main".to_owned(),
        open_pr: false,
        agent: String::new(),
        profile: profile.to_owned(),
        environment: String::new(),
        platform_off: false,
        claude_login: String::new(),
    }
}

fn batch(key: &str, profiles: &[&str]) -> SubmitBatchRequest {
    SubmitBatchRequest {
        idempotency_key: key.to_owned(),
        prompt: "fix".to_owned(),
        repo: REPO.to_owned(),
        base_sha: SHA.to_owned(),
        repeats: 0,
        profiles: profiles.iter().map(|name| (*name).to_owned()).collect(),
        agent: String::new(),
        environment: String::new(),
        with_box_layer: false,
    }
}

fn boxed_batch(key: &str, profiles: &[&str]) -> SubmitBatchRequest {
    SubmitBatchRequest {
        with_box_layer: true,
        ..batch(key, profiles)
    }
}

async fn mismatch(pool: &PgPool, job_id: &str) -> bool {
    sqlx::query_scalar("SELECT box_layer_mismatch FROM jobs WHERE job_id = $1")
        .bind(job_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn pins(pool: &PgPool, job_id: &str) -> Pins {
    sqlx::query_as(
        "SELECT platform_layer_version, platform_layer_hash, platform_off, box_layer_version, \
         box_layer_hash FROM jobs WHERE job_id = $1",
    )
    .bind(job_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn holder() -> BoxName {
    BoxName::new(HOLDER).unwrap()
}

#[sqlx::test]
async fn a_job_without_a_profile_pins_the_newest_platform_layer(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    platform(&pool, "platform one").await;
    let newest = platform(&pool, "platform two").await;
    let job = store
        .submit_job_for(Some(alice), &request("plain", ""))
        .await
        .unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (Some(newest.version), Some(newest.hash), false, None, None)
    );
}

#[sqlx::test]
async fn a_profile_with_the_platform_layer_on_pins_it(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "steady", ON).await;
    let newest = platform(&pool, "platform one").await;
    let job = store
        .submit_job_for(Some(alice), &request("on", "steady"))
        .await
        .unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (Some(newest.version), Some(newest.hash), false, None, None)
    );
}

#[sqlx::test]
async fn a_profile_that_turns_the_platform_layer_off_pins_none(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "quiet", OFF).await;
    platform(&pool, "platform one").await;
    let job = store
        .submit_job_for(Some(alice), &request("off", "quiet"))
        .await
        .unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (None, None, true, None, None)
    );
}

#[sqlx::test]
async fn no_platform_layer_stored_means_no_pin(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "steady", ON).await;
    let job = store
        .submit_job_for(Some(alice), &request("none", "steady"))
        .await
        .unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (None, None, false, None, None)
    );
}

#[sqlx::test]
async fn a_legacy_submit_without_an_owner_pins_the_platform_layer(pool: PgPool) {
    let store = store(&pool).await;
    let newest = platform(&pool, "platform one").await;
    let job = store.submit_job(&request("legacy", "")).await.unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (Some(newest.version), Some(newest.hash), false, None, None)
    );
}

#[sqlx::test]
async fn a_replayed_submit_keeps_the_first_pin(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let first = platform(&pool, "platform one").await;
    let job = store
        .submit_job_for(Some(alice), &request("replay", ""))
        .await
        .unwrap();
    platform(&pool, "platform two").await;
    let again = store
        .submit_job_for(Some(alice), &request("replay", ""))
        .await
        .unwrap();
    assert_eq!(again.job_id, job.job_id);
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (Some(first.version), Some(first.hash), false, None, None)
    );
}

#[sqlx::test]
async fn each_batch_job_follows_its_own_profile(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "steady", ON).await;
    profile(&pool, alice, "quiet", OFF).await;
    let newest = platform(&pool, "platform one").await;
    let reply = store
        .submit_batch_for(Some(alice), &batch("pair", &["steady", "quiet"]))
        .await
        .unwrap();
    assert_eq!(
        pins(&pool, &reply.job_ids[0]).await,
        (Some(newest.version), Some(newest.hash), false, None, None)
    );
    assert_eq!(
        pins(&pool, &reply.job_ids[1]).await,
        (None, None, true, None, None)
    );
}

#[sqlx::test]
async fn a_per_box_claim_pins_the_owners_newest_box_layer(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    token(&pool, alice, HOLDER, "alice").await;
    box_layer(&pool, alice, HOLDER, "box one").await;
    let newest = box_layer(&pool, alice, HOLDER, "box two").await;
    box_layer(&pool, alice, OTHER, "elsewhere").await;
    let job = store
        .submit_job_for(Some(alice), &request("boxed", ""))
        .await
        .unwrap();
    let claimed = store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.job_id, job.job_id);
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (None, None, false, Some(newest.version), Some(newest.hash))
    );
}

#[sqlx::test]
async fn a_per_box_claim_with_no_box_layer_pins_none(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    token(&pool, alice, HOLDER, "alice").await;
    box_layer(&pool, alice, OTHER, "elsewhere").await;
    let job = store
        .submit_job_for(Some(alice), &request("bare", ""))
        .await
        .unwrap();
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (None, None, false, None, None)
    );
}

#[sqlx::test]
async fn a_static_token_claim_pins_no_box_layer(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    token(&pool, alice, HOLDER, "alice").await;
    box_layer(&pool, alice, HOLDER, "box one").await;
    let job = store
        .submit_job_for(Some(alice), &request("static", ""))
        .await
        .unwrap();
    store.claim_job_for(&holder(), None).await.unwrap().unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (None, None, false, None, None)
    );
}

#[sqlx::test]
async fn another_users_box_layer_is_never_pinned(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    token(&pool, bob, HOLDER, "bob").await;
    box_layer(&pool, bob, HOLDER, "bob layer").await;
    let job = store
        .submit_job_for(Some(alice), &request("alices", ""))
        .await
        .unwrap();
    let taken = store.claim_job_for(&holder(), Some(bob)).await.unwrap();
    assert!(taken.is_none());
    sqlx::query("UPDATE box_tokens SET revoked_at = now() WHERE user_id = $1")
        .bind(bob)
        .execute(&pool)
        .await
        .unwrap();
    token(&pool, alice, HOLDER, "alice").await;
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (None, None, false, None, None)
    );
}

#[sqlx::test]
async fn a_claim_whose_token_was_revoked_pins_no_box_layer(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let id = token(&pool, alice, HOLDER, "alice").await;
    box_layer(&pool, alice, HOLDER, "box one").await;
    sqlx::query("UPDATE box_tokens SET revoked_at = now() WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let job = store
        .submit_job_for(Some(alice), &request("revoked", ""))
        .await
        .unwrap();
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (None, None, false, None, None)
    );
}

#[sqlx::test]
async fn a_batch_job_claim_pins_no_box_layer(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "steady", ON).await;
    token(&pool, alice, HOLDER, "alice").await;
    box_layer(&pool, alice, HOLDER, "box one").await;
    let reply = store
        .submit_batch_for(Some(alice), &batch("solo", &["steady"]))
        .await
        .unwrap();
    let claimed = store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.job_id, reply.job_ids[0]);
    assert_eq!(
        pins(&pool, &reply.job_ids[0]).await,
        (None, None, false, None, None)
    );
}

#[sqlx::test]
async fn a_new_claim_clears_the_box_pin_of_an_earlier_attempt(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    token(&pool, alice, HOLDER, "alice").await;
    let pinned = box_layer(&pool, alice, HOLDER, "box one").await;
    let job = store
        .submit_job_for(Some(alice), &request("again", ""))
        .await
        .unwrap();
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (None, None, false, Some(pinned.version), Some(pinned.hash))
    );
    sqlx::query("UPDATE jobs SET state = 'QUEUED', box_layer_mismatch = true WHERE job_id = $1")
        .bind(&job.job_id)
        .execute(&pool)
        .await
        .unwrap();
    store.claim_job_for(&holder(), None).await.unwrap().unwrap();
    let mismatch: bool =
        sqlx::query_scalar("SELECT box_layer_mismatch FROM jobs WHERE job_id = $1")
            .bind(&job.job_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!mismatch);
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (None, None, false, None, None)
    );
}

#[sqlx::test]
async fn platform_off_on_the_request_pins_no_platform_layer(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "steady", ON).await;
    platform(&pool, "platform one").await;
    let off = SubmitJobRequest {
        platform_off: true,
        ..request("request-off", "steady")
    };
    let job = store.submit_job_for(Some(alice), &off).await.unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (None, None, true, None, None)
    );
}

#[sqlx::test]
async fn platform_off_on_a_legacy_request_pins_no_platform_layer(pool: PgPool) {
    let store = store(&pool).await;
    platform(&pool, "platform one").await;
    let off = SubmitJobRequest {
        platform_off: true,
        ..request("legacy-off", "")
    };
    let job = store.submit_job(&off).await.unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (None, None, true, None, None)
    );
}

#[sqlx::test]
async fn platform_off_false_keeps_the_profiles_platform_off(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "quiet", OFF).await;
    platform(&pool, "platform one").await;
    let job = store
        .submit_job_for(Some(alice), &request("request-on", "quiet"))
        .await
        .unwrap();
    assert_eq!(
        pins(&pool, &job.job_id).await,
        (None, None, true, None, None)
    );
}

#[sqlx::test]
async fn a_batch_with_box_layer_pins_each_job_at_claim(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "steady", ON).await;
    profile(&pool, alice, "other", ON).await;
    token(&pool, alice, HOLDER, "alice").await;
    let pinned = box_layer(&pool, alice, HOLDER, "box one").await;
    let reply = store
        .submit_batch_for(Some(alice), &boxed_batch("boxed", &["steady", "other"]))
        .await
        .unwrap();
    assert_eq!(
        pins(&pool, &reply.job_ids[0]).await,
        (None, None, false, None, None)
    );
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    for job_id in &reply.job_ids {
        assert_eq!(
            pins(&pool, job_id).await,
            (
                None,
                None,
                false,
                Some(pinned.version),
                Some(pinned.hash.clone())
            )
        );
        assert!(!mismatch(&pool, job_id).await);
    }
}

#[sqlx::test]
async fn a_replayed_batch_with_another_with_box_layer_conflicts(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "steady", ON).await;
    store
        .submit_batch_for(Some(alice), &batch("flip", &["steady"]))
        .await
        .unwrap();
    let err = store
        .submit_batch_for(Some(alice), &boxed_batch("flip", &["steady"]))
        .await
        .unwrap_err();
    assert!(matches!(err, fleet_server::store::StoreError::KeyConflict));
}

#[sqlx::test]
async fn a_batch_job_whose_box_layer_differs_from_the_first_is_a_mismatch(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "steady", ON).await;
    profile(&pool, alice, "other", ON).await;
    token(&pool, alice, HOLDER, "alice").await;
    let first = box_layer(&pool, alice, HOLDER, "box one").await;
    let reply = store
        .submit_batch_for(Some(alice), &boxed_batch("differ", &["steady", "other"]))
        .await
        .unwrap();
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    let second = box_layer(&pool, alice, HOLDER, "box two").await;
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pins(&pool, &reply.job_ids[0]).await.4,
        Some(first.hash.clone())
    );
    assert!(!mismatch(&pool, &reply.job_ids[0]).await);
    assert_eq!(pins(&pool, &reply.job_ids[1]).await.4, Some(second.hash));
    assert!(mismatch(&pool, &reply.job_ids[1]).await);
}

#[sqlx::test]
async fn a_static_claim_in_a_with_box_layer_batch_pins_nothing(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "steady", ON).await;
    token(&pool, alice, HOLDER, "alice").await;
    box_layer(&pool, alice, HOLDER, "box one").await;
    let reply = store
        .submit_batch_for(Some(alice), &boxed_batch("static", &["steady"]))
        .await
        .unwrap();
    store.claim_job_for(&holder(), None).await.unwrap().unwrap();
    assert_eq!(
        pins(&pool, &reply.job_ids[0]).await,
        (None, None, false, None, None)
    );
    assert!(!mismatch(&pool, &reply.job_ids[0]).await);
}

#[sqlx::test]
async fn a_box_pin_after_a_first_claim_without_one_is_a_mismatch(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "steady", ON).await;
    profile(&pool, alice, "other", ON).await;
    token(&pool, alice, HOLDER, "alice").await;
    let reply = store
        .submit_batch_for(Some(alice), &boxed_batch("late", &["steady", "other"]))
        .await
        .unwrap();
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    let pinned = box_layer(&pool, alice, HOLDER, "box one").await;
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pins(&pool, &reply.job_ids[0]).await.4, None);
    assert_eq!(pins(&pool, &reply.job_ids[1]).await.4, Some(pinned.hash));
    assert!(mismatch(&pool, &reply.job_ids[1]).await);
}

fn as_user<T>(user_id: i64, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.extensions_mut().insert(Caller {
        user_id,
        is_admin: false,
    });
    request
}

fn as_box<T>(token_id: i64, user_id: i64, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.extensions_mut().insert(BoxCaller {
        token_id,
        user_id,
        box_name: HOLDER.to_owned(),
    });
    request
}

#[sqlx::test]
async fn submit_then_claim_then_get_job_layers_returns_the_pinned_texts(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let id = token(&pool, alice, HOLDER, "alice").await;
    platform(&pool, "platform one").await;
    let pinned_platform = platform(&pool, "platform two").await;
    let pinned_box = box_layer(&pool, alice, HOLDER, "box one").await;
    let svc = FleetService::new(store);
    let submitted = svc
        .submit_job(as_user(alice, request("e2e", "")))
        .await
        .unwrap()
        .into_inner();
    platform(&pool, "platform three").await;
    let claimed = svc
        .claim_job(as_box(
            id,
            alice,
            ClaimJobRequest {
                r#box: HOLDER.to_owned(),
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    assert_eq!(claimed.job_id, submitted.job_id);
    box_layer(&pool, alice, HOLDER, "box two").await;
    let reply = svc
        .get_job_layers(as_box(
            id,
            alice,
            GetJobLayersRequest {
                job_id: claimed.job_id,
                attempt: claimed.attempt,
                r#box: HOLDER.to_owned(),
            },
        ))
        .await
        .unwrap()
        .into_inner();
    let got = reply.platform.unwrap();
    assert_eq!(
        (got.version, got.text.as_str(), got.hash),
        (
            pinned_platform.version,
            "platform two",
            pinned_platform.hash
        )
    );
    let got = reply.box_layer.unwrap();
    assert_eq!(
        (got.version, got.mode(), got.text.as_str(), got.hash),
        (
            pinned_box.version,
            WireMode::Append,
            "box one",
            pinned_box.hash
        )
    );
}

#[sqlx::test]
async fn a_claimed_job_carries_its_stored_layer_pins(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    let id = token(&pool, alice, HOLDER, "alice").await;
    let pinned_platform = platform(&pool, "platform one").await;
    let pinned_box = box_layer(&pool, alice, HOLDER, "box one").await;
    let svc = FleetService::new(store);
    svc.submit_job(as_user(alice, request("carried", "")))
        .await
        .unwrap();
    let claimed = svc
        .claim_job(as_box(
            id,
            alice,
            ClaimJobRequest {
                r#box: HOLDER.to_owned(),
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    assert_eq!(
        claimed.layer_pins,
        Some(JobLayerPins {
            platform: Some(LayerPin {
                version: pinned_platform.version.try_into().unwrap(),
                hash: pinned_platform.hash,
            }),
            platform_off: false,
            box_layer: Some(LayerPin {
                version: pinned_box.version.try_into().unwrap(),
                hash: pinned_box.hash,
            }),
        })
    );
}

#[sqlx::test]
async fn a_claimed_job_with_the_platform_layer_off_carries_platform_off(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "quiet", OFF).await;
    platform(&pool, "platform one").await;
    store
        .submit_job_for(Some(alice), &request("quiet", "quiet"))
        .await
        .unwrap();
    let claimed = store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        claimed.layer_pins,
        Some(JobLayerPins {
            platform: None,
            platform_off: true,
            box_layer: None,
        })
    );
}

async fn wait_for_lock_wait(pool: &PgPool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' \
             AND datname = current_database() AND query LIKE '%FROM box_tokens%')",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the held claim never waited on the token lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

async fn claim_other(store: &Store, owner: i64) -> fleet_proto::v1::Job {
    store
        .claim_job_for(&BoxName::new(OTHER).unwrap(), Some(owner))
        .await
        .unwrap()
        .unwrap()
}

async fn flags_for_claim_order(pool: &PgPool, holder_starts_first: bool) -> Vec<(bool, bool)> {
    let store = store(pool).await;
    let alice = user(pool, "alice").await;
    for name in ["one", "two", "three"] {
        profile(pool, alice, name, ON).await;
    }
    token(pool, alice, HOLDER, "alice").await;
    token(pool, alice, OTHER, "alice other").await;
    let held = box_layer(pool, alice, HOLDER, "box held").await;
    box_layer(pool, alice, OTHER, "box other").await;
    store
        .submit_batch_for(Some(alice), &boxed_batch("order", &["one", "two", "three"]))
        .await
        .unwrap();
    let mut claimed = Vec::new();
    if holder_starts_first {
        let mut gate = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM box_tokens WHERE box_name = $1 FOR UPDATE")
            .bind(HOLDER)
            .execute(&mut *gate)
            .await
            .unwrap();
        let blocked = store.clone();
        let task = tokio::spawn(async move {
            blocked
                .claim_job_for(&holder(), Some(alice))
                .await
                .unwrap()
                .unwrap()
        });
        wait_for_lock_wait(pool).await;
        claimed.push(claim_other(&store, alice).await);
        gate.commit().await.unwrap();
        claimed.push(
            tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap(),
        );
    } else {
        claimed.push(claim_other(&store, alice).await);
        claimed.push(
            store
                .claim_job_for(&holder(), Some(alice))
                .await
                .unwrap()
                .unwrap(),
        );
    }
    claimed.push(claim_other(&store, alice).await);
    let mut flags = Vec::new();
    for job in &claimed {
        let hash = pins(pool, &job.job_id).await.4;
        flags.push((
            hash == Some(held.hash.clone()),
            mismatch(pool, &job.job_id).await,
        ));
    }
    flags
}

#[sqlx::test]
async fn batch_mismatch_flags_follow_the_lock_order_when_claims_start_in_order(pool: PgPool) {
    assert_eq!(
        flags_for_claim_order(&pool, false).await,
        vec![(false, false), (true, true), (false, false)]
    );
}

#[sqlx::test]
async fn batch_mismatch_flags_follow_the_lock_order_when_claims_start_out_of_order(pool: PgPool) {
    assert_eq!(
        flags_for_claim_order(&pool, true).await,
        vec![(false, false), (true, true), (false, false)]
    );
}

#[sqlx::test]
async fn the_first_claim_stores_the_batch_reference(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "steady", ON).await;
    profile(&pool, alice, "other", ON).await;
    token(&pool, alice, HOLDER, "alice").await;
    let first = box_layer(&pool, alice, HOLDER, "box one").await;
    let reply = store
        .submit_batch_for(Some(alice), &boxed_batch("ref", &["steady", "other"]))
        .await
        .unwrap();
    let read = || async {
        sqlx::query_as::<_, (bool, Option<String>)>(
            "SELECT box_layer_ref_set, box_layer_ref_hash FROM batch WHERE batch_id = $1",
        )
        .bind(&reply.batch_id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    assert_eq!(read().await, (false, None));
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    box_layer(&pool, alice, HOLDER, "box two").await;
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read().await, (true, Some(first.hash)));
}

#[sqlx::test]
async fn a_box_pin_after_a_first_static_claim_is_a_mismatch(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    profile(&pool, alice, "steady", ON).await;
    profile(&pool, alice, "other", ON).await;
    token(&pool, alice, HOLDER, "alice").await;
    box_layer(&pool, alice, HOLDER, "box one").await;
    let reply = store
        .submit_batch_for(
            Some(alice),
            &boxed_batch("static-first", &["steady", "other"]),
        )
        .await
        .unwrap();
    store.claim_job_for(&holder(), None).await.unwrap().unwrap();
    store
        .claim_job_for(&holder(), Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert!(!mismatch(&pool, &reply.job_ids[0]).await);
    assert!(mismatch(&pool, &reply.job_ids[1]).await);
}

#[sqlx::test]
async fn a_claim_with_a_malformed_stored_pin_is_refused_and_rolled_back(pool: PgPool) {
    let store = store(&pool).await;
    let alice = user(&pool, "alice").await;
    platform(&pool, "platform one").await;
    let submitted = store
        .submit_job_for(Some(alice), &request("malformed", ""))
        .await
        .unwrap();
    sqlx::query("ALTER TABLE jobs DROP CONSTRAINT jobs_platform_layer_hash_check")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE jobs SET platform_layer_hash = upper(platform_layer_hash) WHERE job_id = $1",
    )
    .bind(&submitted.job_id)
    .execute(&pool)
    .await
    .unwrap();
    let refused = store.claim_job_for(&holder(), Some(alice)).await;
    assert!(matches!(
        refused,
        Err(fleet_server::store::StoreError::OutOfRange("job layer pin"))
    ));
    let state: String = sqlx::query_scalar("SELECT state FROM jobs WHERE job_id = $1")
        .bind(&submitted.job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "QUEUED");
}
