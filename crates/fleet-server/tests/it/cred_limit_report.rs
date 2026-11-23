//! `FleetWorker.ReportJob` limit ingest (ADR-0116, ADR-0118) over a real tonic server on a loopback port.
//! The tests need a Postgres superuser URL in `DATABASE_URL`. They live in their own binary
//! because each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fleet_core::credential::Secret;
use fleet_core::limit::MAX_LIMIT_OBSERVATIONS;
use fleet_proto::v1::fleet_worker_client::FleetWorkerClient;
use fleet_proto::v1::{
    ClaimJobRequest, CredentialLimitObservation, Job, LimitReason, LimitSource, LimitStatus,
    LimitWindow, ReportJobRequest, SubmitJobRequest,
};
use fleet_server::auth::BearerAuth;
use fleet_server::config::Token;
use fleet_server::cred::github::{GithubApi, GithubError, GithubUser};
use fleet_server::cred::limit::{
    REASON_LIMIT, REASON_MANUAL_FROM_BOX, REASON_OBSERVED_AT, REASON_REASON, REASON_REMAINING,
    REASON_RESET_AT, REASON_SOURCE, REASON_STATUS, REASON_TOO_MANY, REASON_UTILIZATION,
    REASON_WINDOW,
};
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
const DAY_MS: u64 = 86_400_000;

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
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let alice: i64 =
        sqlx::query_scalar("INSERT INTO users (username) VALUES ('alice') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let path = std::env::temp_dir().join(format!(
        "fleet-limit-report-{}-{}.keys",
        std::process::id(),
        KEY_FILES.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
    let sealer = FileSealer::load(&path);
    std::fs::remove_file(&path).unwrap();
    let creds = CredentialStore::new(pool.clone(), Arc::new(sealer.unwrap()));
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
    World { pool, worker, job }
}

fn observation() -> CredentialLimitObservation {
    CredentialLimitObservation {
        window: LimitWindow::FiveHour.into(),
        status: LimitStatus::Warning.into(),
        remaining: Some(5),
        limit: Some(100),
        utilization_bp: Some(9500),
        reset_at_ms: Some(now_ms() + DAY_MS),
        observed_at_ms: now_ms(),
        source: LimitSource::Header.into(),
        reason: LimitReason::RateLimited.into(),
    }
}

impl World {
    async fn report(
        &mut self,
        attempt: u32,
        limits: Vec<CredentialLimitObservation>,
    ) -> Result<(), Status> {
        self.worker
            .report_job(ReportJobRequest {
                job_id: self.job.job_id.clone(),
                attempt,
                r#box: box_a(),
                phase: "marked".to_owned(),
                limits,
                ..Default::default()
            })
            .await
            .map(|_| ())
    }

    async fn limited(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM credentials WHERE limited_until IS NOT NULL")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn phase(&self) -> String {
        sqlx::query_scalar("SELECT phase FROM jobs WHERE job_id = $1")
            .bind(&self.job.job_id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn assert_refused_and_nothing_written(&self, err: &Status, reason: &str) {
        assert_eq!(err.code(), Code::InvalidArgument);
        assert_eq!(err.message(), reason);
        assert_eq!(self.limited().await, 0);
        assert_ne!(self.phase().await, "marked");
    }
}

#[sqlx::test]
async fn a_warning_observation_is_accepted_and_limits_nothing(pool: PgPool) {
    let mut w = world(pool).await;
    w.report(w.job.attempt, vec![observation()]).await.unwrap();
    assert_eq!(w.phase().await, "marked");
    assert_eq!(w.limited().await, 0);
}

#[sqlx::test]
async fn a_stale_attempt_is_refused(pool: PgPool) {
    let mut w = world(pool).await;
    let err = w
        .report(w.job.attempt + 1, vec![observation()])
        .await
        .unwrap_err();
    assert_ne!(err.code(), Code::Ok);
    assert_eq!(w.limited().await, 0);
}

#[sqlx::test]
async fn a_report_at_the_cap_is_accepted(pool: PgPool) {
    let mut w = world(pool).await;
    let limits = vec![observation(); MAX_LIMIT_OBSERVATIONS];
    w.report(w.job.attempt, limits).await.unwrap();
    assert_eq!(w.phase().await, "marked");
}

#[sqlx::test]
async fn a_report_over_the_cap_is_refused_and_writes_nothing(pool: PgPool) {
    let mut w = world(pool).await;
    let limits = vec![observation(); MAX_LIMIT_OBSERVATIONS + 1];
    let err = w.report(w.job.attempt, limits).await.unwrap_err();
    w.assert_refused_and_nothing_written(&err, REASON_TOO_MANY)
        .await;
}

#[sqlx::test]
async fn manual_source_from_a_box_is_refused_and_writes_nothing(pool: PgPool) {
    let mut w = world(pool).await;
    let mut manual = observation();
    manual.source = LimitSource::Manual.into();
    let err = w
        .report(w.job.attempt, vec![observation(), manual])
        .await
        .unwrap_err();
    w.assert_refused_and_nothing_written(&err, REASON_MANUAL_FROM_BOX)
        .await;
}

fn hostile_values() -> Vec<(&'static str, CredentialLimitObservation, &'static str)> {
    let base = observation();
    vec![
        (
            "window unknown",
            CredentialLimitObservation {
                window: 9999,
                ..base
            },
            REASON_WINDOW,
        ),
        (
            "window unspecified",
            CredentialLimitObservation { window: 0, ..base },
            REASON_WINDOW,
        ),
        (
            "status unknown",
            CredentialLimitObservation { status: -1, ..base },
            REASON_STATUS,
        ),
        (
            "source unknown",
            CredentialLimitObservation {
                source: 9999,
                ..base
            },
            REASON_SOURCE,
        ),
        (
            "reason unknown",
            CredentialLimitObservation {
                reason: 9999,
                ..base
            },
            REASON_REASON,
        ),
        (
            "remaining beyond i64",
            CredentialLimitObservation {
                remaining: Some(u64::MAX),
                ..base
            },
            REASON_REMAINING,
        ),
        (
            "limit beyond i64",
            CredentialLimitObservation {
                limit: Some(u64::MAX),
                ..base
            },
            REASON_LIMIT,
        ),
        (
            "utilization over 10000",
            CredentialLimitObservation {
                utilization_bp: Some(10_001),
                ..base
            },
            REASON_UTILIZATION,
        ),
        (
            "reset at beyond 35 days",
            CredentialLimitObservation {
                reset_at_ms: Some(now_ms() + 36 * DAY_MS),
                ..base
            },
            REASON_RESET_AT,
        ),
        (
            "observed at beyond i64",
            CredentialLimitObservation {
                observed_at_ms: u64::MAX,
                ..base
            },
            REASON_OBSERVED_AT,
        ),
    ]
}

#[sqlx::test]
async fn every_hostile_field_is_refused_without_echo_and_writes_nothing(pool: PgPool) {
    let mut w = world(pool).await;
    for (case, hostile, reason) in hostile_values() {
        let err = w
            .report(w.job.attempt, vec![observation(), hostile])
            .await
            .unwrap_err();
        assert_eq!(err.message(), reason, "{case}");
        w.assert_refused_and_nothing_written(&err, reason).await;
    }
}
