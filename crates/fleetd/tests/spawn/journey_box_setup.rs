//! Journey test for `docs/journeys/boxes/setup-and-run-job.md`: a User sets up a Managed Box,
//! signs in to Claude in its shell, runs a smoke Job and a held Job, and opens shells into the
//! box home and the running Job.
//!
//! Stand-in: an in-process fleet-server on real Postgres (`DATABASE_URL`, read by
//! `#[sqlx::test]`) with the Box shell on and `FakePlatform` for the cluster; the real fleetd
//! in managed mode enrolling through a test-signed projected token against a test JWKS; a fake
//! `claude` for `auth login`, `auth status` and `-p`; shells on a local PTY through the
//! `ShellLauncher` seam with the production `BoxSites`. The CLI runs through
//! `fleet_cli::run_with_tty`. Its shell steps use the process terminal, so the test points
//! file descriptors 0, 1 and 2 at a PTY for each session and plays the User at the master.
//! One test fn per binary keeps that redirection safe.
//!
//! Step 1 runs the real `fleet auth login` loopback sign-in against the in-process server, with a
//! browser stand-in that approves through the sign-in store and calls the CLI's callback, then
//! `fleet auth status` on the stored token and `fleet auth logout`. The passkey prompt and the
//! approval pages are covered by the server's web tests, not here.
//!
//! Not covered: the browser and passkey half of step 1, Kata, Cilium, real Anthropic sign-in,
//! real Kubernetes scheduling, real systemd units (`it:linux`).

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{Cursor, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use clap::Parser;
use fleet_cli::login::{Browser, LoginSeams};
use fleet_cli::token_store::{MemoryMode, MemoryStore, StoreSet};
use fleet_cli::{Cli, CliError, run_with_seams, run_with_stores, run_with_tty};
use fleet_core::credential::{CredentialKind, CredentialShape, Secret};
use fleet_server::auth::BearerAuth;
use fleet_server::auth::client_verifier::{KeySource, KeySourceError, SystemClock, TokenVerifier};
use fleet_server::auth::enrol_verifier::{ENROL_AUDIENCE, ENROL_SUBJECT, EnrolVerifier};
use fleet_server::boxes::{
    BoxControl, BoxId, BoxManager, BoxPlatform, BoxSpec, BoxesConfig, BoxesSettings, CreatedPod,
    FakePlatform, ManagedBoxName, PlatformError, PodList, PvcState, VolumeKind,
};
use fleet_server::config::Token;
use fleet_server::cred::admin::{AdminCommand, run as admin};
use fleet_server::cred::cli_login::{CliLogins, Decided, Decision, Handle as CliHandle};
use fleet_server::cred::clock::SystemClock as CliClock;
use fleet_server::cred::store::CredentialStore;
use fleet_server::cred::users::{EnrolTtl, Users};
use fleet_server::cred::{CredentialService, FileSealer};
use fleet_server::service::{
    EnrolHandler, ShellLimits, UpdateRelay, serve_enrol, serve_with_boxes,
};
use fleet_server::store::Store;
use fleet_server::web::Web;
use fleetd::login::LoginAccess;
use fleetd::shell::{
    BoxSites, JobLiveness, LocalLauncher, ShellLauncher, ShellProcess, ShellService, ShellSpec,
};
use fleetd::{Config, run_with_shell};
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rustix::fs::OFlags;
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::stdio::{dup2_stderr, dup2_stdin, dup2_stdout};
use serde_json::json;
use sqlx::PgPool;
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep, timeout};
use tonic::transport::server::TcpIncoming;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const OUTER: Duration = Duration::from_secs(300);
const STEP: Duration = Duration::from_secs(120);
const BOX_TOKEN: &str = "journey-box-token-0123456789abcdef012345";
const STATIC_CLIENT_TOKEN: &str = "journey-client-token-0123456789abcdef01";
const ISS: &str = "https://kubernetes.default.svc.cluster.local";
const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const REPO: &str = "https://example.invalid/journey/repo.git";
const HOLD_PROMPT: &str = "HOLD-JOURNEY keep the job running";
const CODE: &str = "journey-code";
const LOGIN: &str = "personal";
const MAX_LOGINS: usize = 5;

const CLAUDE: &str = r#"#!/bin/sh
GATE='@GATE@'
case "$1" in
--version) echo '2.0.0 (Claude Code)'; exit 0 ;;
auth)
  case "$2" in
  login)
    mkdir -p "$CLAUDE_CONFIG_DIR" || exit 1
    echo 'Open https://claude.example.invalid/oauth/authorize?state=journey to sign in'
    printf 'Paste the code here: '
    read -r code
    [ -n "$code" ] || exit 1
    echo signed-in > "$CLAUDE_CONFIG_DIR/.marker"
    echo 'Login successful'
    exit 0 ;;
  status)
    [ -f "$CLAUDE_CONFIG_DIR/.marker" ] && exit 0
    exit 1 ;;
  esac ;;
esac
id="${PWD##*/}"
case "$*" in
*HOLD-JOURNEY*)
  : > "$GATE/live-$id"
  printf '{"type":"assistant","message":{"content":[{"type":"text","text":"holding config_dir=%s"}]}}\n' "$CLAUDE_CONFIG_DIR"
  while [ ! -f "$GATE/release" ]; do /bin/sleep 0.2; done
  rm -f "$GATE/live-$id" ;;
*)
  while [ ! -f "$GATE/smoke-go" ]; do /bin/sleep 0.2; done ;;
esac
printf '{"type":"assistant","message":{"content":[{"type":"text","text":"ok config_dir=%s"}]}}\n' "$CLAUDE_CONFIG_DIR"
"#;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Default)]
struct Shown(Arc<Mutex<Vec<u8>>>);

impl Shown {
    fn text(&self) -> String {
        String::from_utf8_lossy(&lock(&self.0)).replace('\r', "")
    }

    fn lines(&self) -> Vec<String> {
        self.text().lines().map(str::to_owned).collect()
    }

    async fn wait_for(&self, needle: &str) -> TestResult {
        let deadline = Instant::now() + STEP;
        loop {
            if self.text().contains(needle) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!("missing {needle:?} in {:?}", self.text()).into());
            }
            sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Write for Shown {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        lock(&self.0).extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct PickLine {
    shown: Shown,
    prefix: &'static str,
    answer: Option<Cursor<Vec<u8>>>,
}

impl PickLine {
    fn new(shown: Shown, prefix: &'static str) -> Self {
        Self {
            shown,
            prefix,
            answer: None,
        }
    }
}

impl Read for PickLine {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.answer.is_none() {
            let number = self.shown.lines().iter().find_map(|line| {
                let (number, rest) = line.split_once(") ")?;
                number.parse::<usize>().ok()?;
                rest.starts_with(self.prefix).then(|| number.to_owned())
            });
            self.answer =
                Some(Cursor::new(number.map_or_else(Vec::new, |number| {
                    format!("{number}\n").into_bytes()
                })));
        }
        self.answer
            .as_mut()
            .map_or(Ok(0), |answer| answer.read(buf))
    }
}

struct Console {
    master: Arc<OwnedFd>,
    seen: Shown,
    stop: Arc<AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
    saved: [OwnedFd; 3],
    stderr_log: PathBuf,
}

impl Console {
    fn attach(dir: &Path, name: &str) -> TestResult<Self> {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
        rustix::io::fcntl_setfd(&master, rustix::io::FdFlags::CLOEXEC)?;
        grantpt(&master)?;
        unlockpt(&master)?;
        let slave_path = PathBuf::from(OsString::from_vec(
            ptsname(&master, Vec::new())?.into_bytes(),
        ));
        let slave = OpenOptions::new().read(true).write(true).open(slave_path)?;
        rustix::fs::fcntl_setfl(&master, OFlags::NONBLOCK)?;
        let stderr_log = dir.join(format!("{name}.stderr"));
        let stderr_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&stderr_log)?;
        let saved = [
            rustix::io::fcntl_dupfd_cloexec(std::io::stdin(), 3)?,
            rustix::io::fcntl_dupfd_cloexec(std::io::stdout(), 3)?,
            rustix::io::fcntl_dupfd_cloexec(std::io::stderr(), 3)?,
        ];
        let master = Arc::new(master);
        let seen = Shown::default();
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let (master, seen, stop) = (master.clone(), seen.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while !stop.load(Ordering::Relaxed) {
                    match rustix::io::read(&*master, &mut buf) {
                        Ok(0) => break,
                        Ok(n) => lock(&seen.0).extend_from_slice(buf.get(..n).unwrap_or_default()),
                        Err(rustix::io::Errno::AGAIN) => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(rustix::io::Errno::INTR) => {}
                        Err(_) => break,
                    }
                }
            })
        };
        dup2_stdin(&slave)?;
        dup2_stdout(&slave)?;
        dup2_stderr(&stderr_file)?;
        Ok(Self {
            master,
            seen,
            stop,
            reader: Some(reader),
            saved,
            stderr_log,
        })
    }

    fn send(&self, bytes: &[u8]) -> TestResult {
        let mut rest = bytes;
        while !rest.is_empty() {
            match rustix::io::write(&*self.master, rest) {
                Ok(n) => rest = rest.get(n..).unwrap_or_default(),
                Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    async fn wait_for(&self, needle: &str) -> TestResult {
        self.seen.wait_for(needle).await
    }

    fn text(&self) -> String {
        self.seen.text()
    }

    fn stderr_text(&self) -> String {
        std::fs::read_to_string(&self.stderr_log).unwrap_or_default()
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        let _ = dup2_stdin(&self.saved[0]);
        let _ = dup2_stdout(&self.saved[1]);
        let _ = dup2_stderr(&self.saved[2]);
    }
}

struct Shared(Arc<FakePlatform>);

impl BoxPlatform for Shared {
    fn ensure_home_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.ensure_home_pvc(spec)
    }

    fn create_pod(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<CreatedPod, PlatformError>> + Send {
        self.0.create_pod(spec)
    }

    fn delete_pod(
        &self,
        name: &ManagedBoxName,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.delete_pod(name)
    }

    fn delete_home_pvc(
        &self,
        box_id: BoxId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.delete_home_pvc(box_id)
    }

    fn list_pods(&self) -> impl Future<Output = Result<PodList, PlatformError>> + Send {
        self.0.list_pods()
    }

    fn ensure_scratch_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.ensure_scratch_pvc(spec)
    }

    fn delete_scratch_pvc(
        &self,
        box_id: BoxId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.delete_scratch_pvc(box_id)
    }

    fn get_pvc_state(
        &self,
        box_id: BoxId,
        kind: VolumeKind,
    ) -> impl Future<Output = Result<PvcState, PlatformError>> + Send {
        self.0.get_pvc_state(box_id, kind)
    }
}

struct Keys(Vec<u8>);

impl KeySource for Keys {
    fn fetch(&self) -> impl Future<Output = Result<Vec<u8>, KeySourceError>> + Send {
        std::future::ready(Ok(self.0.clone()))
    }
}

struct Signer {
    enc: EncodingKey,
    jwk: Jwk,
}

fn signer() -> TestResult<Signer> {
    let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let enc = EncodingKey::from_ec_der(&pair.serialize_der());
    let mut jwk = Jwk::from_encoding_key(&enc, Algorithm::ES256)?;
    jwk.common.key_id = Some("k1".to_owned());
    Ok(Signer { enc, jwk })
}

fn projected_token(signer: &Signer, pod: &str, uid: &str) -> TestResult<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let claims = json!({
        "iss": ISS,
        "aud": [ENROL_AUDIENCE],
        "sub": ENROL_SUBJECT,
        "exp": now + 3600,
        "nbf": now,
        "iat": now,
        "kubernetes.io": {
            "namespace": "fleet-boxes",
            "pod": { "name": pod, "uid": uid },
            "serviceaccount": { "name": "fleet-box", "uid": "11111111-2222-3333-4444-555555555555" },
        },
    });
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("k1".to_owned());
    Ok(jsonwebtoken::encode(&header, &claims, &signer.enc)?)
}

struct HomeLauncher {
    home: PathBuf,
    bin: PathBuf,
}

impl ShellLauncher for HomeLauncher {
    fn launch(&self, spec: &ShellSpec) -> std::io::Result<ShellProcess> {
        let script = format!(
            "cd '{}' && exec /usr/bin/env HOME='{}' PATH='{}:/usr/bin:/bin' PS1='journey$ ' /bin/sh",
            spec.site.workdir.display(),
            self.home.display(),
            self.bin.display()
        );
        LocalLauncher::new("/bin/sh", vec!["-c".to_owned(), script]).launch(spec)
    }
}

struct GateLiveness(PathBuf);

impl JobLiveness for GateLiveness {
    fn is_live(&self, job_id: &str) -> bool {
        self.0.join(format!("live-{job_id}")).exists()
    }
}

fn script(path: &Path, body: &str) -> TestResult {
    std::fs::write(path, body)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

fn git(dir: &Path, args: &[&str]) -> TestResult {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("git {args:?} failed").into())
    }
}

async fn fleet(
    url: &str,
    token: &str,
    args: &[&str],
    stdin: Box<dyn Read + Send>,
    tty: bool,
    out: Shown,
) -> Result<(), CliError> {
    let mut full = vec!["fleet", "--server", url];
    full.extend_from_slice(args);
    let Ok(parsed) = Cli::try_parse_from(full) else {
        return Err(CliError::Usage("parse".into()));
    };
    let env = HashMap::from([("FLEET_CLIENT_TOKEN", token.to_owned())]);
    let mut stdin = stdin;
    let mut out = out;
    run_with_tty(
        parsed,
        move |name| env.get(name).cloned(),
        false,
        false,
        tty,
        &mut stdin,
        &mut out,
    )
    .await
}

async fn plain(url: &str, token: &str, args: &[&str]) -> (Result<(), CliError>, String) {
    let out = Shown::default();
    let result = fleet(
        url,
        token,
        args,
        Box::new(std::io::empty()),
        false,
        out.clone(),
    )
    .await;
    (result, out.text())
}

async fn count(pool: &PgPool, sql: &'static str) -> TestResult<i64> {
    Ok(sqlx::query_scalar(sql).fetch_one(pool).await?)
}

struct ApprovingBrowser {
    logins: CliLogins,
    user: i64,
    runtime: tokio::runtime::Handle,
}

impl Browser for ApprovingBrowser {
    fn open(&self, url: &str) -> bool {
        let Some(handle) = url.rsplit('/').next().and_then(|h| CliHandle::new(h).ok()) else {
            return false;
        };
        let (logins, user) = (self.logins.clone(), self.user);
        self.runtime.spawn(async move {
            let Ok(Decided::ApprovedLoopback {
                auth_code,
                state,
                port,
            }) = logins.decide(user, &handle, Decision::Approve).await
            else {
                return;
            };
            let code = String::from_utf8(auth_code.expose().to_vec()).unwrap_or_default();
            let request = format!(
                "GET /callback?code={code}&state={state} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n\r\n",
                port.get()
            );
            if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port.get())).await
            {
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, request.as_bytes()).await;
                let mut reply = Vec::new();
                let _ = tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut reply).await;
            }
        });
        true
    }
}

async fn cli_auth(
    url: &str,
    stores: &StoreSet,
    seams: Option<&LoginSeams>,
    args: &[&str],
) -> (Result<(), CliError>, String) {
    let mut full = vec!["fleet", "--server", url, "auth"];
    full.extend_from_slice(args);
    let Ok(parsed) = Cli::try_parse_from(full) else {
        return (Err(CliError::Usage("parse".into())), String::new());
    };
    let mut out = Vec::new();
    let result = match seams {
        Some(seams) => run_with_seams(parsed, |_| None, stores, seams, &mut out).await,
        None => {
            run_with_stores(
                parsed,
                |_| None,
                stores,
                false,
                &mut std::io::empty(),
                &mut out,
            )
            .await
        }
    };
    (result, String::from_utf8_lossy(&out).into_owned())
}

struct Rig {
    url: String,
    alice_id: i64,
    pool: PgPool,
    fake: Arc<FakePlatform>,
    alice: String,
    mallory: String,
    root: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    daemon: Option<tokio::task::JoinHandle<Result<(), fleetd::Error>>>,
    rewriter: tokio::task::JoinHandle<()>,
    _dir: TempDir,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.rewriter.abort();
    }
}

async fn api_token(users: &Users, user: i64) -> TestResult<String> {
    let made = users.create_api_token(user, "journey").await?;
    Ok(String::from_utf8(made.token.expose().to_vec())?)
}

#[expect(clippy::too_many_lines, reason = "one linear rig assembly")]
async fn rig(pool: PgPool) -> TestResult<Rig> {
    let dir = TempDir::new()?;
    let root = std::fs::canonicalize(dir.path())?;
    for sub in ["bin", "gate", "home", "jobs"] {
        std::fs::create_dir(root.join(sub))?;
    }
    script(
        &root.join("bin/claude"),
        &CLAUDE.replace("@GATE@", &root.join("gate").to_string_lossy()),
    )?;
    let origin = root.join("origin.git");
    let seed = root.join("seed");
    std::fs::create_dir(&origin)?;
    std::fs::create_dir(&seed)?;
    git(&origin, &["init", "--bare", "--quiet", "-b", "main"])?;
    git(&seed, &["init", "--quiet", "-b", "main"])?;
    std::fs::write(seed.join("a.txt"), "a")?;
    git(&seed, &["add", "."])?;
    git(&seed, &["commit", "--quiet", "-m", "seed"])?;
    git(
        &seed,
        &["push", "--quiet", &origin.to_string_lossy(), "main"],
    )?;
    let uid = rustix::process::getuid().as_raw();
    let gid = rustix::process::getgid().as_raw();
    assert_ne!(uid, 0, "the journey test cannot run as root");
    std::fs::write(
        root.join("passwd"),
        format!(
            "user:x:{uid}:{gid}::{}:/bin/sh\njobacct:x:{uid}:{gid}::/nonexistent:/bin/false\n",
            root.join("home").display()
        ),
    )?;

    let store = Store::new(pool.clone());
    store.migrate().await?;
    sqlx::query(
        "CREATE FUNCTION journey_hold_job() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.not_before := now() + interval '1 day'; RETURN NEW; END $$",
    )
    .execute(&pool)
    .await?;
    sqlx::query("CREATE TRIGGER journey_hold BEFORE INSERT ON jobs FOR EACH ROW EXECUTE FUNCTION journey_hold_job()")
        .execute(&pool)
        .await?;

    let users = Users::new(pool.clone());
    let alice_id = admin(&pool, &AdminCommand::CreateUser("alice".into()), "op")
        .await?
        .user_id;
    let mallory_id = admin(&pool, &AdminCommand::CreateUser("mallory".into()), "op")
        .await?
        .user_id;
    let alice = api_token(&users, alice_id).await?;
    let mallory = api_token(&users, mallory_id).await?;

    let keys = root.join("sealer.keys");
    std::fs::write(&keys, format!("k1:{}\n", "ab".repeat(32)))?;
    let creds =
        CredentialStore::new(pool.clone(), Arc::new(FileSealer::load(&keys)?)).with_file_repos();
    creds
        .put(
            alice_id,
            CredentialKind::GithubPat,
            CredentialShape::StaticSecret,
            Secret::new("github_pat_11ABCDEFG0abcdefghijklmnop".into()),
            None,
            None,
        )
        .await?;
    let service = CredentialService::new(creds, Arc::new(NoGithub));

    let fake = Arc::new(FakePlatform::new());
    let control: Arc<dyn BoxControl> = Arc::new(
        BoxManager::new(
            pool.clone(),
            Shared(Arc::clone(&fake)),
            BoxesConfig::new(BoxesSettings::defaults(format!(
                "registry.example.org/fleet/box@sha256:{HEX}"
            )))?,
        )
        .with_slots(3),
    );
    let auth = BearerAuth::new(
        &Token::new(BOX_TOKEN.to_owned())?,
        Some(&Token::new(STATIC_CLIENT_TOKEN.to_owned())?),
    )
    .with_users(users.clone())
    .with_web_origin(Some("https://fleet.example".to_owned()));
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse()?)?;
    let url = format!("http://{}", incoming.local_addr()?);
    {
        let store = store.clone();
        tokio::spawn(async move {
            serve_with_boxes(
                &store,
                &auth,
                Web::new(),
                (
                    Some(service),
                    None,
                    Some(control),
                    Some(ShellLimits::default()),
                ),
                UpdateRelay::default(),
                incoming,
                std::future::pending(),
            )
            .await
        });
    }

    let signer = signer()?;
    let jwks = serde_json::to_vec(&json!({ "keys": [&signer.jwk] }))?;
    let verifier = EnrolVerifier::new(Arc::new(TokenVerifier::new(
        ISS.to_owned(),
        Keys(jwks),
        SystemClock,
    )));
    let handler = EnrolHandler::new(users, Arc::new(verifier), EnrolTtl::default());
    let enrol_incoming = TcpIncoming::bind("127.0.0.1:0".parse()?)?;
    let enrol_url = format!("http://{}", enrol_incoming.local_addr()?);
    tokio::spawn(serve_enrol(handler, enrol_incoming, std::future::pending()));

    let token_file = root.join("enrol-token");
    std::fs::write(root.join("secrets.env"), "")?;
    let file = format!(
        "http_port = 0\nsocket_path = \"{}\"\ndb_path = \"{}\"\njobs_dir = \"{}\"\nclaude_bin = \"{}\"\nsecrets_file = \"{}\"\n",
        root.join("fleetd.sock").display(),
        root.join("queue.db").display(),
        root.join("jobs").display(),
        root.join("bin/claude").display(),
        root.join("secrets.env").display(),
    );
    let managed = HashMap::from([
        ("FLEETD_MANAGED", "1".to_owned()),
        ("FLEETD_ENROL_URL", enrol_url),
        (
            "FLEETD_ENROL_TOKEN_FILE",
            token_file.to_string_lossy().into_owned(),
        ),
    ]);
    let mut config = Config::resolve(Some(&file), &|name| managed.get(name).cloned())?;
    config.allow_file_repos = true;
    config.login.access = Some(login_access(&root.join("home/.claude-logins"))?);
    config.repo_hosts.clear();
    let daemon_env = {
        let server = url.clone();
        let logins = root
            .join("home/.claude-logins")
            .to_string_lossy()
            .into_owned();
        move |name: &str| match name {
            "FLEET_SERVER_URL" => Some(server.clone()),
            "FLEETD_LOGINS_DIR" => Some(logins.clone()),
            _ => None,
        }
    };
    let shell = ShellService::new(
        Arc::new(HomeLauncher {
            home: root.join("home"),
            bin: root.join("bin"),
        }),
        Arc::new(
            BoxSites::new(root.join("jobs"))
                .with_passwd(root.join("passwd"))
                .with_job_account("jobacct")
                .with_fleetd_uid(1),
        ),
    )
    .with_job_liveness(
        Arc::new(GateLiveness(root.join("gate"))),
        Duration::from_millis(200),
    );
    let rewriter = {
        let (pool, origin) = (pool.clone(), format!("file://{}", origin.display()));
        tokio::spawn(async move {
            loop {
                let _ = sqlx::query(
                    "UPDATE jobs SET repo = $1, not_before = NULL WHERE repo = $2 AND not_before > now() + interval '1 hour'",
                )
                .bind(&origin)
                .bind(REPO)
                .execute(&pool)
                .await;
                sleep(Duration::from_millis(50)).await;
            }
        })
    };
    let (stop, stopped) = oneshot::channel::<()>();
    let kubelet_pool = pool.clone();
    let daemon = tokio::spawn(async move {
        let (pod, uid) = loop {
            let row: Option<(String, String)> = sqlx::query_as(
                "SELECT pod_name, pod_uid FROM managed_box WHERE pod_uid IS NOT NULL",
            )
            .fetch_optional(&kubelet_pool)
            .await
            .map_err(|_| fleetd::Error::Managed("test kubelet could not read the box"))?;
            if let Some(row) = row {
                break row;
            }
            sleep(Duration::from_millis(100)).await;
        };
        let projected = projected_token(&signer, &pod, &uid)
            .map_err(|_| fleetd::Error::Managed("test kubelet could not sign"))?;
        let staged = token_file.with_extension("staged");
        std::fs::write(&staged, projected)
            .and_then(|()| std::fs::rename(&staged, &token_file))
            .map_err(fleetd::Error::Runtime)?;
        run_with_shell(config, &daemon_env, shell, async {
            let _ = stopped.await;
        })
        .await
    });

    Ok(Rig {
        url,
        alice_id,
        pool,
        fake,
        alice,
        mallory,
        root,
        stop: Some(stop),
        daemon: Some(daemon),
        rewriter,
        _dir: dir,
    })
}

struct NoGithub;

#[tonic::async_trait]
impl fleet_server::cred::github::GithubApi for NoGithub {
    async fn user(
        &self,
        _token: &Secret,
    ) -> Result<fleet_server::cred::github::GithubUser, fleet_server::cred::github::GithubError>
    {
        Err(fleet_server::cred::github::GithubError::Unavailable)
    }
}

fn login_access(logins: &Path) -> TestResult<LoginAccess> {
    use std::os::unix::fs::MetadataExt;
    std::fs::create_dir_all(logins)?;
    let meta = std::fs::metadata(logins)?;
    Ok(LoginAccess {
        uid: meta.uid(),
        gid: meta.gid(),
    })
}

fn release(root: &Path, name: &str) -> TestResult {
    std::fs::write(root.join("gate").join(name), "")?;
    Ok(())
}

#[expect(clippy::too_many_lines, reason = "one linear journey")]
async fn journey(pool: PgPool) -> TestResult {
    let mut rig = rig(pool).await?;
    let (url, alice) = (rig.url.clone(), rig.alice.clone());
    let console_dir = rig.root.join("consoles");
    std::fs::create_dir(&console_dir)?;

    let stores = StoreSet::new(
        Arc::new(MemoryStore::new(MemoryMode::Works)),
        Arc::new(MemoryStore::new(MemoryMode::Works)),
    );
    let seams = LoginSeams::new(
        Arc::new(ApprovingBrowser {
            logins: CliLogins::new(rig.pool.clone(), Arc::new(CliClock)),
            user: rig.alice_id,
            runtime: tokio::runtime::Handle::current(),
        }),
        Duration::from_secs(1),
    );
    let (login, out) = cli_auth(&url, &stores, Some(&seams), &["login", "--loopback"]).await;
    login?;
    assert!(out.contains("signed in to http://127.0.0.1:"), "{out}");
    assert!(out.contains("token_source\tkeychain"), "{out}");
    let (status, out) = cli_auth(&url, &stores, None, &["status"]).await;
    status?;
    assert!(out.contains("username\talice"), "{out}");
    assert!(out.contains("token_source\tkeychain"), "{out}");
    assert!(out.contains("token_expires\t20"), "{out}");
    let (logout, out) = cli_auth(&url, &stores, None, &["logout"]).await;
    logout?;
    assert!(out.contains("revoked the token on the server"), "{out}");
    let (after, _) = cli_auth(&url, &stores, None, &["status"]).await;
    assert_eq!(
        after.err().map(|err| err.to_string()),
        Some("not signed in, run `fleet auth login`".to_owned())
    );

    let (refused, _) = plain(&url, STATIC_CLIENT_TOKEN, &["box", "add"]).await;
    assert_eq!(
        refused.err().map(|err| err.to_string()),
        Some("a per-user API token is required to manage your box".to_owned())
    );

    let shown = Shown::default();
    let console = Console::attach(&console_dir, "setup")?;
    let wizard = fleet(
        &url,
        &alice,
        &["box", "setup", "--repo", REPO],
        Box::new(Cursor::new(format!("{LOGIN}\n").into_bytes())),
        true,
        shown.clone(),
    );
    let user = async {
        console
            .wait_for("https://claude.example.invalid/oauth/authorize?state=journey")
            .await?;
        console.wait_for("Paste the code here: ").await?;
        console.send(format!("{CODE}\n").as_bytes())?;
        shown.wait_for("running in").await?;
        release(&rig.root, "smoke-go")
    };
    let Ok((ran, acted)) = timeout(STEP * 2, async { tokio::join!(wizard, user) }).await else {
        let report = format!(
            "setup timed out\nshown: {:?}\npty: {:?}\nstderr: {:?}",
            shown.text(),
            console.text(),
            console.stderr_text()
        );
        drop(console);
        return Err(report.into());
    };
    if let Err(err) = &ran {
        let mut detail = String::new();
        for line in shown.lines() {
            if let Some(id) = line
                .strip_prefix("smoke job ")
                .and_then(|rest| rest.strip_suffix(" queued"))
            {
                for verb in ["status", "logs"] {
                    detail.push_str(&plain(&url, &alice, &[verb, id]).await.1);
                }
            }
        }
        return Err(format!("setup failed: {err:?}\nshown: {:?}\n{detail}", shown.text()).into());
    }
    acted?;
    assert!(
        console.text().contains("Login successful"),
        "{}",
        console.text()
    );
    assert!(
        console
            .stderr_text()
            .contains("name for your Claude login [personal]: "),
        "{}",
        console.stderr_text()
    );
    drop(console);

    let box_name: String = sqlx::query_scalar("SELECT name FROM managed_box")
        .fetch_one(&rig.pool)
        .await?;
    let lines = shown.lines();
    let smoke_id = lines
        .iter()
        .find_map(|line| {
            line.strip_prefix("smoke job ")
                .and_then(|rest| rest.strip_suffix(" queued"))
        })
        .ok_or("no smoke job line")?
        .to_owned();
    let progress = format!(
        "ok config_dir={}",
        rig.root.join("home/.claude-logins").join(LOGIN).display()
    );
    assert!(
        lines
            .last()
            .is_some_and(|line| line.starts_with("timing: total ")),
        "{lines:?}"
    );
    let lines: Vec<String> = lines
        .into_iter()
        .filter(|line| !line.starts_with("timing: "))
        .collect();
    assert_eq!(
        lines,
        vec![
            "no box yet, adding one".to_owned(),
            format!("box {box_name} starting"),
            format!("box {box_name} ready"),
            "starting Claude sign-in in your box".to_owned(),
            format!("login {LOGIN} ready (1 of {MAX_LOGINS})"),
            "git access and secrets: skipped, add later with: fleet repo add <url>, fleet env --help"
                .to_owned(),
            format!("smoke job {smoke_id} queued"),
            format!("running in {box_name} with login {LOGIN}"),
            "succeeded".to_owned(),
            progress,
            "setup complete".to_owned(),
        ]
    );

    let (submitted, out) = plain(
        &url,
        &alice,
        &[
            "submit",
            "--repo",
            REPO,
            "--base",
            "main",
            "--login",
            LOGIN,
            "--no-pr",
            HOLD_PROMPT,
        ],
    )
    .await;
    submitted?;
    let job_id = out.trim().to_owned();
    assert_ne!(job_id, "");
    let stored_id = job_id.to_ascii_uppercase();
    let live = rig.root.join("gate").join(format!("live-{stored_id}"));
    let deadline = Instant::now() + STEP;
    while !live.exists() {
        assert!(Instant::now() < deadline, "the held job never started");
        sleep(Duration::from_millis(100)).await;
    }

    let picked = Shown::default();
    let console = Console::attach(&console_dir, "exec-job")?;
    let exec = fleet(
        &url,
        &alice,
        &["exec"],
        Box::new(PickLine::new(picked.clone(), "job ")),
        true,
        picked.clone(),
    );
    let user = async {
        console.wait_for("journey$ ").await?;
        console.send(b"pwd\n")?;
        console
            .wait_for(&format!("{}/jobs/{stored_id}", rig.root.display()))
            .await?;
        console.send(b"echo journey-$((6*7))\n")?;
        console.wait_for("journey-42").await?;
        console.send(b"exit\n")?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    let (ran, acted) = timeout(STEP * 2, async { tokio::join!(exec, user) }).await?;
    let tail = console.text();
    let fin = rig
        .daemon
        .as_ref()
        .is_some_and(tokio::task::JoinHandle::is_finished);
    let rows: Vec<String> = sqlx::query_scalar("SELECT concat_ws(' ', target_kind, end_reason, bytes_to_box, bytes_from_box, ended_at - started_at) FROM shell_session ORDER BY id").fetch_all(&rig.pool).await?;
    ran.map_err(|err| format!("exec job: {err}; daemon finished: {fin}; sessions: {rows:?}; console: {tail:?}; picker: {:?}", picked.lines()))?;
    acted?;
    drop(console);
    let listed = picked.lines();
    assert_eq!(listed.len(), 3, "{listed:?}");
    assert!(
        listed
            .first()
            .is_some_and(|line| line.starts_with(&format!("1) box {box_name}  age "))
                || line.starts_with(&format!("1) job {job_id}  box {box_name}  repo "))),
        "{listed:?}"
    );

    let picked = Shown::default();
    let console = Console::attach(&console_dir, "exec-home")?;
    let exec = fleet(
        &url,
        &alice,
        &["exec"],
        Box::new(PickLine::new(picked.clone(), "box ")),
        true,
        picked.clone(),
    );
    let user = async {
        console.wait_for("journey$ ").await?;
        console.send(b"echo home-$((6*7)):$HOME\n")?;
        console
            .wait_for(&format!("home-42:{}/home", rig.root.display()))
            .await?;
        console.send(b"exit\n")?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    let (ran, acted) = timeout(STEP * 2, async { tokio::join!(exec, user) }).await?;
    let tail = console.text();
    ran.map_err(|err| format!("exec home: {err}; console: {tail:?}"))?;
    acted?;
    drop(console);

    let (stranger, out) = plain(&url, &rig.mallory, &["exec", &job_id]).await;
    assert_eq!(
        stranger.err().map(|err| err.to_string()),
        Some("no running job with that id in your box".to_owned())
    );
    assert!(!out.contains(&job_id));

    let before = count(&rig.pool, "SELECT count(*) FROM jobs").await?;
    let (unknown, out) = plain(
        &url,
        &alice,
        &[
            "submit",
            "--repo",
            REPO,
            "--base",
            "main",
            "--login",
            "nosuchlogin",
            "--no-pr",
            "x",
        ],
    )
    .await;
    let refusal = unknown.err().map(|err| err.to_string());
    assert!(
        refusal
            .as_deref()
            .is_some_and(|text| !text.is_empty() && !text.contains("nosuchlogin")),
        "{refusal:?}"
    );
    assert_eq!(out, "");
    assert_eq!(count(&rig.pool, "SELECT count(*) FROM jobs").await?, before);

    release(&rig.root, "release")?;
    let (watched, out) = plain(&url, &alice, &["watch", &job_id]).await;
    watched?;
    assert!(out.contains("SUCCEEDED"), "{out}");

    let boxes = count(&rig.pool, "SELECT count(*) FROM managed_box").await?;
    let logins = count(
        &rig.pool,
        "SELECT count(*) FROM credentials WHERE kind = 'claude_login'",
    )
    .await?;
    let jobs = count(&rig.pool, "SELECT count(*) FROM jobs").await?;
    let calls = rig.fake.calls().len();
    let again = Shown::default();
    fleet(
        &url,
        &alice,
        &["box", "setup", "--no-smoke"],
        Box::new(Cursor::new(b"n\n".to_vec())),
        true,
        again.clone(),
    )
    .await?;
    let again_lines: Vec<String> = again
        .lines()
        .into_iter()
        .filter(|line| !line.starts_with("timing: "))
        .collect();
    assert_eq!(
        again_lines,
        vec![
            format!("box {box_name} ok"),
            format!("logins ok (1 of {MAX_LOGINS})"),
            "git access and secrets: skipped, add later with: fleet repo add <url>, fleet env --help"
                .to_owned(),
            "smoke job skipped (--no-smoke)".to_owned(),
            "setup complete".to_owned(),
        ]
    );
    assert_eq!(
        count(&rig.pool, "SELECT count(*) FROM managed_box").await?,
        boxes
    );
    assert_eq!(
        count(
            &rig.pool,
            "SELECT count(*) FROM credentials WHERE kind = 'claude_login'"
        )
        .await?,
        logins
    );
    assert_eq!(count(&rig.pool, "SELECT count(*) FROM jobs").await?, jobs);
    assert_eq!(rig.fake.calls().len(), calls);

    if let Some(stop) = rig.stop.take() {
        let _ = stop.send(());
    }
    if let Some(daemon) = rig.daemon.take() {
        timeout(Duration::from_secs(30), daemon).await???;
    }
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn box_setup_and_run_job(pool: PgPool) -> TestResult {
    timeout(OUTER, journey(pool)).await?
}
