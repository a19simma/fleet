//! `FleetWorker.ReportJob` limit ingest (ADR-0086) over a real tonic server on a loopback port.
//! The tests need a Postgres superuser URL in `DATABASE_URL`. They live in their own binary
//! because each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fleet_core::credential::{CredentialKind, CredentialShape, Secret};
use fleet_core::pool::{CredentialLabel, MAX_LIMIT_OBSERVATIONS};
use fleet_proto::v1::fleet_worker_client::FleetWorkerClient;
use fleet_proto::v1::{
    ClaimJobRequest, CredentialLimitObservation, GetJobCredentialsRequest, Job, LimitReason,
    LimitSource, LimitStatus, LimitWindow, ReportJobRequest, SubmitJobRequest,
};
use fleet_server::auth::BearerAuth;
use fleet_server::config::Token;
use fleet_server::cred::github::{GithubApi, GithubError, GithubUser};
use fleet_server::cred::limit::{
    REASON_KIND, REASON_LIMIT, REASON_MANUAL_FROM_BOX, REASON_OBSERVED_AT, REASON_REASON,
    REASON_REMAINING, REASON_RESET_AT, REASON_SOURCE, REASON_STATUS, REASON_TOO_MANY,
    REASON_UTILIZATION, REASON_WINDOW,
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
const PAT: &str = "github_pat_11ABCDEFG0abcdefghijklmnop";
const ANT: &str = "sk-ant-api03-abcdefghijklmnopqrstuv";
const OAT_A: &str = "sk-ant-oat01-abcdefghijklmnopqrstuv";
const OAT_B: &str = "sk-ant-oat01-zyxwvutsrqponmlkjihgfe";
const SUB: CredentialKind = CredentialKind::ClaudeSubscriptionToken;
const API: CredentialKind = CredentialKind::AnthropicApiKey;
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
    let static_secret = CredentialShape::StaticSecret;
    for (kind, value, label) in [
        (CredentialKind::GithubPat, PAT, None),
        (SUB, OAT_A, None),
        (SUB, OAT_B, Some("second")),
        (API, ANT, None),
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

fn observation(kind: CredentialKind) -> CredentialLimitObservation {
    CredentialLimitObservation {
        kind: kind.wire_name().to_owned(),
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

    async fn picked(&self) -> (i64, String) {
        sqlx::query_as("SELECT credential_id, kind FROM job_credential_pick WHERE job_id = $1")
            .bind(&self.job.job_id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn limit_rows(&self) -> Vec<i64> {
        sqlx::query_scalar("SELECT credential_id FROM credential_limits ORDER BY credential_id")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    async fn event_rows(&self) -> Vec<i64> {
        sqlx::query_scalar(
            "SELECT credential_id FROM credential_limit_events ORDER BY credential_id",
        )
        .fetch_all(&self.pool)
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

    async fn credential(&self, kind: CredentialKind, value_label: &str) -> i64 {
        sqlx::query_scalar("SELECT id FROM credentials WHERE kind = $1 AND label = $2")
            .bind(kind.wire_name())
            .bind(value_label)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn assert_refused_and_nothing_written(&self, err: &Status, reason: &str) {
        assert_eq!(err.code(), Code::InvalidArgument);
        assert_eq!(err.message(), reason);
        assert_eq!(self.limit_rows().await, Vec::<i64>::new());
        assert_eq!(self.event_rows().await, Vec::<i64>::new());
        assert_ne!(self.phase().await, "marked");
    }
}

#[sqlx::test]
async fn only_the_picked_credentials_state_changes(pool: PgPool) {
    let mut w = world(pool).await;
    let (picked, kind) = w.picked().await;
    assert_eq!(kind, SUB.wire_name());
    w.report(w.job.attempt, vec![observation(SUB)])
        .await
        .unwrap();
    assert_eq!(w.limit_rows().await, vec![picked]);
    assert_eq!(w.event_rows().await, vec![picked]);
    let status: String =
        sqlx::query_scalar("SELECT status FROM credential_limits WHERE credential_id = $1")
            .bind(picked)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(status, "warning");
}

#[sqlx::test]
async fn an_observation_for_an_unpicked_kind_is_dropped(pool: PgPool) {
    let mut w = world(pool).await;
    let api = w.credential(API, "default").await;
    w.report(w.job.attempt, vec![observation(API)])
        .await
        .unwrap();
    assert_eq!(w.limit_rows().await, Vec::<i64>::new());
    assert_eq!(w.event_rows().await, Vec::<i64>::new());
    let touched: i64 =
        sqlx::query_scalar("SELECT count(*) FROM credential_limits WHERE credential_id = $1")
            .bind(api)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(touched, 0);
    assert_eq!(w.phase().await, "marked");
}

#[sqlx::test]
async fn a_mixed_report_records_the_picked_kind_and_drops_the_rest(pool: PgPool) {
    let mut w = world(pool).await;
    let (picked, _) = w.picked().await;
    w.report(w.job.attempt, vec![observation(API), observation(SUB)])
        .await
        .unwrap();
    assert_eq!(w.limit_rows().await, vec![picked]);
    assert_eq!(w.event_rows().await, vec![picked]);
}

#[sqlx::test]
async fn a_stale_attempt_never_touches_a_credential(pool: PgPool) {
    let mut w = world(pool).await;
    let other = w.credential(SUB, "second").await;
    let stale = w.job.attempt + 1;
    sqlx::query(
        "INSERT INTO job_credential_pick (job_id, attempt, kind, credential_id, picked_at) \
         VALUES ($1, $2, $3, $4, now())",
    )
    .bind(&w.job.job_id)
    .bind(i32::try_from(stale).unwrap())
    .bind(SUB.wire_name())
    .bind(other)
    .execute(&w.pool)
    .await
    .unwrap();
    let err = w.report(stale, vec![observation(SUB)]).await.unwrap_err();
    assert_ne!(err.code(), Code::Ok);
    assert_eq!(w.limit_rows().await, Vec::<i64>::new());
    assert_eq!(w.event_rows().await, Vec::<i64>::new());
}

#[sqlx::test]
async fn a_report_at_the_cap_is_accepted(pool: PgPool) {
    let mut w = world(pool).await;
    let (picked, _) = w.picked().await;
    let limits = vec![observation(SUB); MAX_LIMIT_OBSERVATIONS];
    w.report(w.job.attempt, limits).await.unwrap();
    assert_eq!(w.limit_rows().await, vec![picked]);
}

#[sqlx::test]
async fn a_report_over_the_cap_is_refused_and_writes_nothing(pool: PgPool) {
    let mut w = world(pool).await;
    let limits = vec![observation(SUB); MAX_LIMIT_OBSERVATIONS + 1];
    let err = w.report(w.job.attempt, limits).await.unwrap_err();
    w.assert_refused_and_nothing_written(&err, REASON_TOO_MANY)
        .await;
}

#[sqlx::test]
async fn manual_source_from_a_box_is_refused_and_writes_nothing(pool: PgPool) {
    let mut w = world(pool).await;
    let mut manual = observation(SUB);
    manual.source = LimitSource::Manual.into();
    let err = w
        .report(w.job.attempt, vec![observation(SUB), manual])
        .await
        .unwrap_err();
    w.assert_refused_and_nothing_written(&err, REASON_MANUAL_FROM_BOX)
        .await;
}

fn hostile_kinds() -> Vec<(&'static str, CredentialLimitObservation, &'static str)> {
    let base = observation(SUB);
    let kind = |k: String| CredentialLimitObservation {
        kind: k,
        ..base.clone()
    };
    let sub = SUB.wire_name();
    vec![
        ("kind cr lf", kind(format!("{sub}\r\nx")), REASON_KIND),
        ("kind nel", kind(format!("{sub}\u{85}")), REASON_KIND),
        (
            "kind line separator",
            kind(format!("{sub}\u{2028}")),
            REASON_KIND,
        ),
        ("kind over long", kind(sub.repeat(200)), REASON_KIND),
        (
            "kind non ascii",
            kind("cl\u{e4}ude_subscription_token".to_owned()),
            REASON_KIND,
        ),
        ("kind upper case", kind(sub.to_uppercase()), REASON_KIND),
        ("kind empty", kind(String::new()), REASON_KIND),
    ]
}

fn hostile_values() -> Vec<(&'static str, CredentialLimitObservation, &'static str)> {
    let base = observation(SUB);
    vec![
        (
            "window unknown",
            CredentialLimitObservation {
                window: 9999,
                ..base.clone()
            },
            REASON_WINDOW,
        ),
        (
            "window unspecified",
            CredentialLimitObservation {
                window: 0,
                ..base.clone()
            },
            REASON_WINDOW,
        ),
        (
            "status unknown",
            CredentialLimitObservation {
                status: -1,
                ..base.clone()
            },
            REASON_STATUS,
        ),
        (
            "source unknown",
            CredentialLimitObservation {
                source: 9999,
                ..base.clone()
            },
            REASON_SOURCE,
        ),
        (
            "reason unknown",
            CredentialLimitObservation {
                reason: 9999,
                ..base.clone()
            },
            REASON_REASON,
        ),
        (
            "remaining beyond i64",
            CredentialLimitObservation {
                remaining: Some(u64::MAX),
                ..base.clone()
            },
            REASON_REMAINING,
        ),
        (
            "limit beyond i64",
            CredentialLimitObservation {
                limit: Some(u64::MAX),
                ..base.clone()
            },
            REASON_LIMIT,
        ),
        (
            "utilization over 10000",
            CredentialLimitObservation {
                utilization_bp: Some(10_001),
                ..base.clone()
            },
            REASON_UTILIZATION,
        ),
        (
            "reset at beyond 35 days",
            CredentialLimitObservation {
                reset_at_ms: Some(now_ms() + 36 * DAY_MS),
                ..base.clone()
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
    for (case, hostile, reason) in hostile_kinds().into_iter().chain(hostile_values()) {
        let err = w
            .report(w.job.attempt, vec![observation(SUB), hostile.clone()])
            .await
            .unwrap_err();
        assert_eq!(err.message(), reason, "{case}");
        w.assert_refused_and_nothing_written(&err, reason).await;
    }
}
