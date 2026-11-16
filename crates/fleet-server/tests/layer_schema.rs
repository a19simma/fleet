//! Schema and store tests for migration 0051: the instruction layer tables and the Job layer pin
//! columns. They need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::collections::BTreeSet;

use fleet_core::BoxName;
use fleet_proto::v1::SubmitJobRequest;
use fleet_server::layers::{self, BoxLayerMode, LayerError, MAX_LAYER_TEXT_BYTES, layer_hash};
use fleet_server::store::Store;
use sqlx::PgPool;
use tokio::task::JoinSet;

const CONCURRENT_INSERTS: usize = 8;

fn constraint(err: &sqlx::Error) -> Option<String> {
    err.as_database_error()
        .and_then(sqlx::error::DatabaseError::constraint)
        .map(str::to_owned)
}

fn box_name(n: u32) -> String {
    format!("box-{n}")
}

fn long_box_name(len: usize) -> String {
    let mut name = box_name(1);
    while name.len() < len {
        name.push('0');
    }
    name
}

async fn user(pool: &PgPool, name: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn raw_platform(
    pool: &PgPool,
    version: i32,
    text: &str,
    hash: &str,
) -> Result<(), sqlx::Error> {
    let admin = user(pool, &format!("admin{version}{}", text.len())).await;
    sqlx::query(
        "INSERT INTO platform_layer_versions (version, text, hash, created_by) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(version)
    .bind(text)
    .bind(hash)
    .bind(admin)
    .execute(pool)
    .await
    .map(drop)
}

async fn raw_box(
    pool: &PgPool,
    name: &str,
    version: i32,
    mode: &str,
    text: &str,
    hash: &str,
) -> Result<(), sqlx::Error> {
    let owner = user(pool, &format!("owner{version}{}{}", name.len(), text.len())).await;
    sqlx::query(
        "INSERT INTO box_layer_versions (user_id, box_name, version, mode, text, hash) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(owner)
    .bind(name)
    .bind(version)
    .bind(mode)
    .bind(text)
    .bind(hash)
    .execute(pool)
    .await
    .map(drop)
}

fn refused(result: Result<(), sqlx::Error>) -> String {
    constraint(&result.unwrap_err()).unwrap()
}

fn over_cap_in_bytes_only() -> String {
    let text = "\u{e9}".repeat(MAX_LAYER_TEXT_BYTES / 2 + 1);
    assert!(text.chars().count() <= MAX_LAYER_TEXT_BYTES);
    assert!(text.len() > MAX_LAYER_TEXT_BYTES);
    text
}

#[sqlx::test]
async fn platform_row_at_the_cap_is_accepted(pool: PgPool) {
    let text = "a".repeat(MAX_LAYER_TEXT_BYTES);
    raw_platform(&pool, 1, &text, &layer_hash(&text))
        .await
        .unwrap();
}

#[sqlx::test]
async fn platform_version_zero_is_refused(pool: PgPool) {
    let got = refused(raw_platform(&pool, 0, "t", &layer_hash("t")).await);
    assert_eq!(got, "platform_layer_versions_version_check");
}

#[sqlx::test]
async fn platform_text_over_the_cap_is_refused(pool: PgPool) {
    let text = over_cap_in_bytes_only();
    let got = refused(raw_platform(&pool, 1, &text, &layer_hash(&text)).await);
    assert_eq!(got, "platform_layer_versions_text_check");
}

#[sqlx::test]
async fn platform_uppercase_hash_is_refused(pool: PgPool) {
    let hash = layer_hash("t").to_uppercase();
    let got = refused(raw_platform(&pool, 1, "t", &hash).await);
    assert_eq!(got, "platform_layer_versions_hash_check");
}

#[sqlx::test]
async fn platform_hash_of_other_text_is_refused(pool: PgPool) {
    let got = refused(raw_platform(&pool, 1, "t", &layer_hash("u")).await);
    assert_eq!(got, "platform_layer_versions_hash_matches");
}

#[sqlx::test]
async fn box_row_at_the_caps_is_accepted(pool: PgPool) {
    let text = "a".repeat(MAX_LAYER_TEXT_BYTES);
    let name = long_box_name(64);
    raw_box(&pool, &name, 1, "append", &text, &layer_hash(&text))
        .await
        .unwrap();
    raw_box(&pool, &box_name(2), 1, "replace", "t", &layer_hash("t"))
        .await
        .unwrap();
}

#[sqlx::test]
async fn box_name_outside_the_shape_is_refused(pool: PgPool) {
    let got = refused(raw_box(&pool, "alpha", 1, "append", "t", &layer_hash("t")).await);
    assert_eq!(got, "box_layer_versions_box_name_check");
}

#[sqlx::test]
async fn box_name_over_64_bytes_is_refused(pool: PgPool) {
    let name = long_box_name(65);
    let got = refused(raw_box(&pool, &name, 1, "append", "t", &layer_hash("t")).await);
    assert_eq!(got, "box_layer_versions_box_name_check");
}

#[sqlx::test]
async fn box_version_zero_is_refused(pool: PgPool) {
    let got = refused(raw_box(&pool, &box_name(1), 0, "append", "t", &layer_hash("t")).await);
    assert_eq!(got, "box_layer_versions_version_check");
}

#[sqlx::test]
async fn box_unknown_mode_is_refused(pool: PgPool) {
    let got = refused(raw_box(&pool, &box_name(1), 1, "prepend", "t", &layer_hash("t")).await);
    assert_eq!(got, "box_layer_versions_mode_check");
}

#[sqlx::test]
async fn box_text_over_the_cap_is_refused(pool: PgPool) {
    let text = over_cap_in_bytes_only();
    let got = refused(raw_box(&pool, &box_name(1), 1, "append", &text, &layer_hash(&text)).await);
    assert_eq!(got, "box_layer_versions_text_check");
}

#[sqlx::test]
async fn box_uppercase_hash_is_refused(pool: PgPool) {
    let hash = layer_hash("t").to_uppercase();
    let got = refused(raw_box(&pool, &box_name(1), 1, "append", "t", &hash).await);
    assert_eq!(got, "box_layer_versions_hash_check");
}

#[sqlx::test]
async fn box_hash_of_other_text_is_refused(pool: PgPool) {
    let got = refused(raw_box(&pool, &box_name(1), 1, "append", "t", &layer_hash("u")).await);
    assert_eq!(got, "box_layer_versions_hash_matches");
}

fn request(key: &str) -> SubmitJobRequest {
    SubmitJobRequest {
        idempotency_key: key.into(),
        prompt: "do it".into(),
        repo: "https://example.com/r.git".into(),
        base_ref: "main".into(),
        open_pr: true,
        ..SubmitJobRequest::default()
    }
}

struct Pins {
    platform_version: Option<i32>,
    platform_hash: Option<String>,
    platform_off: bool,
    box_version: Option<i32>,
    box_hash: Option<String>,
    box_mismatch: bool,
}

impl Pins {
    fn none() -> Self {
        Self {
            platform_version: None,
            platform_hash: None,
            platform_off: false,
            box_version: None,
            box_hash: None,
            box_mismatch: false,
        }
    }

    fn all() -> Self {
        Self {
            platform_version: Some(1),
            platform_hash: Some(layer_hash("p")),
            platform_off: false,
            box_version: Some(1),
            box_hash: Some(layer_hash("b")),
            box_mismatch: true,
        }
    }
}

async fn set_pins(pool: &PgPool, pins: Pins) -> Result<(), sqlx::Error> {
    let job = Store::new(pool.clone())
        .submit_job(&request("k"))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE jobs SET platform_layer_version = $2, platform_layer_hash = $3, \
         platform_off = $4, box_layer_version = $5, box_layer_hash = $6, \
         box_layer_mismatch = $7 WHERE job_id = $1",
    )
    .bind(&job.job_id)
    .bind(pins.platform_version)
    .bind(pins.platform_hash)
    .bind(pins.platform_off)
    .bind(pins.box_version)
    .bind(pins.box_hash)
    .bind(pins.box_mismatch)
    .execute(pool)
    .await
    .map(drop)
}

#[sqlx::test]
async fn a_new_job_has_no_layer_pins(pool: PgPool) {
    let job = Store::new(pool.clone())
        .submit_job(&request("k"))
        .await
        .unwrap();
    let row: String = sqlx::query_scalar(
        "SELECT concat_ws(',', platform_layer_version IS NULL, platform_layer_hash IS NULL, \
         platform_off, box_layer_version IS NULL, box_layer_hash IS NULL, box_layer_mismatch) \
         FROM jobs WHERE job_id = $1",
    )
    .bind(&job.job_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row, "t,t,f,t,t,f");
}

#[sqlx::test]
async fn job_with_every_pin_set_is_accepted(pool: PgPool) {
    set_pins(&pool, Pins::all()).await.unwrap();
}

#[sqlx::test]
async fn job_with_no_pin_set_is_accepted(pool: PgPool) {
    set_pins(&pool, Pins::none()).await.unwrap();
}

#[sqlx::test]
async fn job_with_platform_off_and_no_platform_pin_is_accepted(pool: PgPool) {
    let pins = Pins {
        platform_off: true,
        ..Pins::none()
    };
    set_pins(&pool, pins).await.unwrap();
}

#[sqlx::test]
async fn job_platform_version_without_hash_is_refused(pool: PgPool) {
    let pins = Pins {
        platform_hash: None,
        ..Pins::all()
    };
    assert_eq!(
        refused(set_pins(&pool, pins).await),
        "jobs_platform_layer_pin_together"
    );
}

#[sqlx::test]
async fn job_platform_hash_without_version_is_refused(pool: PgPool) {
    let pins = Pins {
        platform_version: None,
        ..Pins::all()
    };
    assert_eq!(
        refused(set_pins(&pool, pins).await),
        "jobs_platform_layer_pin_together"
    );
}

#[sqlx::test]
async fn job_platform_version_zero_is_refused(pool: PgPool) {
    let pins = Pins {
        platform_version: Some(0),
        ..Pins::all()
    };
    assert_eq!(
        refused(set_pins(&pool, pins).await),
        "jobs_platform_layer_version_check"
    );
}

#[sqlx::test]
async fn job_platform_hash_of_wrong_shape_is_refused(pool: PgPool) {
    let pins = Pins {
        platform_hash: Some(layer_hash("p").to_uppercase()),
        ..Pins::all()
    };
    assert_eq!(
        refused(set_pins(&pool, pins).await),
        "jobs_platform_layer_hash_check"
    );
}

#[sqlx::test]
async fn job_platform_off_with_a_platform_pin_is_refused(pool: PgPool) {
    let pins = Pins {
        platform_off: true,
        ..Pins::all()
    };
    assert_eq!(
        refused(set_pins(&pool, pins).await),
        "jobs_platform_off_without_pin"
    );
}

#[sqlx::test]
async fn job_box_version_without_hash_is_refused(pool: PgPool) {
    let pins = Pins {
        box_hash: None,
        box_mismatch: false,
        ..Pins::all()
    };
    assert_eq!(
        refused(set_pins(&pool, pins).await),
        "jobs_box_layer_pin_together"
    );
}

#[sqlx::test]
async fn job_box_hash_without_version_is_refused(pool: PgPool) {
    let pins = Pins {
        box_version: None,
        box_mismatch: false,
        ..Pins::all()
    };
    assert_eq!(
        refused(set_pins(&pool, pins).await),
        "jobs_box_layer_pin_together"
    );
}

#[sqlx::test]
async fn job_box_version_zero_is_refused(pool: PgPool) {
    let pins = Pins {
        box_version: Some(0),
        ..Pins::all()
    };
    assert_eq!(
        refused(set_pins(&pool, pins).await),
        "jobs_box_layer_version_check"
    );
}

#[sqlx::test]
async fn job_box_hash_of_wrong_shape_is_refused(pool: PgPool) {
    let pins = Pins {
        box_hash: Some("g".repeat(64)),
        ..Pins::all()
    };
    assert_eq!(
        refused(set_pins(&pool, pins).await),
        "jobs_box_layer_hash_check"
    );
}

#[sqlx::test]
async fn job_box_mismatch_without_a_box_pin_is_refused(pool: PgPool) {
    let pins = Pins {
        box_mismatch: true,
        ..Pins::none()
    };
    assert_eq!(
        refused(set_pins(&pool, pins).await),
        "jobs_box_layer_mismatch_needs_pin"
    );
}

#[sqlx::test]
async fn platform_versions_count_up_and_read_back(pool: PgPool) {
    let admin = user(&pool, "root").await;
    assert_eq!(layers::latest_platform(&pool).await.unwrap(), None);
    let first = layers::insert_platform(&pool, admin, "one").await.unwrap();
    let second = layers::insert_platform(&pool, admin, "two").await.unwrap();
    assert_eq!((first.version, second.version), (1, 2));
    assert_eq!(second.hash, layer_hash("two"));
    assert_eq!(layers::latest_platform(&pool).await.unwrap(), Some(second));
    assert_eq!(
        layers::platform_version(&pool, 1).await.unwrap(),
        Some(first)
    );
    assert_eq!(layers::platform_version(&pool, 3).await.unwrap(), None);
}

#[sqlx::test]
async fn platform_insert_over_the_cap_stores_nothing(pool: PgPool) {
    let admin = user(&pool, "root").await;
    let err = layers::insert_platform(&pool, admin, &over_cap_in_bytes_only())
        .await
        .unwrap_err();
    assert!(matches!(err, LayerError::TooLarge), "{err:?}");
    assert_eq!(layers::latest_platform(&pool).await.unwrap(), None);
}

#[sqlx::test]
async fn concurrent_platform_inserts_take_distinct_versions(pool: PgPool) {
    let admin = user(&pool, "root").await;
    let mut tasks = JoinSet::new();
    for n in 0..CONCURRENT_INSERTS {
        let pool = pool.clone();
        tasks.spawn(async move {
            layers::insert_platform(&pool, admin, &format!("text {n}"))
                .await
                .unwrap()
                .version
        });
    }
    let versions: BTreeSet<i32> = tasks.join_all().await.into_iter().collect();
    let want: BTreeSet<i32> = (1..=8).collect();
    assert_eq!(versions, want);
}

#[sqlx::test]
async fn box_versions_count_per_user_and_box(pool: PgPool) {
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let one = box_name(1);
    let two = box_name(2);
    let one_name = one.parse::<BoxName>().unwrap();
    let two_name = two.parse::<BoxName>().unwrap();
    assert_eq!(
        layers::latest_box(&pool, alice, &one_name).await.unwrap(),
        None
    );
    let a1 = layers::insert_box(&pool, alice, &one, BoxLayerMode::Append, "a")
        .await
        .unwrap();
    let a2 = layers::insert_box(&pool, alice, &one, BoxLayerMode::Replace, "b")
        .await
        .unwrap();
    let b1 = layers::insert_box(&pool, bob, &one, BoxLayerMode::Append, "c")
        .await
        .unwrap();
    let c1 = layers::insert_box(&pool, alice, &two, BoxLayerMode::Append, "d")
        .await
        .unwrap();
    assert_eq!(
        (a1.version, a2.version, b1.version, c1.version),
        (1, 2, 1, 1)
    );
    assert_eq!(a2.mode, BoxLayerMode::Replace);
    assert_eq!(a2.hash, layer_hash("b"));
    assert_eq!(
        layers::latest_box(&pool, alice, &one_name).await.unwrap(),
        Some(a2)
    );
    assert_eq!(
        layers::box_version(&pool, alice, &one_name, 1)
            .await
            .unwrap(),
        Some(a1)
    );
    assert_eq!(
        layers::latest_box(&pool, bob, &one_name).await.unwrap(),
        Some(b1)
    );
    assert_eq!(
        layers::box_version(&pool, bob, &one_name, 2).await.unwrap(),
        None
    );
    assert_eq!(
        layers::latest_box(&pool, bob, &two_name).await.unwrap(),
        None
    );
}

#[sqlx::test]
async fn box_insert_over_the_cap_stores_nothing(pool: PgPool) {
    let alice = user(&pool, "alice").await;
    let one = box_name(1);
    let err = layers::insert_box(
        &pool,
        alice,
        &one,
        BoxLayerMode::Append,
        &over_cap_in_bytes_only(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, LayerError::TooLarge), "{err:?}");
    assert_eq!(
        layers::latest_box(&pool, alice, &one.parse::<BoxName>().unwrap())
            .await
            .unwrap(),
        None
    );
}

#[sqlx::test]
async fn concurrent_box_inserts_take_distinct_versions(pool: PgPool) {
    let alice = user(&pool, "alice").await;
    let mut tasks = JoinSet::new();
    for n in 0..CONCURRENT_INSERTS {
        let pool = pool.clone();
        tasks.spawn(async move {
            layers::insert_box(
                &pool,
                alice,
                &box_name(1),
                BoxLayerMode::Append,
                &format!("text {n}"),
            )
            .await
            .unwrap()
            .version
        });
    }
    let versions: BTreeSet<i32> = tasks.join_all().await.into_iter().collect();
    let want: BTreeSet<i32> = (1..=8).collect();
    assert_eq!(versions, want);
}
