//! The managed-box enrolment client against an in-process `EnrolService`, on real sockets and
//! real time with wide bands. Own test binary because it binds sockets and runs the daemon.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_proto::EnrolRefusal;
use fleet_proto::v1::enrol_service_server::{EnrolService, EnrolServiceServer};
use fleet_proto::v1::fleet_ingest_server::{FleetIngest, FleetIngestServer};
use fleet_proto::v1::{
    EnrolBoxRequest, EnrolBoxResponse, HeartbeatReply, HeartbeatRequest, PushEventsReply,
    PushEventsRequest,
};
use fleetd::backoff::SystemRandom;
use fleetd::enrol::{CLIENT_HEADER, EnrolFailure, Enrolment, GrpcEnroller, Timing};
use fleetd::enrol_store::TokenStore;
use fleetd::{Config, Error, run_with_env};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tonic::transport::Server;
use tonic::transport::server::TcpIncoming;
use tonic::{Code, Request, Response, Status};

const WIDE: Duration = Duration::from_secs(20);

type Seen = (Option<String>, Option<String>);

#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag switches one stub behaviour"
)]
#[derive(Clone, Default)]
struct Stub {
    ttl_secs: i64,
    name: String,
    reply_name: Option<String>,
    refuse: bool,
    refusal: Option<EnrolRefusal>,
    bare_refusals: usize,
    marked_after: Option<usize>,
    garbage: bool,
    hang: bool,
    ready_rule: bool,
    issued: Arc<AtomicUsize>,
    attempts: Arc<AtomicUsize>,
    enrols: Arc<Mutex<Vec<Seen>>>,
    heartbeats: Arc<Mutex<Vec<Option<String>>>>,
}

fn token(n: usize) -> String {
    format!("fbx_{n:064x}")
}

fn now() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

#[tonic::async_trait]
impl EnrolService for Stub {
    async fn enrol_box(
        &self,
        request: Request<EnrolBoxRequest>,
    ) -> Result<Response<EnrolBoxResponse>, Status> {
        let header = request
            .metadata()
            .get(CLIENT_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let presented = request.into_inner().box_token;
        let refused_as_ready =
            self.ready_rule && self.issued.load(Ordering::SeqCst) > 0 && presented.is_none();
        self.enrols.lock().unwrap().push((header, presented));
        if refused_as_ready {
            return Err(Status::unauthenticated("SECRETTEXT box is ready"));
        }
        if self.hang {
            std::future::pending::<()>().await;
        }
        if self.refuse {
            return Err(self.refusal.map_or_else(
                || Status::unauthenticated("SECRETTEXT enrolment refused"),
                |marker| marker.status("SECRETTEXT enrolment refused"),
            ));
        }
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        if attempt < self.bare_refusals {
            return Err(Status::unauthenticated("SECRETTEXT proxy restarting"));
        }
        if self
            .marked_after
            .is_some_and(|after| self.issued.load(Ordering::SeqCst) >= after)
        {
            return Err(EnrolRefusal::BoxTokenInvalid.status("SECRETTEXT token revoked"));
        }
        let n = self.issued.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Response::new(EnrolBoxResponse {
            box_name: self.reply_name.clone().unwrap_or_else(|| self.name.clone()),
            box_token: if self.garbage {
                "SECRETTEXT".to_owned()
            } else {
                token(n)
            },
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
            .map(str::to_owned);
        self.heartbeats.lock().unwrap().push(auth);
        Ok(Response::new(HeartbeatReply {
            next_in_s: 1,
            ..HeartbeatReply::default()
        }))
    }
}

fn serve(stub: Stub) -> SocketAddr {
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(
        Server::builder()
            .add_service(EnrolServiceServer::new(stub.clone()))
            .add_service(FleetIngestServer::new(stub))
            .serve_with_incoming(incoming),
    );
    addr
}

fn stub(ttl_secs: i64) -> Stub {
    Stub {
        ttl_secs,
        name: format!("box-{}", 7),
        ..Stub::default()
    }
}

fn token_file(content: &str) -> (TempDir, std::path::PathBuf) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("token");
    std::fs::write(&path, content).unwrap();
    (dir, path)
}

fn fast() -> Timing {
    Timing {
        attempt: Duration::from_secs(2),
        boot: Duration::from_secs(3),
        min_wait: Duration::from_millis(100),
        max_wait: Duration::from_secs(60),
    }
}

#[test]
fn the_header_name_is_the_servers() {
    assert_eq!(
        CLIENT_HEADER,
        fleet_server::auth::client_verifier::CLIENT_HEADER
    );
}

#[tokio::test]
async fn the_first_enrol_sends_the_trimmed_projected_token_and_no_box_token() {
    let stub = stub(86_400);
    let addr = serve(stub.clone());
    let (_dir, path) = token_file("  proj.jwt-1_x\n");
    let enrolment = tokio::time::timeout(
        WIDE,
        Enrolment::boot(
            GrpcEnroller::new(&format!("http://{addr}")).unwrap(),
            path,
            SystemRandom::new(),
            fast(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(enrolment.box_name(), format!("box-{}", 7));
    assert_eq!(enrolment.token().current().as_str(), token(1));
    assert_eq!(
        *stub.enrols.lock().unwrap(),
        [(Some("proj.jwt-1_x".to_owned()), None)]
    );
}

#[tokio::test]
async fn boot_and_renewal_hand_every_consumer_the_new_token() {
    let stub = stub(3);
    let addr = serve(stub.clone());
    let (_dir, path) = token_file("proj");
    let enrolment = tokio::time::timeout(
        WIDE,
        Enrolment::boot(
            GrpcEnroller::new(&format!("http://{addr}")).unwrap(),
            path,
            SystemRandom::new(),
            fast(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let handle = enrolment.token();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(enrolment.renew(async {
        let _ = stopped.await;
    }));
    tokio::time::timeout(WIDE, async {
        while handle.current().as_str() != token(2) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let _ = stop.send(());
    tokio::time::timeout(WIDE, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let enrols = stub.enrols.lock().unwrap().clone();
    assert_eq!(enrols[1], (Some("proj".to_owned()), Some(token(1))));
}

#[tokio::test]
async fn a_refusal_is_retried_and_never_echoes_the_server_text() {
    let mut refusing = stub(86_400);
    refusing.refuse = true;
    let addr = serve(refusing.clone());
    let (_dir, path) = token_file("proj");
    let got = Enrolment::boot(
        GrpcEnroller::new(&format!("http://{addr}")).unwrap(),
        path,
        SystemRandom::new(),
        fast(),
    )
    .await;
    let failure = got.err().unwrap();
    assert_eq!(failure, EnrolFailure::Rpc(Code::Unauthenticated));
    assert!(!format!("{failure} {failure:?}").contains("SECRETTEXT"));
    assert!(refusing.enrols.lock().unwrap().len() >= 2);
}

#[tokio::test]
async fn a_marked_refusal_stops_the_boot_at_once_for_every_marker() {
    for marker in EnrolRefusal::ALL {
        let mut refusing = stub(86_400);
        refusing.refuse = true;
        refusing.refusal = Some(marker);
        let addr = serve(refusing.clone());
        let (_dir, path) = token_file("proj");
        let got = tokio::time::timeout(
            WIDE,
            Enrolment::boot(
                GrpcEnroller::new(&format!("http://{addr}")).unwrap(),
                path,
                SystemRandom::new(),
                Timing {
                    boot: Duration::from_secs(15),
                    ..fast()
                },
            ),
        )
        .await
        .unwrap();
        let failure = got.err().unwrap();
        assert_eq!(failure, EnrolFailure::Refused(marker));
        assert!(!format!("{failure} {failure:?}").contains("SECRETTEXT"));
        assert_eq!(refusing.enrols.lock().unwrap().len(), 1, "{marker:?}");
    }
}

#[tokio::test]
async fn a_bare_unauthenticated_is_retried_until_the_server_answers() {
    let mut restarting = stub(86_400);
    restarting.bare_refusals = 2;
    let addr = serve(restarting.clone());
    let (_dir, path) = token_file("proj");
    let enrolment = tokio::time::timeout(
        WIDE,
        Enrolment::boot(
            GrpcEnroller::new(&format!("http://{addr}")).unwrap(),
            path,
            SystemRandom::new(),
            Timing {
                boot: Duration::from_secs(15),
                ..fast()
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(enrolment.token().current().as_str(), token(1));
    assert_eq!(restarting.enrols.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn a_marked_refusal_ends_the_renewal_without_another_call() {
    let mut revoking = stub(3);
    revoking.marked_after = Some(1);
    let addr = serve(revoking.clone());
    let (_dir, path) = token_file("proj");
    let enrolment = Enrolment::boot(
        GrpcEnroller::new(&format!("http://{addr}")).unwrap(),
        path,
        SystemRandom::new(),
        fast(),
    )
    .await
    .unwrap();
    let ended = tokio::time::timeout(WIDE, enrolment.renew(std::future::pending()))
        .await
        .unwrap();
    assert_eq!(
        ended.err(),
        Some(EnrolFailure::Refused(EnrolRefusal::BoxTokenInvalid))
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(revoking.enrols.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn bad_replies_are_refused() {
    for tweak in 0..3 {
        let mut bad = stub(86_400);
        match tweak {
            0 => bad.garbage = true,
            1 => bad.reply_name = Some("../etc".to_owned()),
            _ => bad.ttl_secs = -5,
        }
        let addr = serve(bad.clone());
        let (_dir, path) = token_file("proj");
        let got = Enrolment::boot(
            GrpcEnroller::new(&format!("http://{addr}")).unwrap(),
            path,
            SystemRandom::new(),
            Timing {
                boot: Duration::from_millis(1),
                ..fast()
            },
        )
        .await;
        assert_eq!(got.err(), Some(EnrolFailure::BadReply), "case {tweak}");
    }
}

#[tokio::test]
async fn a_hanging_server_hits_the_attempt_deadline() {
    let mut hanging = stub(86_400);
    hanging.hang = true;
    let addr = serve(hanging);
    let (_dir, path) = token_file("proj");
    let got = Enrolment::boot(
        GrpcEnroller::new(&format!("http://{addr}")).unwrap(),
        path,
        SystemRandom::new(),
        Timing {
            attempt: Duration::from_millis(300),
            boot: Duration::from_millis(1),
            ..fast()
        },
    )
    .await;
    assert_eq!(got.err(), Some(EnrolFailure::TimedOut));
}

#[tokio::test]
async fn hostile_urls_are_refused_without_echo() {
    for url in ["not a url", "http://user:SECRETTEXT@x", "ftp://x"] {
        let text = GrpcEnroller::new(url)
            .map(|_| ())
            .err()
            .map(|e| e.to_string());
        if let Some(text) = text {
            assert!(!text.contains("SECRETTEXT"), "{url}");
        }
    }
}

fn managed_config(dir: &TempDir, addr: SocketAddr, token_path: &std::path::Path) -> Config {
    let file = format!(
        "http_port = 0\nsocket_path = {:?}\ndb_path = {:?}\njobs_dir = {:?}\nsecrets_file = {:?}\nmanaged = true\nenrol_url = {:?}\nenrol_token_file = {:?}\n",
        dir.path().join("fleetd.sock").to_string_lossy(),
        dir.path().join("queue.db").to_string_lossy(),
        dir.path().join("jobs").to_string_lossy(),
        dir.path().join("secrets.env").to_string_lossy(),
        format!("http://{addr}"),
        token_path.to_string_lossy(),
    );
    std::fs::write(dir.path().join("secrets.env"), "").unwrap();
    Config::resolve(Some(&file), &|_| None).unwrap()
}

#[tokio::test]
async fn a_managed_daemon_heartbeats_with_the_enrolled_token() {
    let stub = stub(86_400);
    let addr = serve(stub.clone());
    let dir = TempDir::new().unwrap();
    let (_tdir, path) = token_file("proj");
    let config = managed_config(&dir, addr, &path);
    let url = format!("http://{addr}");
    let env = move |name: &str| match name {
        "FLEET_SERVER_URL" => Some(url.clone()),
        _ => None,
    };
    let (stop, stopped) = oneshot::channel::<()>();
    let daemon = tokio::spawn(async move {
        run_with_env(config, &env, async {
            let _ = stopped.await;
        })
        .await
    });
    tokio::time::timeout(WIDE, async {
        while stub.heartbeats.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        stub.heartbeats.lock().unwrap()[0],
        Some(format!("Bearer {}", token(1)))
    );
    let _ = stop.send(());
    tokio::time::timeout(WIDE, daemon)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_managed_daemon_with_a_static_token_is_refused() {
    let stub = stub(86_400);
    let addr = serve(stub.clone());
    let dir = TempDir::new().unwrap();
    let (_tdir, path) = token_file("proj");
    let config = managed_config(&dir, addr, &path);
    let url = format!("http://{addr}");
    let env = move |name: &str| match name {
        "FLEET_SERVER_URL" => Some(url.clone()),
        "FLEET_TOKEN" => Some("static".to_owned()),
        _ => None,
    };
    let got = run_with_env(config, &env, std::future::pending::<()>()).await;
    assert!(matches!(got, Err(Error::Managed(_))));
    assert_eq!(stub.enrols.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn shutdown_during_boot_returns_cleanly() {
    let dir = TempDir::new().unwrap();
    let (_tdir, path) = token_file("proj");
    let mut down = stub(86_400);
    down.refuse = true;
    let addr = serve(down);
    let config = managed_config(&dir, addr, &path);
    let url = format!("http://{addr}");
    let env = move |name: &str| match name {
        "FLEET_SERVER_URL" => Some(url.clone()),
        _ => None,
    };
    let got = run_with_env(config, &env, tokio::time::sleep(Duration::from_millis(500))).await;
    assert!(got.is_ok());
}

#[tokio::test]
async fn a_restarted_boot_presents_the_saved_token_and_a_ready_box_enrols_again() {
    let mut ready = stub(86_400);
    ready.ready_rule = true;
    let addr = serve(ready.clone());
    let (_dir, path) = token_file("proj");
    let store_dir = TempDir::new().unwrap();
    let store = TokenStore::new(store_dir.path().join("box-token"));
    let boot = |path: std::path::PathBuf| {
        tokio::time::timeout(
            WIDE,
            Enrolment::boot_with_store(
                GrpcEnroller::new(&format!("http://{addr}")).unwrap(),
                path,
                Some(store.clone()),
                SystemRandom::new(),
                fast(),
            ),
        )
    };
    let first = boot(path.clone()).await.unwrap().unwrap();
    assert_eq!(first.token().current().as_str(), token(1));
    drop(first);
    let second = boot(path).await.unwrap().unwrap();
    assert_eq!(second.token().current().as_str(), token(2));
    let enrols = ready.enrols.lock().unwrap().clone();
    assert_eq!(enrols.len(), 2);
    assert_eq!(enrols[1], (Some("proj".to_owned()), Some(token(1))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_file_that_blocks_on_open_still_hits_the_attempt_deadline() {
    let dir = TempDir::new().unwrap();
    let fifo = dir.path().join("token");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let addr = serve(stub(86_400));
    let target = fifo.clone();
    let attempt = tokio::spawn(async move {
        Enrolment::boot(
            GrpcEnroller::new(&format!("http://{addr}")).unwrap(),
            target,
            SystemRandom::new(),
            Timing {
                attempt: Duration::from_millis(300),
                boot: Duration::from_millis(1),
                ..fast()
            },
        )
        .await
        .err()
    });
    let got = tokio::time::timeout(Duration::from_secs(5), attempt).await;
    drop(std::fs::OpenOptions::new().write(true).open(&fifo));
    assert_eq!(got.unwrap().unwrap(), Some(EnrolFailure::TimedOut));
}
