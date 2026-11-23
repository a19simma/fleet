//! The own-box enrolment client (ADR-0105, ADR-0106) against an in-process fake
//! `FleetOwnBoxEnrol`, on real sockets and real time with wide bands, and the fleetd half of
//! `docs/journeys/boxes/self-host-box.md`: enrol, claim an owner job, renew, revoke. Own test
//! binary section because it binds sockets and spawns the daemon and a fake `claude`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_proto::ERR_OWN_BOX_REFUSED;
use fleet_proto::v1::fleet_ingest_server::{FleetIngest, FleetIngestServer};
use fleet_proto::v1::fleet_own_box_enrol_server::{FleetOwnBoxEnrol, FleetOwnBoxEnrolServer};
use fleet_proto::v1::fleet_worker_server::{FleetWorker, FleetWorkerServer};
use fleet_proto::v1::{
    ClaimJobReply, ClaimJobRequest, ExchangeOwnBoxCodeReply, ExchangeOwnBoxCodeRequest,
    GetProfileBlobReply, GetProfileBlobRequest, HeartbeatReply, HeartbeatRequest, Job, JobState,
    PushEventsReply, PushEventsRequest, RenewOwnBoxTokenReply, RenewOwnBoxTokenRequest,
    ReportJobReply, ReportJobRequest,
};
use fleetd::backoff::SystemRandom;
use fleetd::enrol::{EnrolFailure, Timing};
use fleetd::own_enrol::{
    CODE_FILE, GrpcOwnEnroller, MAX_CODE_BYTES, OwnEnrolment, OwnStore, STATE_FILE,
};
use fleetd::{Config, Error, run_with_env};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;
use tonic::{Code, Request, Response, Status};

use crate::bounded as common;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const WIDE: Duration = Duration::from_secs(20);
const CODE: &str = "Code_0123456789-abcdef";

fn now() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

fn token(n: usize) -> String {
    format!("fbx_{n:064x}")
}

fn own_name() -> String {
    format!("own-{}", 7)
}

#[derive(Clone, Default)]
struct Stub {
    ttl_secs: i64,
    reply_name: Option<String>,
    refuse_exchange: bool,
    wrong_text_exchange: bool,
    transient_exchanges: usize,
    renewals_allowed: usize,
    issued: Arc<AtomicUsize>,
    exchange_calls: Arc<AtomicUsize>,
    exchanges: Arc<Mutex<Vec<String>>>,
    renews: Arc<Mutex<Vec<String>>>,
    heartbeats: Arc<Mutex<Vec<String>>>,
}

fn refused() -> Status {
    Status::permission_denied(ERR_OWN_BOX_REFUSED)
}

#[tonic::async_trait]
impl FleetOwnBoxEnrol for Stub {
    async fn exchange_own_box_code(
        &self,
        request: Request<ExchangeOwnBoxCodeRequest>,
    ) -> Result<Response<ExchangeOwnBoxCodeReply>, Status> {
        let call = self.exchange_calls.fetch_add(1, Ordering::SeqCst);
        self.exchanges
            .lock()
            .unwrap()
            .push(request.into_inner().code);
        if call < self.transient_exchanges {
            return Err(Status::unavailable("SECRETTEXT restarting"));
        }
        if self.wrong_text_exchange {
            return Err(Status::permission_denied("SECRETTEXT proxy says no"));
        }
        if self.refuse_exchange {
            return Err(refused());
        }
        let n = self.issued.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Response::new(ExchangeOwnBoxCodeReply {
            box_name: self.reply_name.clone().unwrap_or_else(own_name),
            box_token: token(n),
            expires_at_unix: now() + self.ttl_secs,
        }))
    }

    async fn renew_own_box_token(
        &self,
        request: Request<RenewOwnBoxTokenRequest>,
    ) -> Result<Response<RenewOwnBoxTokenReply>, Status> {
        let presented = request.into_inner().box_token;
        let mut renews = self.renews.lock().unwrap();
        renews.push(presented);
        if renews.len() > self.renewals_allowed {
            return Err(refused());
        }
        drop(renews);
        let n = self.issued.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Response::new(RenewOwnBoxTokenReply {
            box_token: token(n),
            expires_at_unix: now() + self.ttl_secs,
        }))
    }
}

#[tonic::async_trait]
impl FleetIngest for Stub {
    async fn push_events(
        &self,
        _request: Request<PushEventsRequest>,
    ) -> Result<Response<PushEventsReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn heartbeat(
        &self,
        request: Request<HeartbeatRequest>,
    ) -> Result<Response<HeartbeatReply>, Status> {
        let auth = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        self.heartbeats.lock().unwrap().push(auth);
        Ok(Response::new(HeartbeatReply {
            next_in_s: 1,
            ..HeartbeatReply::default()
        }))
    }
}

struct Worker {
    job: Mutex<Option<Job>>,
    claims: Mutex<Vec<(String, String)>>,
    reports: mpsc::UnboundedSender<ReportJobRequest>,
}

fn bearer(metadata: &tonic::metadata::MetadataMap) -> String {
    metadata
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

struct Shared(Arc<Worker>);

#[tonic::async_trait]
impl FleetWorker for Shared {
    async fn claim_job(
        &self,
        request: Request<ClaimJobRequest>,
    ) -> Result<Response<ClaimJobReply>, Status> {
        let auth = bearer(request.metadata());
        let box_name = request.into_inner().r#box;
        self.0
            .claims
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((auth, box_name.clone()));
        let job = self
            .0
            .job
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .map(|mut job| {
                job.r#box = box_name;
                job
            });
        Ok(Response::new(ClaimJobReply {
            lease_s: 60,
            next_in_s: if job.is_some() { 0 } else { 60 },
            job,
        }))
    }

    async fn get_profile_blob(
        &self,
        _: Request<GetProfileBlobRequest>,
    ) -> Result<Response<GetProfileBlobReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_job_layers(
        &self,
        _: Request<fleet_proto::v1::GetJobLayersRequest>,
    ) -> Result<Response<fleet_proto::v1::GetJobLayersReply>, Status> {
        Ok(Response::new(fleet_proto::v1::GetJobLayersReply::default()))
    }

    async fn get_job_transcript(
        &self,
        _: Request<fleet_proto::v1::GetJobTranscriptRequest>,
    ) -> Result<Response<fleet_proto::v1::GetJobTranscriptReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_job_environment(
        &self,
        _: Request<fleet_proto::v1::GetJobEnvironmentRequest>,
    ) -> Result<Response<fleet_proto::v1::GetJobEnvironmentReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn get_job_credentials(
        &self,
        _: Request<fleet_proto::v1::GetJobCredentialsRequest>,
    ) -> Result<Response<fleet_proto::v1::GetJobCredentialsReply>, Status> {
        let credential = |kind: &str, value: &str| fleet_proto::v1::JobCredential {
            kind: kind.into(),
            shape: "static_secret".into(),
            value: value.into(),
            expires_at_ms: None,
            git_identity: None,
        };
        Ok(Response::new(fleet_proto::v1::GetJobCredentialsReply {
            credentials: vec![credential("github_pat", "holder-pat-0123456789abcdef")],
            hosts: Vec::new(),
        }))
    }

    async fn report_job(
        &self,
        request: Request<ReportJobRequest>,
    ) -> Result<Response<ReportJobReply>, Status> {
        let _ = self.0.reports.send(request.into_inner());
        Ok(Response::new(ReportJobReply::default()))
    }

    async fn report_shell_log(
        &self,
        _: Request<fleet_proto::v1::ReportShellLogRequest>,
    ) -> Result<Response<fleet_proto::v1::ReportShellLogReply>, Status> {
        Err(Status::unimplemented("unused"))
    }

    async fn report_timing(
        &self,
        _: Request<fleet_proto::v1::ReportTimingRequest>,
    ) -> Result<Response<fleet_proto::v1::ReportTimingReply>, Status> {
        Err(Status::unimplemented("unused"))
    }
}

async fn serve(stub: Stub, worker: Option<Arc<Worker>>) -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Server::builder()
        .add_service(FleetOwnBoxEnrolServer::new(stub.clone()))
        .add_service(FleetIngestServer::new(stub));
    let incoming = TcpListenerStream::new(listener);
    match worker {
        Some(worker) => tokio::spawn(
            router
                .add_service(FleetWorkerServer::new(Shared(worker)))
                .serve_with_incoming(incoming),
        ),
        None => tokio::spawn(router.serve_with_incoming(incoming)),
    };
    addr
}

fn fast() -> Timing {
    Timing {
        attempt: Duration::from_secs(2),
        boot: Duration::from_secs(3),
        min_wait: Duration::from_millis(100),
        max_wait: Duration::from_secs(60),
    }
}

fn dir_with_code(content: &[u8]) -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join(CODE_FILE), content).unwrap();
    dir
}

async fn boot(
    addr: SocketAddr,
    dir: &Path,
) -> Result<OwnEnrolment<GrpcOwnEnroller, SystemRandom>, EnrolFailure> {
    tokio::time::timeout(
        WIDE,
        OwnEnrolment::boot(
            GrpcOwnEnroller::new(&format!("http://{addr}")).unwrap(),
            dir,
            SystemRandom::new(),
            fast(),
        ),
    )
    .await
    .unwrap()
}

fn stub(ttl_secs: i64) -> Stub {
    Stub {
        ttl_secs,
        ..Stub::default()
    }
}

#[tokio::test]
async fn the_first_start_exchanges_the_code_saves_the_token_and_deletes_the_code() {
    let stub = stub(3_600);
    let addr = serve(stub.clone(), None).await;
    let dir = dir_with_code(format!("  {CODE}\n").as_bytes());
    let enrolment = boot(addr, dir.path()).await.unwrap();
    assert_eq!(enrolment.box_name(), own_name());
    assert_eq!(enrolment.token().current().as_str(), token(1));
    assert_eq!(*stub.exchanges.lock().unwrap(), vec![CODE.to_owned()]);
    assert!(!dir.path().join(CODE_FILE).exists());
    let state = dir.path().join(STATE_FILE);
    assert_eq!(
        std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let saved = OwnStore::new(&state).load(now()).unwrap();
    assert_eq!(saved.box_name, own_name());
    assert_eq!(saved.token.as_str(), token(1));
}

#[tokio::test]
async fn a_restart_resumes_from_the_saved_token_without_a_code_or_a_call() {
    let stub = stub(3_600);
    let addr = serve(stub.clone(), None).await;
    let dir = TempDir::new().unwrap();
    OwnStore::new(dir.path().join(STATE_FILE))
        .save(&own_name(), &token(9), now() + 3_600)
        .unwrap();
    let enrolment = boot(addr, dir.path()).await.unwrap();
    assert_eq!(enrolment.box_name(), own_name());
    assert_eq!(enrolment.token().current().as_str(), token(9));
    assert_eq!(stub.exchange_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_restart_with_a_saved_token_deletes_a_stale_code_file() {
    let addr = serve(stub(3_600), None).await;
    let dir = dir_with_code(CODE.as_bytes());
    OwnStore::new(dir.path().join(STATE_FILE))
        .save(&own_name(), &token(9), now() + 3_600)
        .unwrap();
    boot(addr, dir.path()).await.unwrap();
    assert!(!dir.path().join(CODE_FILE).exists());
}

#[tokio::test]
async fn a_failed_save_keeps_the_code_file() {
    let addr = serve(stub(3_600), None).await;
    let dir = dir_with_code(CODE.as_bytes());
    std::fs::create_dir(dir.path().join(STATE_FILE)).unwrap();
    boot(addr, dir.path()).await.unwrap();
    assert!(dir.path().join(CODE_FILE).exists());
}

#[test]
fn an_own_box_config_error_exits_terminal() {
    assert_eq!(Error::OwnBox("x").exit_status(), 78);
}

#[tokio::test]
async fn no_saved_token_and_no_code_is_terminal() {
    let stub = stub(3_600);
    let addr = serve(stub.clone(), None).await;
    let dir = TempDir::new().unwrap();
    OwnStore::new(dir.path().join(STATE_FILE))
        .save(&own_name(), &token(9), now() - 10)
        .unwrap();
    let failure = boot(addr, dir.path()).await.unwrap_err();
    assert_eq!(failure, EnrolFailure::OwnCodeMissing);
    assert!(failure.is_terminal());
    assert_eq!(Error::Enrol(failure).exit_status(), 78);
    assert!(!dir.path().join(STATE_FILE).exists());
    assert_eq!(stub.exchange_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_hostile_code_file_is_refused_before_any_call_and_without_echo() {
    let long = "a".repeat(MAX_CODE_BYTES + 1);
    let cases: [&[u8]; 8] = [
        b"",
        b"   \n",
        b"abc def",
        b"abc\ndef",
        b"abc\r\nx-evil: 1",
        "caf\u{e9}".as_bytes(),
        b"ab\0cd",
        long.as_bytes(),
    ];
    for bad in cases {
        let stub = stub(3_600);
        let addr = serve(stub.clone(), None).await;
        let dir = dir_with_code(bad);
        let failure = boot(addr, dir.path()).await.unwrap_err();
        assert_eq!(failure, EnrolFailure::OwnCodeUnusable, "{bad:?}");
        assert_eq!(stub.exchange_calls.load(Ordering::SeqCst), 0, "{bad:?}");
        assert!(!failure.to_string().contains("abc"), "{failure}");
    }
}

#[tokio::test]
async fn a_refused_code_is_terminal_with_one_call_and_a_fixed_text() {
    let stub = Stub {
        refuse_exchange: true,
        ..stub(3_600)
    };
    let addr = serve(stub.clone(), None).await;
    let dir = dir_with_code(CODE.as_bytes());
    let failure = boot(addr, dir.path()).await.unwrap_err();
    assert_eq!(failure, EnrolFailure::OwnRefused);
    assert_eq!(Error::Enrol(failure).exit_status(), 78);
    assert_eq!(stub.exchange_calls.load(Ordering::SeqCst), 1);
    assert!(!failure.to_string().contains(CODE));
    assert!(!dir.path().join(STATE_FILE).exists());
}

#[tokio::test]
async fn a_transient_failure_is_retried_and_a_foreign_denial_is_not_a_revocation() {
    let stub = Stub {
        transient_exchanges: 1,
        ..stub(3_600)
    };
    let addr = serve(stub.clone(), None).await;
    let dir = dir_with_code(CODE.as_bytes());
    assert!(boot(addr, dir.path()).await.is_ok());
    assert_eq!(stub.exchange_calls.load(Ordering::SeqCst), 2);

    let proxy = Stub {
        wrong_text_exchange: true,
        ..stub_with_ttl()
    };
    let addr = serve(proxy.clone(), None).await;
    let dir = dir_with_code(CODE.as_bytes());
    let failure = boot(addr, dir.path()).await.unwrap_err();
    assert_eq!(failure, EnrolFailure::Rpc(Code::PermissionDenied));
    assert!(!failure.is_terminal());
    assert!(proxy.exchange_calls.load(Ordering::SeqCst) > 1);
    assert!(!failure.to_string().contains("SECRETTEXT"));
}

fn stub_with_ttl() -> Stub {
    stub(3_600)
}

#[tokio::test]
async fn a_reply_that_is_not_an_own_box_is_refused() {
    let stub = Stub {
        reply_name: Some(format!("box-{}", 7)),
        ..stub(3_600)
    };
    let addr = serve(stub, None).await;
    let dir = dir_with_code(CODE.as_bytes());
    let failure = boot(addr, dir.path()).await.unwrap_err();
    assert_eq!(failure, EnrolFailure::BadReply);
    assert!(!dir.path().join(STATE_FILE).exists());
}

#[tokio::test]
async fn the_token_renews_at_half_life_with_the_current_token_and_a_revocation_stops_it() {
    let stub = Stub {
        renewals_allowed: 1,
        ..stub(4)
    };
    let addr = serve(stub.clone(), None).await;
    let dir = dir_with_code(CODE.as_bytes());
    let enrolment = boot(addr, dir.path()).await.unwrap();
    let handle = enrolment.token();
    let started = tokio::time::Instant::now();
    let outcome = tokio::time::timeout(WIDE, enrolment.renew(std::future::pending()))
        .await
        .unwrap();
    assert_eq!(outcome, Err(EnrolFailure::OwnRefused));
    let renews = stub.renews.lock().unwrap().clone();
    assert_eq!(renews, vec![token(1), token(2)]);
    assert_eq!(handle.current().as_str(), token(2));
    assert!(started.elapsed() >= Duration::from_secs(3), "renewed early");
    assert!(
        !dir.path().join(STATE_FILE).exists(),
        "a revoked box keeps no saved token"
    );
}

#[tokio::test]
async fn a_renewal_saves_the_new_token_for_a_restart() {
    let stub = Stub {
        renewals_allowed: 5,
        ..stub(4)
    };
    let addr = serve(stub.clone(), None).await;
    let dir = dir_with_code(CODE.as_bytes());
    let enrolment = boot(addr, dir.path()).await.unwrap();
    let handle = enrolment.token();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(enrolment.renew(async {
        let _ = stopped.await;
    }));
    tokio::time::timeout(WIDE, async {
        while handle.current().as_str() == token(1) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let _ = stop.send(());
    assert_eq!(task.await.unwrap(), Ok(()));
    let saved = OwnStore::new(dir.path().join(STATE_FILE))
        .load(now())
        .unwrap();
    assert_eq!(saved.token.as_str(), handle.current().as_str());
}

const AGENT: &str = r#"#!/bin/sh
[ "$1" = --version ] && { echo '2.0.0 (Claude Code)'; exit 0; }
case "$PWD" in */jobs/*) ;; *) exit 0 ;; esac
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"adding the file"}]}}'
echo fake-agent-output > hello.txt
git add hello.txt
git -c user.name=t -c user.email=t@example.invalid commit -q -m "add hello.txt"
"#;

const GH: &str = r#"#!/bin/sh
if [ "$1" = pr ] && [ "$2" = checks ]; then
  echo '[{"bucket":"pass","link":"https://example.invalid/actions/runs/9/job/41","name":"build"}]'
  exit 0
fi
echo created
echo https://example.invalid/pr/9
"#;

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .unwrap();
    assert!(out.status.success());
}

fn seed_origin(root: &Path) -> std::io::Result<PathBuf> {
    let origin = root.join("origin.git");
    let seed = root.join("seed");
    std::fs::create_dir(&origin)?;
    std::fs::create_dir(&seed)?;
    git(&origin, &["init", "--bare", "--quiet", "-b", "main"]);
    git(&seed, &["init", "--quiet", "-b", "main"]);
    std::fs::write(seed.join("a.txt"), "a")?;
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "--quiet", "-m", "seed"]);
    git(
        &seed,
        &["push", "--quiet", &origin.to_string_lossy(), "main"],
    );
    Ok(origin)
}

fn config_file(root: &Path, claude: &Path, gh: &Path, secrets: &Path) -> String {
    format!(
        "http_port = 0\nsocket_path = {:?}\ndb_path = {:?}\njobs_dir = {:?}\nclaude_bin = {:?}\ngh_bin = {:?}\nsecrets_file = {:?}\nown_box = true\n",
        root.join("fleetd.sock").to_string_lossy(),
        root.join("queue.db").to_string_lossy(),
        root.join("jobs").to_string_lossy(),
        claude.to_string_lossy(),
        gh.to_string_lossy(),
        secrets.to_string_lossy(),
    )
}

/// Creates the own-box directory under `dir` holding the enrolment code file.
fn own_dir_with_code(dir: &Path) -> std::io::Result<PathBuf> {
    let own_dir = dir.join("own");
    std::fs::create_dir(&own_dir)?;
    std::fs::write(own_dir.join(CODE_FILE), CODE)?;
    Ok(own_dir)
}

/// Creates the `work` login directory under `dir` and returns the logins root and its access.
fn work_login(
    dir: &Path,
) -> Result<(String, fleetd::login::LoginAccess), Box<dyn std::error::Error>> {
    let logins = dir.join("logins");
    let work = logins.join("work");
    std::fs::create_dir_all(&work)?;
    std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o770))?;
    let owner = std::fs::metadata(&work)?;
    let access = fleetd::login::LoginAccess {
        uid: owner.uid(),
        gid: owner.gid(),
    };
    Ok((logins.to_string_lossy().into_owned(), access))
}

#[tokio::test]
async fn journey_the_own_box_enrols_claims_an_owner_job_renews_and_stops_when_revoked() -> TestResult
{
    common::bounded(Box::pin(async {
        let dir = TempDir::new()?;
        let origin = seed_origin(dir.path())?;
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin)?;
        let claude = script(&bin, "claude", AGENT);
        let gh = script(&bin, "gh", GH);
        let own_dir = own_dir_with_code(dir.path())?;

        let (reports, mut inbox) = mpsc::unbounded_channel();
        let worker = Arc::new(Worker {
            job: Mutex::new(Some(Job {
                job_id: "job1".into(),
                prompt: "add hello.txt".into(),
                repo: format!("file://{}", origin.display()),
                base_ref: "main".into(),
                open_pr: true,
                attempt: 1,
                claude_login: "work".into(),
                ..Job::default()
            })),
            claims: Mutex::new(Vec::new()),
            reports,
        });
        let stub = Stub {
            renewals_allowed: 1,
            ..stub(14)
        };
        let addr = serve(stub.clone(), Some(Arc::clone(&worker))).await;
        let url = format!("http://{addr}");

        let secrets = dir.path().join("secrets.env");
        std::fs::write(&secrets, "")?;
        let file = config_file(dir.path(), &claude, &gh, &secrets);
        let own_dir_text = own_dir.to_string_lossy().into_owned();
        let (logins_text, access) = work_login(dir.path())?;
        let env = {
            let url = url.clone();
            move |name: &str| match name {
                "FLEET_SERVER_URL" => Some(url.clone()),
                "FLEETD_OWN_BOX_DIR" => Some(own_dir_text.clone()),
                "FLEETD_LOGINS_DIR" => Some(logins_text.clone()),
                _ => None,
            }
        };
        let mut config = Config::resolve(Some(&file), &env)?;
        config.login.access = Some(access);
        config.allow_file_repos = true;
        config.repo_hosts.clear();
        config.own_box.as_mut().ok_or("own box config")?.timing = fast();
        let (_stop, stopped) = oneshot::channel::<()>();
        let daemon = tokio::spawn(async move {
            run_with_env(config, &env, async {
                let _ = stopped.await;
            })
            .await
        });

        let terminal = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(report) = inbox.recv().await {
                if report.terminal_state.is_some() {
                    return Some(report);
                }
            }
            None
        })
        .await?
        .ok_or("no terminal report")?;
        assert_eq!(terminal.job_id, "job1");
        assert_eq!(terminal.r#box, own_name());
        assert_eq!(
            terminal.terminal_state,
            Some(JobState::Succeeded.into()),
            "{terminal:?}"
        );
        let claims = worker.claims.lock().unwrap().clone();
        assert_eq!(
            claims.first(),
            Some(&(format!("Bearer {}", token(1)), own_name()))
        );
        assert!(!own_dir.join(CODE_FILE).exists());

        let outcome = tokio::time::timeout(Duration::from_secs(30), daemon).await??;
        let err = outcome.unwrap_err();
        assert!(
            matches!(err, Error::Enrol(EnrolFailure::OwnRefused)),
            "{err}"
        );
        assert_eq!(err.exit_status(), 78);
        assert_eq!(*stub.exchanges.lock().unwrap(), vec![CODE.to_owned()]);
        assert_eq!(
            *stub.renews.lock().unwrap(),
            vec![token(1), token(2)],
            "each renewal presents the current token"
        );
        let beats = stub.heartbeats.lock().unwrap().clone();
        assert!(
            beats.contains(&format!("Bearer {}", token(1))),
            "no heartbeat carried the enrolled token"
        );
        assert!(!own_dir.join(STATE_FILE).exists());
        Ok(())
    }))
    .await
}
