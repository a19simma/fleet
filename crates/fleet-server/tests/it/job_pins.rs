//! `FleetJobs.GetJobPins`: only the owner reads the Profile, Platform layer and Box layer pins
//! of a Job; every other caller, an admin included, gets one fixed refusal. The tests call the
//! handler with a [`Caller`] extension and drive [`BearerAuth::resolve`] and the auth layer for
//! the token classes. They need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use fleet_core::BoxName;
use fleet_proto::v1::fleet_jobs_server::FleetJobs;
use fleet_proto::v1::{GetJobPinsReply, GetJobPinsRequest, LayerPin, ProfileRef, SubmitJobRequest};
use fleet_proto::{ERR_JOB_NOT_FOUND, ERR_JOB_PINS_NEED_USER_TOKEN};
use fleet_server::auth::{BearerAuth, BoxCaller, Caller};
use fleet_server::config::Token;
use fleet_server::cred::users::{BoxTokenLabel, BoxTokenTtl, Users};
use fleet_server::service::FleetService;
use fleet_server::store::Store;
use sqlx::PgPool;
use std::convert::Infallible;
use std::future::{Ready, ready};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use tonic::body::Body;
use tonic::codegen::http;
use tonic::{Code, Request, Status};
use tower::{Layer, Service, ServiceExt};

const BOX: &str = "box-token-0123456789abcdef0123456789";
const CLIENT: &str = "client-token-0123456789abcdef012345";
const PATH: &str = "/fleet.v1.FleetJobs/GetJobPins";
const REPO: &str = "https://example.com/org/repo.git";
const UNKNOWN: &str = "00000000000000000000000000";
const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct World {
    svc: FleetService,
    pool: PgPool,
    alice: i64,
    bob: i64,
    admin: i64,
    job: String,
}

fn submit(key: &str, profile: &str) -> SubmitJobRequest {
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

async fn user(pool: &PgPool, name: &str, is_admin: bool) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username, is_admin) VALUES ($1, $2) RETURNING id")
        .bind(name)
        .bind(is_admin)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn world(pool: PgPool) -> World {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let alice = user(&pool, "alice", false).await;
    let bob = user(&pool, "bob", false).await;
    let admin = user(&pool, "root", true).await;
    let job = store
        .submit_job_for(Some(alice), &submit("alice-job", ""))
        .await
        .unwrap()
        .job_id;
    World {
        svc: FleetService::new(store),
        pool,
        alice,
        bob,
        admin,
        job,
    }
}

fn pins_request(caller: Option<Caller>, job_id: &str) -> Request<GetJobPinsRequest> {
    let mut request = Request::new(GetJobPinsRequest {
        job_id: job_id.to_owned(),
    });
    if let Some(caller) = caller {
        request.extensions_mut().insert(caller);
    }
    request
}

const fn plain(user_id: i64) -> Caller {
    Caller {
        user_id,
        is_admin: false,
    }
}

async fn pins(w: &World, caller: Option<Caller>, job_id: &str) -> Result<GetJobPinsReply, Status> {
    w.svc
        .get_job_pins(pins_request(caller, job_id))
        .await
        .map(tonic::Response::into_inner)
}

async fn set(w: &World, sql: &'static str) {
    sqlx::query(sql)
        .bind(&w.job)
        .execute(&w.pool)
        .await
        .unwrap();
}

fn assert_hidden(result: Result<GetJobPinsReply, Status>) {
    let status = result.unwrap_err();
    assert_eq!(status.code(), Code::NotFound, "{status:?}");
    assert_eq!(status.message(), ERR_JOB_NOT_FOUND);
}

fn auth(users: &Users) -> BearerAuth {
    BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    )
    .with_users(users.clone())
}

fn bearer(token: &str) -> Vec<u8> {
    format!("Bearer {token}").into_bytes()
}

#[sqlx::test]
async fn the_owner_reads_a_job_with_no_pins(pool: PgPool) {
    let w = world(pool).await;
    let got = pins(&w, Some(plain(w.alice)), &w.job).await.unwrap();
    assert_eq!(got, GetJobPinsReply::default());
}

#[sqlx::test]
async fn an_admin_who_does_not_own_the_job_gets_not_found(pool: PgPool) {
    let w = world(pool).await;
    set(
        &w,
        "UPDATE jobs SET platform_layer_version = 2, platform_layer_hash = repeat('a', 64) WHERE job_id = $1",
    )
    .await;
    let owner = pins(&w, Some(plain(w.alice)), &w.job).await.unwrap();
    assert_eq!(owner.platform.unwrap().version, 2);
    let admin = Some(Caller {
        user_id: w.admin,
        is_admin: true,
    });
    assert_hidden(pins(&w, admin, &w.job).await);
}

#[sqlx::test]
async fn an_admin_flag_on_the_caller_without_the_stored_flag_is_not_found(pool: PgPool) {
    let w = world(pool).await;
    let stale = Some(Caller {
        user_id: w.bob,
        is_admin: true,
    });
    assert_hidden(pins(&w, stale, &w.job).await);
}

#[sqlx::test]
async fn another_user_gets_not_found(pool: PgPool) {
    let w = world(pool).await;
    assert!(pins(&w, Some(plain(w.alice)), &w.job).await.is_ok());
    assert_hidden(pins(&w, Some(plain(w.bob)), &w.job).await);
}

#[sqlx::test]
async fn an_unknown_job_gets_the_same_not_found(pool: PgPool) {
    let w = world(pool).await;
    assert_hidden(pins(&w, Some(plain(w.alice)), UNKNOWN).await);
    assert_hidden(pins(&w, Some(plain(w.admin)), UNKNOWN).await);
}

#[sqlx::test]
async fn an_invalid_job_id_gets_the_same_not_found(pool: PgPool) {
    let w = world(pool).await;
    for id in ["", "a b", "x\ny", &"0".repeat(300)] {
        assert_hidden(pins(&w, Some(plain(w.alice)), id).await);
    }
}

#[sqlx::test]
async fn a_box_token_is_refused(pool: PgPool) {
    let w = world(pool).await;
    let users = Users::new(w.pool.clone());
    let name = BoxName::new(&format!("box-{}", 1)).unwrap();
    let token = users
        .issue_box_token(
            w.alice,
            &name,
            &BoxTokenLabel::new("t").unwrap(),
            BoxTokenTtl::default(),
        )
        .await
        .unwrap();
    let token = String::from_utf8(token.token.expose().to_vec()).unwrap();
    let err = auth(&users)
        .resolve(PATH, Some(&bearer(&token)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert_eq!(err.message(), "bearer token not valid for this service");
    let err = auth(&users)
        .resolve(PATH, Some(&bearer(BOX)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    let mut request = pins_request(None, &w.job);
    request.extensions_mut().insert(BoxCaller {
        token_id: 1,
        user_id: w.alice,
        box_name: name.as_str().to_owned(),
    });
    let status = w.svc.get_job_pins(request).await.unwrap_err();
    assert_eq!(status.code(), Code::PermissionDenied);
    assert_eq!(status.message(), ERR_JOB_PINS_NEED_USER_TOKEN);
}

#[derive(Clone, Default)]
struct Counting(Arc<AtomicUsize>);

impl Service<http::Request<Body>> for Counting {
    type Response = http::Response<Body>;
    type Error = Infallible;
    type Future = Ready<Result<Self::Response, Infallible>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: http::Request<Body>) -> Self::Future {
        self.0.fetch_add(1, Ordering::SeqCst);
        ready(Ok(http::Response::new(Body::empty())))
    }
}

async fn bootstrap_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM users WHERE username = 'bootstrap'")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn through_layer(users: &Users, path: &str, token: &str) -> (usize, http::Response<Body>) {
    let inner = Counting::default();
    let service = auth(users).layer(inner.clone());
    let request = http::Request::builder()
        .uri(format!("http://fleet{path}"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let response = service.oneshot(request).await.unwrap();
    (inner.0.load(Ordering::SeqCst), response)
}

#[sqlx::test]
async fn the_static_client_token_is_refused_before_the_bootstrap_mapping(pool: PgPool) {
    let w = world(pool).await;
    let users = Users::new(w.pool.clone());
    assert_eq!(bootstrap_rows(&w.pool).await, 0);
    let err = auth(&users)
        .resolve(PATH, Some(&bearer(CLIENT)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert_eq!(err.message(), ERR_JOB_PINS_NEED_USER_TOKEN);
    let (calls, response) = through_layer(&users, PATH, CLIENT).await;
    assert_eq!(calls, 0);
    let status = Status::from_header_map(response.headers()).unwrap();
    assert_eq!(status.code(), Code::PermissionDenied);
    assert_eq!(status.message(), ERR_JOB_PINS_NEED_USER_TOKEN);
    assert_eq!(bootstrap_rows(&w.pool).await, 0);
    let (calls, _) = through_layer(&users, "/fleet.v1.FleetJobs/ListJobs", CLIENT).await;
    assert_eq!(calls, 1);
    assert_eq!(bootstrap_rows(&w.pool).await, 1);
}

#[test]
fn the_static_client_token_is_refused_without_a_user_store() {
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    );
    let err = auth.check(PATH, Some(&bearer(CLIENT))).unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert_eq!(err.message(), ERR_JOB_PINS_NEED_USER_TOKEN);
    assert!(
        auth.check("/fleet.v1.FleetJobs/ListJobs", Some(&bearer(CLIENT)))
            .is_ok()
    );
}

#[sqlx::test]
async fn no_auth_is_refused(pool: PgPool) {
    let w = world(pool).await;
    let users = Users::new(w.pool.clone());
    let err = auth(&users).resolve(PATH, None).await.unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated);
    assert_eq!(err.message(), "missing or invalid bearer token");
    let status = pins(&w, None, &w.job).await.unwrap_err();
    assert_eq!(status.code(), Code::PermissionDenied);
    assert_eq!(status.message(), ERR_JOB_PINS_NEED_USER_TOKEN);
}

#[sqlx::test]
async fn a_pinned_platform_layer_is_returned(pool: PgPool) {
    let w = world(pool).await;
    set(
        &w,
        "UPDATE jobs SET platform_layer_version = 3, platform_layer_hash = repeat('a', 64) WHERE job_id = $1",
    )
    .await;
    let got = pins(&w, Some(plain(w.alice)), &w.job).await.unwrap();
    assert_eq!(
        got.platform,
        Some(LayerPin {
            version: 3,
            hash: HASH_A.to_owned(),
        })
    );
    assert!(!got.platform_off);
}

#[sqlx::test]
async fn a_platform_layer_turned_off_reports_off_and_no_pin(pool: PgPool) {
    let w = world(pool).await;
    set(&w, "UPDATE jobs SET platform_off = true WHERE job_id = $1").await;
    let got = pins(&w, Some(plain(w.alice)), &w.job).await.unwrap();
    assert_eq!(got.platform, None);
    assert!(got.platform_off);
}

#[sqlx::test]
async fn no_platform_layer_reports_neither_pin_nor_off(pool: PgPool) {
    let w = world(pool).await;
    let got = pins(&w, Some(plain(w.alice)), &w.job).await.unwrap();
    assert_eq!(got.platform, None);
    assert!(!got.platform_off);
}

#[sqlx::test]
async fn a_pinned_box_layer_is_returned(pool: PgPool) {
    let w = world(pool).await;
    set(
        &w,
        "UPDATE jobs SET box_layer_version = 4, box_layer_hash = repeat('b', 64) WHERE job_id = $1",
    )
    .await;
    let got = pins(&w, Some(plain(w.alice)), &w.job).await.unwrap();
    assert_eq!(
        got.box_layer,
        Some(LayerPin {
            version: 4,
            hash: HASH_B.to_owned(),
        })
    );
    assert!(!got.box_layer_mismatch);
}

#[sqlx::test]
async fn a_box_layer_mismatch_is_flagged(pool: PgPool) {
    let w = world(pool).await;
    set(
        &w,
        "UPDATE jobs SET box_layer_version = 1, box_layer_hash = repeat('b', 64), \
         box_layer_mismatch = true WHERE job_id = $1",
    )
    .await;
    let got = pins(&w, Some(plain(w.alice)), &w.job).await.unwrap();
    assert!(got.box_layer_mismatch);
    assert_eq!(got.box_layer.unwrap().version, 1);
}

#[sqlx::test]
async fn a_job_with_no_profile_has_no_profile_ref(pool: PgPool) {
    let w = world(pool).await;
    let got = pins(&w, Some(plain(w.alice)), &w.job).await.unwrap();
    assert_eq!(got.profile, None);
}

#[sqlx::test]
async fn a_pinned_profile_is_returned_as_name_version_and_hash(pool: PgPool) {
    let w = world(pool).await;
    fleet_server::profiles::create_owned(
        &w.pool,
        Some(w.alice),
        None,
        "alpha",
        fleet_server::profiles::ProfileContent::Json(r#"{"claude_md":"one"}"#),
    )
    .await
    .unwrap();
    let job = Store::new(w.pool.clone())
        .submit_job_for(Some(w.alice), &submit("with-profile", "alpha"))
        .await
        .unwrap();
    let stored: String =
        sqlx::query_scalar("SELECT encode(profile_hash, 'hex') FROM jobs WHERE job_id = $1")
            .bind(&job.job_id)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    let got = pins(&w, Some(plain(w.alice)), &job.job_id).await.unwrap();
    assert_eq!(
        got.profile,
        Some(ProfileRef {
            name: "alpha".to_owned(),
            version: 1,
            hash: stored,
        })
    );
}
