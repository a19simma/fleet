//! `FleetWorker.GetJobLayers` over a real tonic server on a loopback port. The tests need a
//! Postgres superuser URL in `DATABASE_URL`. They live in their own binary because each one
//! binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;

use fleet_proto::v1::fleet_worker_client::FleetWorkerClient;
use fleet_proto::v1::fleet_worker_server::FleetWorker;
use fleet_proto::v1::{
    BoxLayerMode as WireMode, ClaimJobRequest, GetJobLayersRequest, Job, SubmitJobRequest,
};
use fleet_proto::{ERR_JOB_LAYER_PIN_MISMATCH, ERR_JOB_LAYERS_NOT_FOUND};
use fleet_server::auth::{BearerAuth, BoxCaller};
use fleet_server::config::Token;
use fleet_server::layers::{self, BoxLayerMode};
use fleet_server::service::{FleetService, router};
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::metadata::MetadataValue;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

const CLIENT: &str = "test-token-0123456789abcdef0123456789";
const BOX: &str = "box-token-0123456789abcdef0123456789";
const REPO: &str = "https://example.com/org/repo.git";
const HOLDER: &str = concat!("box-", "1");
const OTHER: &str = concat!("box-", "2");

type Interceptor = fn(Request<()>) -> Result<Request<()>, Status>;
type Worker = FleetWorkerClient<InterceptedService<Channel, Interceptor>>;

fn as_box(mut request: Request<()>) -> Result<Request<()>, Status> {
    let value = MetadataValue::try_from(format!("Bearer {BOX}"))
        .map_err(|err| Status::internal(err.to_string()))?;
    request.metadata_mut().insert("authorization", value);
    Ok(request)
}

async fn serve(pool: PgPool) -> Worker {
    let store = Store::new(pool);
    store.migrate().await.unwrap();
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    );
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr: SocketAddr = incoming.local_addr().unwrap();
    store
        .submit_job(&SubmitJobRequest {
            idempotency_key: "layers".to_owned(),
            prompt: "p".to_owned(),
            repo: REPO.to_owned(),
            base_ref: "main".to_owned(),
            open_pr: false,
            agent: String::new(),
            profile: String::new(),
            environment: String::new(),
            platform_off: false,
            claude_login: String::new(),
        })
        .await
        .unwrap();
    tokio::spawn(router(&store, &auth).serve_with_incoming(incoming));
    let channel = Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect_lazy();
    let interceptor: Interceptor = as_box;
    FleetWorkerClient::with_interceptor(channel, interceptor)
}

async fn claim(worker: &mut Worker) -> Job {
    worker
        .claim_job(ClaimJobRequest {
            r#box: HOLDER.to_owned(),
        })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap()
}

async fn pin_layers(
    pool: &PgPool,
    job: &Job,
) -> (layers::PlatformLayerVersion, layers::BoxLayerVersion) {
    let owner: i64 = sqlx::query_scalar("SELECT user_id FROM jobs WHERE job_id = $1")
        .bind(&job.job_id)
        .fetch_one(pool)
        .await
        .unwrap();
    let admin: i64 = sqlx::query_scalar("SELECT system_user_id()")
        .fetch_one(pool)
        .await
        .unwrap();
    layers::insert_platform(pool, admin, "platform one")
        .await
        .unwrap();
    let platform = layers::insert_platform(pool, admin, "platform two")
        .await
        .unwrap();
    layers::insert_platform(pool, admin, "platform three")
        .await
        .unwrap();
    let boxed = layers::insert_box(pool, owner, HOLDER, BoxLayerMode::Replace, "box one")
        .await
        .unwrap();
    layers::insert_box(pool, owner, HOLDER, BoxLayerMode::Append, "box two")
        .await
        .unwrap();
    sqlx::query(
        "UPDATE jobs SET platform_layer_version = $2, platform_layer_hash = $3, \
         box_layer_version = $4, box_layer_hash = $5 WHERE job_id = $1",
    )
    .bind(&job.job_id)
    .bind(platform.version)
    .bind(&platform.hash)
    .bind(boxed.version)
    .bind(&boxed.hash)
    .execute(pool)
    .await
    .unwrap();
    (platform, boxed)
}

fn read(job_id: &str, attempt: u32, box_name: &str) -> GetJobLayersRequest {
    GetJobLayersRequest {
        job_id: job_id.to_owned(),
        attempt,
        r#box: box_name.to_owned(),
    }
}

async fn refused(worker: &mut Worker, request: GetJobLayersRequest) -> Status {
    worker.get_job_layers(request).await.unwrap_err()
}

#[sqlx::test]
async fn the_lease_holder_reads_the_pinned_layers(pool: PgPool) {
    let mut worker = serve(pool.clone()).await;
    let job = claim(&mut worker).await;
    let (platform, boxed) = pin_layers(&pool, &job).await;
    let reply = worker
        .get_job_layers(read(&job.job_id, job.attempt, HOLDER))
        .await
        .unwrap()
        .into_inner();
    let got = reply.platform.unwrap();
    assert_eq!(
        (got.version, got.text.as_str(), got.hash.as_str()),
        (platform.version, "platform two", platform.hash.as_str())
    );
    let got = reply.box_layer.unwrap();
    assert_eq!(
        (
            got.version,
            got.mode(),
            got.text.as_str(),
            got.hash.as_str()
        ),
        (
            boxed.version,
            WireMode::Replace,
            "box one",
            boxed.hash.as_str()
        )
    );
}

#[sqlx::test]
async fn another_box_an_unknown_job_and_a_bad_id_get_the_same_not_found(pool: PgPool) {
    let mut worker = serve(pool.clone()).await;
    let job = claim(&mut worker).await;
    pin_layers(&pool, &job).await;
    let requests = [
        read(&job.job_id, job.attempt, OTHER),
        read(&job.job_id, job.attempt + 1, HOLDER),
        read(&job.job_id, u32::MAX, HOLDER),
        read("01ARZ3NDEKTSV4RRFFQ69G5FAV", job.attempt, HOLDER),
        read("not-a-job\r\nid", job.attempt, HOLDER),
        read("", job.attempt, HOLDER),
    ];
    for request in requests {
        let err = refused(&mut worker, request).await;
        assert_eq!(err.code(), Code::NotFound);
        assert_eq!(err.message(), ERR_JOB_LAYERS_NOT_FOUND);
    }
}

#[sqlx::test]
async fn an_expired_lease_is_refused(pool: PgPool) {
    let mut worker = serve(pool.clone()).await;
    let job = claim(&mut worker).await;
    pin_layers(&pool, &job).await;
    sqlx::query("UPDATE jobs SET lease_expires_at = now() - interval '1 second' WHERE job_id = $1")
        .bind(&job.job_id)
        .execute(&pool)
        .await
        .unwrap();
    let err = refused(&mut worker, read(&job.job_id, job.attempt, HOLDER)).await;
    assert_eq!(err.code(), Code::NotFound);
    assert_eq!(err.message(), ERR_JOB_LAYERS_NOT_FOUND);
}

#[sqlx::test]
async fn a_stored_row_that_differs_from_the_pin_is_refused(pool: PgPool) {
    let mut worker = serve(pool.clone()).await;
    let job = claim(&mut worker).await;
    let (platform, boxed) = pin_layers(&pool, &job).await;
    let wrong = layers::layer_hash("tampered");
    let cases: [(&'static str, &'static str, &str); 2] = [
        (
            "UPDATE jobs SET platform_layer_hash = $2 WHERE job_id = $1",
            "platform",
            platform.hash.as_str(),
        ),
        (
            "UPDATE jobs SET box_layer_hash = $2 WHERE job_id = $1",
            "box",
            boxed.hash.as_str(),
        ),
    ];
    for (set, layer, good) in cases {
        sqlx::query(set)
            .bind(&job.job_id)
            .bind(&wrong)
            .execute(&pool)
            .await
            .unwrap();
        let err = refused(&mut worker, read(&job.job_id, job.attempt, HOLDER)).await;
        assert_eq!(err.code(), Code::FailedPrecondition, "{layer}");
        assert_eq!(err.message(), ERR_JOB_LAYER_PIN_MISMATCH);
        sqlx::query(set)
            .bind(&job.job_id)
            .bind(good)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE jobs SET box_layer_version = 99 WHERE job_id = $1")
        .bind(&job.job_id)
        .execute(&pool)
        .await
        .unwrap();
    let err = refused(&mut worker, read(&job.job_id, job.attempt, HOLDER)).await;
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(err.message(), ERR_JOB_LAYER_PIN_MISMATCH);
}

#[sqlx::test]
async fn platform_off_returns_no_platform_layer(pool: PgPool) {
    let mut worker = serve(pool.clone()).await;
    let job = claim(&mut worker).await;
    pin_layers(&pool, &job).await;
    sqlx::query(
        "UPDATE jobs SET platform_off = true, platform_layer_version = NULL, \
         platform_layer_hash = NULL, box_layer_version = NULL, box_layer_hash = NULL \
         WHERE job_id = $1",
    )
    .bind(&job.job_id)
    .execute(&pool)
    .await
    .unwrap();
    let reply = worker
        .get_job_layers(read(&job.job_id, job.attempt, HOLDER))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(reply.platform, None);
    assert_eq!(reply.box_layer, None);
}

fn as_owner(user_id: i64, message: GetJobLayersRequest) -> Request<GetJobLayersRequest> {
    let mut request = Request::new(message);
    request.extensions_mut().insert(BoxCaller {
        token_id: 1,
        user_id,
        box_name: HOLDER.to_owned(),
    });
    request
}

#[sqlx::test]
async fn a_box_token_of_a_user_who_does_not_own_the_job_gets_not_found(pool: PgPool) {
    let mut worker = serve(pool.clone()).await;
    let job = claim(&mut worker).await;
    pin_layers(&pool, &job).await;
    let owner: i64 = sqlx::query_scalar("SELECT user_id FROM jobs WHERE job_id = $1")
        .bind(&job.job_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let stranger: i64 =
        sqlx::query_scalar("INSERT INTO users (username) VALUES ('stranger') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let svc = FleetService::new(Store::new(pool.clone()));
    let err = svc
        .get_job_layers(as_owner(stranger, read(&job.job_id, job.attempt, HOLDER)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
    assert_eq!(err.message(), ERR_JOB_LAYERS_NOT_FOUND);
    let reply = svc
        .get_job_layers(as_owner(owner, read(&job.job_id, job.attempt, HOLDER)))
        .await
        .unwrap()
        .into_inner();
    assert!(reply.platform.is_some() && reply.box_layer.is_some());
}
