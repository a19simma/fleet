//! `FleetWorker.ReportJob` credential limit requeue (ADR-0086) over a real tonic server on a
//! loopback port.
//! The tests need a Postgres superuser URL in `DATABASE_URL`. They live in their own binary
//! because each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_core::credential::{CredentialKind, CredentialShape, Secret};
use fleet_core::pool::CredentialLabel;
use fleet_proto::v1::fleet_worker_client::FleetWorkerClient;
use fleet_proto::v1::{
    ClaimJobRequest, CredentialLimitObservation, GetJobCredentialsRequest, Job, JobErrorClass,
    JobState, LimitReason, LimitSource, LimitStatus, LimitWindow, ReportJobRequest,
    SubmitJobRequest,
};
use fleet_server::auth::BearerAuth;
use fleet_server::config::Token;
use fleet_server::cred::clock::{Clock, ManualClock};
use fleet_server::cred::github::{GithubApi, GithubError, GithubUser};
use fleet_server::cred::limit::REASON_RESET_AT;
use fleet_server::cred::store::CredentialStore;
use fleet_server::cred::{CredentialService, FileSealer};
use fleet_server::service::router_with;
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::metadata::MetadataValue;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

const BOX: &str = "box-token-0123456789abcdef0123456789";
const CLIENT: &str = "client-token-0123456789abcdef012345";
const REPO: &str = "https://github.com/org/repo.git";
const PAT: &str = "github_pat_11ABCDEFG0abcdefghijklmnop";
const OAT_A: &str = "sk-ant-oat01-abcdefghijklmnopqrstuv";
const OAT_B: &str = "sk-ant-oat01-zyxwvutsrqponmlkjihgfe";
const SUB: CredentialKind = CredentialKind::ClaudeSubscriptionToken;
const HOUR_MS: u64 = 3_600_000;

static KEY_FILES: AtomicUsize = AtomicUsize::new(0);

type Interceptor = fn(Request<()>) -> Result<Request<()>, Status>;
type Worker = FleetWorkerClient<InterceptedService<Channel, Interceptor>>;

struct NoGithub;

#[tonic::async_trait]
impl GithubApi for NoGithub {
    async fn user(&self, _token: &Secret) -> Result<GithubUser, GithubError> {
        Err(GithubError::Unavailable)
    }
}

fn box_a() -> String {
    format!("box-{}", 1)
}

fn as_box(mut request: Request<()>) -> Result<Request<()>, Status> {
    let value = MetadataValue::try_from(format!("Bearer {BOX}"))
        .map_err(|err| Status::internal(err.to_string()))?;
    request.metadata_mut().insert("authorization", value);
    Ok(request)
}

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

struct World {
    pool: PgPool,
    worker: Worker,
    job: Job,
}

async fn world(pool: PgPool) -> World {
    world_with(pool, None).await
}

async fn world_with(pool: PgPool, clock: Option<Arc<dyn Clock>>) -> World {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let alice: i64 =
        sqlx::query_scalar("INSERT INTO users (username) VALUES ('alice') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let path = std::env::temp_dir().join(format!(
        "fleet-requeue-rpc-{}-{}.keys",
        std::process::id(),
        KEY_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    let mut creds = CredentialStore::new(pool.clone(), Arc::new(sealer.unwrap()));
    if let Some(clock) = clock {
        creds = creds.with_clock(clock);
    }
    let static_secret = CredentialShape::StaticSecret;
    for (kind, value, label) in [
        (CredentialKind::GithubPat, PAT, None),
        (SUB, OAT_A, None),
        (SUB, OAT_B, Some("second")),
    ] {
        let label = label.map(|l| CredentialLabel::new(l).unwrap());
        creds
            .put_labelled(
                alice,
                "github.com",
                kind,
                label.as_ref(),
                static_secret,
                Secret::new(value.into()),
                None,
                None,
            )
            .await
            .unwrap();
    }
    let service = CredentialService::new(creds, Arc::new(NoGithub));
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    );
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr: SocketAddr = incoming.local_addr().unwrap();
    tokio::spawn(router_with(&store, &auth, Some(service)).serve_with_incoming(incoming));
    let channel = Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect_lazy();
    let mut worker: Worker = FleetWorkerClient::with_interceptor(channel, as_box);
    store
        .submit_job_for(
            Some(alice),
            &SubmitJobRequest {
                idempotency_key: "k1".to_owned(),
                prompt: "add hello.txt".to_owned(),
                repo: REPO.to_owned(),
                base_ref: "main".to_owned(),
                open_pr: false,
                agent: String::new(),
                profile: String::new(),
                environment: String::new(),
                platform_off: false,
                claude_login: String::new(),
            },
        )
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET agent = 'claude'")
        .execute(&pool)
        .await
        .unwrap();
    let job = worker
        .claim_job(ClaimJobRequest { r#box: box_a() })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    worker
        .get_job_credentials(GetJobCredentialsRequest {
            job_id: job.job_id.clone(),
            attempt: job.attempt,
            r#box: box_a(),
        })
        .await
        .unwrap();
    World { pool, worker, job }
}

fn exhausted() -> CredentialLimitObservation {
    CredentialLimitObservation {
        kind: SUB.wire_name().to_owned(),
        window: LimitWindow::FiveHour.into(),
        status: LimitStatus::Exhausted.into(),
        remaining: Some(0),
        limit: Some(100),
        utilization_bp: Some(10_000),
        reset_at_ms: Some(now_ms() + HOUR_MS),
        observed_at_ms: now_ms(),
        source: LimitSource::Header.into(),
        reason: LimitReason::RateLimited.into(),
    }
}

impl World {
    async fn fail(&mut self, error_class: Option<i32>) -> Result<(), Status> {
        self.end(JobState::Failed, Some("agent stopped"), error_class)
            .await
    }

    async fn end(
        &mut self,
        terminal: JobState,
        error: Option<&str>,
        error_class: Option<i32>,
    ) -> Result<(), Status> {
        self.worker
            .report_job(ReportJobRequest {
                job_id: self.job.job_id.clone(),
                attempt: self.job.attempt,
                r#box: box_a(),
                phase: "reported".to_owned(),
                terminal_state: Some(terminal.into()),
                error: error.map(str::to_owned),
                limits: vec![exhausted()],
                error_class,
                ..Default::default()
            })
            .await
            .map(|_| ())
    }

    async fn state(&self) -> (String, i32, i16, String) {
        sqlx::query_as(
            "SELECT state, attempt, credential_requeues, phase FROM jobs WHERE job_id = $1",
        )
        .bind(&self.job.job_id)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn limit_rows(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM credential_limits")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn picked(&self, attempt: u32) -> i64 {
        sqlx::query_scalar(
            "SELECT credential_id FROM job_credential_pick WHERE job_id = $1 AND attempt = $2",
        )
        .bind(&self.job.job_id)
        .bind(i32::try_from(attempt).unwrap())
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }
}

#[sqlx::test]
async fn a_credential_limit_failure_requeues_and_the_next_claim_picks_the_other_member(
    pool: PgPool,
) {
    let mut w = world(pool).await;
    let first = w.picked(1).await;
    w.fail(Some(JobErrorClass::CredentialLimit.into()))
        .await
        .unwrap();
    let (state, attempt, requeues, phase) = w.state().await;
    assert_eq!((state.as_str(), attempt, requeues), ("QUEUED", 1, 1));
    assert_eq!(phase, "reported");
    assert_eq!(w.limit_rows().await, 1);
    let job = w
        .worker
        .claim_job(ClaimJobRequest { r#box: box_a() })
        .await
        .unwrap()
        .into_inner()
        .job
        .unwrap();
    assert_eq!(job.attempt, 2);
    w.worker
        .get_job_credentials(GetJobCredentialsRequest {
            job_id: job.job_id.clone(),
            attempt: job.attempt,
            r#box: box_a(),
        })
        .await
        .unwrap();
    assert_ne!(w.picked(2).await, first);
}

#[sqlx::test]
async fn report_job_reads_receive_time_from_the_store_clock(pool: PgPool) {
    let behind = SystemTime::now() - Duration::from_secs(40 * 24 * 60 * 60);
    let mut w = world_with(pool, Some(Arc::new(ManualClock::new(behind)))).await;
    let err = w
        .fail(Some(JobErrorClass::CredentialLimit.into()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert_eq!(err.message(), REASON_RESET_AT);
    let (state, _, requeues, _) = w.state().await;
    assert_eq!((state.as_str(), requeues), ("RUNNING", 0));
    assert_eq!(w.limit_rows().await, 0);
}

#[sqlx::test]
async fn a_success_with_an_exhausted_observation_records_the_limit_and_never_requeues(
    pool: PgPool,
) {
    let mut w = world(pool).await;
    w.end(JobState::Succeeded, None, None).await.unwrap();
    let (state, attempt, requeues, _) = w.state().await;
    assert_eq!((state.as_str(), attempt, requeues), ("SUCCEEDED", 1, 0));
    let status: String = sqlx::query_scalar("SELECT status FROM credential_limits")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(status, "exhausted");
}

#[sqlx::test]
async fn a_success_carrying_the_limit_class_still_never_requeues(pool: PgPool) {
    let mut w = world(pool).await;
    w.end(
        JobState::Succeeded,
        None,
        Some(JobErrorClass::CredentialLimit.into()),
    )
    .await
    .unwrap();
    let (state, attempt, requeues, _) = w.state().await;
    assert_eq!((state.as_str(), attempt, requeues), ("SUCCEEDED", 1, 0));
    assert_eq!(w.limit_rows().await, 1);
}

#[sqlx::test]
async fn a_failure_with_no_class_stays_failed(pool: PgPool) {
    let mut w = world(pool).await;
    w.fail(None).await.unwrap();
    let (state, _, requeues, _) = w.state().await;
    assert_eq!((state.as_str(), requeues), ("FAILED", 0));
    assert_eq!(w.limit_rows().await, 1);
}

#[sqlx::test]
async fn an_unspecified_error_class_is_refused_and_writes_nothing(pool: PgPool) {
    let mut w = world(pool).await;
    let err = w
        .fail(Some(JobErrorClass::Unspecified.into()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert_eq!(err.message(), "unknown job error class");
    let (state, _, requeues, phase) = w.state().await;
    assert_eq!((state.as_str(), requeues), ("RUNNING", 0));
    assert_ne!(phase, "reported");
    assert_eq!(w.limit_rows().await, 0);
}

#[sqlx::test]
async fn an_unknown_error_class_is_refused_without_echo(pool: PgPool) {
    let mut w = world(pool).await;
    let err = w.fail(Some(4_242)).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert_eq!(err.message(), "unknown job error class");
    assert!(!err.message().contains("4242"));
    assert_eq!(w.limit_rows().await, 0);
}
