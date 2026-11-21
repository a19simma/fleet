//! fleet-server: serves the Fleet gRPC API and a plain health endpoint.

use std::future::Future;
use std::io::Write as _;
use std::pin::Pin;
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use fleet_server::auth::BearerAuth;
use fleet_server::auth::client_identity::ClientIdentity;
use fleet_server::auth::client_verifier::{ClientVerifier, HttpsJwks, SystemClock, TokenVerifier};
use fleet_server::auth::enrol_verifier::EnrolVerifier;
use fleet_server::boxes::{
    BoxControl, BoxManager, KubePlatform, RECONCILE_INTERVAL, run_reconciler,
};
use fleet_server::catalog_convert::{Mode, Report, convert};
use fleet_server::config::{
    Config, CredentialsState, Forge, RepoHosts, UpdateSource, exposed_binds,
};
use fleet_server::cred::admin::{
    AdminError, AdminInvocation, SETUP_CODE_TTL_HOURS, parse, run as run_admin,
};
use fleet_server::cred::app_mint::AppClient;
use fleet_server::cred::forge_verify::{ForgejoVerifier, PgHostDirectory};
use fleet_server::cred::github::HttpsGithub;
use fleet_server::cred::https::ForgeTransport;
use fleet_server::cred::password::BootstrapPassword;
use fleet_server::cred::pinned::PinnedHttps;
use fleet_server::cred::release::ReleaseFetcher;
use fleet_server::cred::repo_store::RepoStore;
use fleet_server::cred::repo_verify::{GithubVerifier, RepoVerifiers};
use fleet_server::cred::store::{AppIdCheck, AppLane, CredentialStore};
use fleet_server::cred::users::EnrolTtl;
use fleet_server::cred::{CredentialService, RepoService, Users};
use fleet_server::environments::{EnvironmentService, EnvironmentStore};
use fleet_server::reaper::{DEFAULT_REAP_PERIOD, run_reaper};
use fleet_server::retention::run_retention;
use fleet_server::service::{
    EnrolHandler, ShellLimits, UpdateRelay, build_web, serve_enrol, serve_internal,
    serve_with_boxes,
};
use fleet_server::store::Store;
use fleet_server::supervise::{BoxError, supervise};
use fleet_server::update_feed::{FeedCache, FeedPoller, FeedSource, ReleaseFeed, SystemJitter};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tonic::transport::server::TcpIncoming;
use tracing_subscriber::EnvFilter;

const MAX_CONNECTIONS: u32 = 10;
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
const STATEMENT_TIMEOUT_MS: &str = "10000";

/// The only text of a refused start when boxes are on and no cluster client can be built.
const BOXES_CLIENT_FAILED: &str = "cannot build the Kubernetes client for managed boxes";

/// What `FLEET_BOXES_IMAGE` turns on: the control handle for the admin RPCs and the reconciler
/// task. Both are `None` while boxes are off.
struct Boxes {
    control: Option<Arc<dyn BoxControl>>,
    reconciler: Option<JoinHandle<()>>,
}

/// Builds the box manager over the cluster client from `client` and starts its reconciler,
/// which ends when `stop_rx` holds `true`. Does nothing while `config.boxes` is `None`.
///
/// # Errors
///
/// Returns [`BOXES_CLIENT_FAILED`] when `client` fails. The cause is dropped so no cluster
/// detail reaches the message.
async fn managed_boxes<E>(
    config: &Config,
    pool: &sqlx::PgPool,
    stop_rx: watch::Receiver<bool>,
    client: impl Future<Output = Result<kube::Client, E>>,
) -> Result<Boxes, BoxError> {
    let Some(boxes) = config.boxes.clone() else {
        return Ok(Boxes {
            control: None,
            reconciler: None,
        });
    };
    let client = client
        .await
        .map_err(|_| BoxError::from(BOXES_CLIENT_FAILED))?;
    let platform = KubePlatform::new(client, boxes.clone());
    let manager = Arc::new(BoxManager::new(pool.clone(), platform, boxes));
    let reconciler = tokio::spawn(run_reconciler(
        Arc::clone(&manager),
        RECONCILE_INTERVAL,
        stop_rx,
    ));
    tracing::info!("managed boxes on");
    Ok(Boxes {
        control: Some(manager),
        reconciler: Some(reconciler),
    })
}

async fn join_reconciler(task: Option<JoinHandle<()>>) {
    if let Some(task) = task
        && let Err(err) = task.await
    {
        tracing::error!(panicked = err.is_panic(), "box reconciler task died");
    }
}

async fn termination() {
    let terminate = async {
        match signal(SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(err) => {
                tracing::error!(%err, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            if let Err(err) = result {
                tracing::error!(%err, "cannot listen for SIGINT");
                std::future::pending::<()>().await;
            }
        }
        () = terminate => {}
    }
}

async fn stopped(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

async fn bootstrap_password(config: &Config, users: &Users) -> Result<BootstrapPassword, BoxError> {
    let Some(plain) = config.bootstrap_password.as_ref() else {
        return Ok(BootstrapPassword::disarmed());
    };
    if !users.bootstrap_password_armed().await? {
        tracing::info!("FLEET_BOOTSTRAP_PASSWORD is ignored: setup is already closed");
        return Ok(BootstrapPassword::disarmed());
    }
    let password = BootstrapPassword::from_plaintext(plain.expose().to_owned()).await?;
    tracing::info!("the bootstrap password is armed for the first admin");
    Ok(password)
}

async fn credential_service(
    config: &Config,
    pool: &sqlx::PgPool,
    github_app: Option<AppLane>,
) -> Result<(Option<CredentialService>, Option<EnvironmentService>), BoxError> {
    let rows_exist: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM credentials)")
        .fetch_one(pool)
        .await?;
    let state = CredentialsState::resolve(config.master_key_file.as_deref(), rows_exist)?;
    let CredentialsState::Enabled(sealer) = state else {
        tracing::info!("{}", CredentialsState::DISABLED_NOTICE);
        return Ok((None, None));
    };
    tracing::info!("credential master key loaded");
    let environments = EnvironmentService::new(EnvironmentStore::new(pool.clone(), sealer.clone()));
    let github = HttpsGithub::new()?;
    let mut store = CredentialStore::new(pool.clone(), sealer);
    if let Some(lane) = github_app {
        store = store.with_github_app(lane);
    }
    let transport = PinnedHttps::system()?;
    let repos = repo_service(pool, &store, Arc::new(transport));
    Ok((
        Some(CredentialService::new(store, Arc::new(github)).with_repos(repos)),
        Some(environments),
    ))
}

/// The repository registry service: verification dispatches by the `git_hosts` row of the
/// repository host through `transport`, and the operator host list is not consulted.
fn repo_service(
    pool: &sqlx::PgPool,
    store: &CredentialStore,
    transport: Arc<dyn ForgeTransport>,
) -> RepoService {
    let directory = Arc::new(PgHostDirectory::new(pool.clone()));
    let github = GithubVerifier::new(transport.clone(), Some(Arc::new(store.clone())));
    let forgejo = ForgejoVerifier::new(transport, directory.clone());
    let verifiers = RepoVerifiers::new(RepoHosts::none())
        .with(Forge::Github, Arc::new(github))
        .with(Forge::Forgejo, Arc::new(forgejo))
        .with_directory(directory);
    RepoService::new(
        RepoStore::new(pool.clone(), store.clone()),
        Arc::new(verifiers),
    )
}

/// Starts the release feed poller when `source` is set and returns the cache it fills with its
/// task.
/// `make_source` runs only then. The poll loop runs inside the task, so a slow first fetch never
/// delays readiness, and the task ends when `stop_rx` holds `true`.
///
/// # Errors
///
/// Returns the error of `make_source`.
fn spawn_update_feed(
    source: Option<&UpdateSource>,
    interval: Duration,
    stop_rx: watch::Receiver<bool>,
    make_source: impl FnOnce(&UpdateSource) -> Result<Arc<dyn FeedSource>, BoxError>,
) -> Result<Option<(FeedCache, JoinHandle<()>)>, BoxError> {
    let Some(update) = source else {
        return Ok(None);
    };
    let repo = update.repo();
    let source = make_source(update)?;
    let cache = FeedCache::new();
    let poller = FeedPoller::new(source, cache.clone(), interval, Arc::new(SystemJitter));
    tracing::info!(%repo, "release feed polling started");
    Ok(Some((cache, poller.spawn(stop_rx))))
}

async fn join_feed(task: Option<JoinHandle<()>>) {
    if let Some(task) = task
        && let Err(err) = task.await
    {
        tracing::error!(panicked = err.is_panic(), "release feed task died");
    }
}

/// The relay for `config`: the feed when `FLEET_UPDATE_HOST` and `FLEET_UPDATE_REPO` are set,
/// else the file source.
fn update_relay(
    config: &Config,
    pool: &sqlx::PgPool,
    stop_rx: watch::Receiver<bool>,
) -> Result<(UpdateRelay, Option<JoinHandle<()>>), BoxError> {
    let feed = spawn_update_feed(
        config.update_source.as_ref(),
        config.update_poll,
        stop_rx,
        |source| release_source(source, pool.clone()),
    )?;
    Ok(match feed {
        Some((cache, task)) => (UpdateRelay::from_feed(cache), Some(task)),
        None => (UpdateRelay::new(config.update_manifest.clone()), None),
    })
}

/// The release fetcher for `source` over `transport`, reading the release host's grant from
/// the `git_hosts` table in `pool`.
fn release_fetcher(
    source: &UpdateSource,
    transport: Arc<dyn ForgeTransport>,
    pool: sqlx::PgPool,
) -> ReleaseFetcher {
    ReleaseFetcher::new(transport, source.host().clone())
        .with_grants(Arc::new(fleet_server::hosts::HostStore::new(pool)))
}

fn release_source(
    source: &UpdateSource,
    pool: sqlx::PgPool,
) -> Result<Arc<dyn FeedSource>, BoxError> {
    let fetcher = release_fetcher(source, Arc::new(PinnedHttps::system()?), pool);
    Ok(Arc::new(ReleaseFeed::new(fetcher, source.repo().clone())))
}

fn configured_store(pool: sqlx::PgPool, config: &Config) -> Store {
    Store::new(pool)
        .with_max_ci_retries(config.max_ci_retries)
        .with_model_allowlist(config.model_allowlist.clone())
}

async fn log_setup_path(users: &Users) -> Result<(), BoxError> {
    if let Some(code) = users.issue_setup_code().await? {
        tracing::warn!(
            setup_path = %format!("/setup/{}", String::from_utf8_lossy(code.expose())),
            "no users exist: open this path on the server's public address to create the admin; it works once and changes on restart"
        );
    }
    Ok(())
}

async fn load_github_app(config: &Config) -> Result<Option<AppLane>, BoxError> {
    let Some(app) = config.github_app.as_ref() else {
        return Ok(None);
    };
    let key = app
        .load_key()
        .map_err(|err| format!("FLEET_GITHUB_APP_KEY_FILE: {err}"))?;
    tracing::info!("github app key loaded");
    let lane = AppLane::new(
        key,
        app.app_id_text(),
        AppClient::new()?,
        app.bot.clone(),
        app.policy.clone(),
    );
    match lane.check_app_id().await {
        AppIdCheck::Mismatch => {
            Err("FLEET_GITHUB_APP_KEY_FILE: the key does not belong to FLEET_GITHUB_APP_ID".into())
        }
        AppIdCheck::Match => Ok(Some(lane)),
        AppIdCheck::Unchecked => {
            tracing::warn!("github app id check skipped: GitHub could not be reached");
            Ok(Some(lane))
        }
    }
}

async fn connect_pool(config: &Config) -> Result<sqlx::PgPool, BoxError> {
    let options = PgConnectOptions::from_str(config.database_url.expose())?
        .options([("statement_timeout", STATEMENT_TIMEOUT_MS)]);
    Ok(PgPoolOptions::new()
        .max_connections(MAX_CONNECTIONS)
        .acquire_timeout(ACQUIRE_TIMEOUT)
        .connect_with(options)
        .await?)
}

/// Warns once when `FLEET_REPO_HOSTS` changed the operator host list, because `git_hosts` rows
/// are the source of hosts and the variable no longer decides which hosts are allowed.
fn warn_repo_hosts_ignored(config: &Config) {
    if config.repo_hosts.is_non_default() {
        tracing::warn!(
            "FLEET_REPO_HOSTS is set but git_hosts rows replace it: add hosts through the git_hosts table"
        );
    }
}

/// Converts Catalog Selections into inline Profile versions once, after the schema migration.
///
/// Returns `None` and converts nothing once a conversion run has finished, so a restart leaves
/// Profiles saved after that run alone. The log line carries counts only, never a Profile or
/// item name.
async fn convert_catalog(pool: &sqlx::PgPool) -> Result<Option<Report>, BoxError> {
    let Some(report) = convert(pool, Mode::Apply).await? else {
        tracing::info!("catalog conversion already ran");
        return Ok(None);
    };
    tracing::info!(
        catalog_rows_skipped = report.catalog_rows_skipped,
        converted = report.converted(),
        unchanged = report.unchanged(),
        skipped = report.skipped(),
        tools_dropped = report.tools_dropped(),
        "catalog conversion finished"
    );
    Ok(Some(report))
}

/// Converts the catalog, then ends every shell session row a dead process left open.
///
/// Runs before the listeners bind, so no live relay owns an open row yet.
async fn prepare_data(pool: &sqlx::PgPool) -> Result<(), BoxError> {
    convert_catalog(pool).await?;
    let closed = fleet_server::service::close_open_sessions(pool).await?;
    tracing::info!(closed, "stale shell sessions closed");
    Ok(())
}

async fn run() -> Result<(), BoxError> {
    run_with(Config::from_env()?).await
}

/// Spawns the reaper and the retention sweep, both ending when `stop_rx` flips.
fn spawn_sweeps(
    store: &Store,
    config: &Config,
    stop_rx: &watch::Receiver<bool>,
) -> (JoinHandle<()>, JoinHandle<()>) {
    let reaper = tokio::spawn(run_reaper(
        store.clone(),
        DEFAULT_REAP_PERIOD,
        stop_rx.clone(),
        None,
    ));
    let retention = tokio::spawn(run_retention(
        store.clone(),
        config.retention,
        config.retention_interval,
        stop_rx.clone(),
        None,
    ));
    (reaper, retention)
}

/// The bearer check for the gRPC listeners: both static tokens, the user lookup and the proxy hop
/// count the anonymous sign-in limits read.
fn bearer_auth(config: &Config, users: Users) -> BearerAuth {
    BearerAuth::new(&config.token, config.client_token.as_ref())
        .with_users(users)
        .with_trusted_hops(config.trusted_proxy_hops)
        .with_web_origin(config.web_origin.clone())
}

/// Runs the server for `config`. Startup notices are logged before any connection is made.
async fn run_with(config: Config) -> Result<(), BoxError> {
    Box::pin(run_boxed(config)).await
}

async fn run_boxed(config: Config) -> Result<(), BoxError> {
    warn_repo_hosts_ignored(&config);
    let Identities { client, enrol } = identities(&config)?;
    let github_app = load_github_app(&config).await?;
    let pool = connect_pool(&config).await?;
    let store = configured_store(pool.clone(), &config);
    store.migrate().await?;
    prepare_data(&pool).await?;

    let (credential_service, environment_service) =
        credential_service(&config, &pool, github_app).await?;

    let users = Users::new(pool.clone());
    log_setup_path(&users).await?;

    let password = bootstrap_password(&config, &users).await?;
    let web = build_web(
        &config,
        &pool,
        &users,
        credential_service.clone(),
        environment_service.clone(),
        store.clone(),
        password,
    )?;

    warn_exposed(&config);
    let grpc = TcpIncoming::from(TcpListener::bind(config.listen).await?);
    let internal = bind_internal(config.internal_listen, client).await?;
    let enrol = bind_internal(config.enrol_listen, enrol).await?;
    let health = TcpListener::bind(config.health_listen).await?;
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        grpc = %config.listen,
        health = %config.health_listen,
        internal = ?config.internal_listen,
        enrol = ?config.enrol_listen,
        "fleet-server started"
    );

    let (stop_tx, stop_rx) = watch::channel(false);
    let stop_tx = Arc::new(stop_tx);
    let signal_stop = Arc::clone(&stop_tx);
    tokio::spawn(async move {
        termination().await;
        tracing::info!("shutdown requested");
        signal_stop.send_replace(true);
    });

    let (reaper, retention) = spawn_sweeps(&store, &config, &stop_rx);
    let (update, feed_task) = update_relay(&config, &pool, stop_rx.clone())?;
    let Boxes {
        control: box_control,
        reconciler,
    } = managed_boxes(&config, &pool, stop_rx.clone(), kube::Client::try_default()).await?;
    let enrol_server = enrol_server(users.clone(), enrol, stop_rx.clone());
    let auth = bearer_auth(&config, users);
    let internal_server = internal_server(
        Internal {
            store: store.clone(),
            auth: auth.clone(),
            credentials: credential_service.clone(),
            environments: environment_service.clone(),
            update: update.clone(),
        },
        internal,
        stop_rx.clone(),
    );
    let grpc_server = async {
        serve_with_boxes(
            &store,
            &auth,
            web,
            (
                credential_service,
                environment_service,
                box_control,
                config.box_shell.then(ShellLimits::default),
            ),
            update,
            grpc,
            stopped(stop_rx.clone()),
        )
        .await
        .map_err(BoxError::from)
    };
    let health_server = async {
        let app = Router::new().route("/healthz", get(|| async { "ok" }));
        axum::serve(health, app)
            .with_graceful_shutdown(stopped(stop_rx.clone()))
            .await
            .map_err(BoxError::from)
    };
    let served = async {
        tokio::try_join!(grpc_server, internal_server, enrol_server, health_server).map(|_| ())
    };
    let result = supervise(served, reaper, &stop_tx).await;
    if let Err(err) = retention.await {
        tracing::error!(panicked = err.is_panic(), "retention task died");
    }
    join_feed(feed_task).await;
    join_reconciler(reconciler).await;
    result?;
    tracing::info!("fleet-server stopped");
    Ok(())
}

/// Binds the internal listener when both its address and the client verifier are configured.
async fn bind_internal<C>(
    addr: Option<std::net::SocketAddr>,
    client: Option<C>,
) -> Result<Option<(TcpIncoming, C)>, BoxError> {
    match (addr, client) {
        (Some(addr), Some(client)) => Ok(Some((
            TcpIncoming::from(TcpListener::bind(addr).await?),
            client,
        ))),
        _ => Ok(None),
    }
}

/// Refused start: the internal listener is on and no client allowlist is configured.
const INTERNAL_WITHOUT_CLIENTS: &str =
    "FLEET_INTERNAL_LISTEN is set without FLEET_INTERNAL_CLIENTS: refusing to start";

/// Refused start: the enrolment listener is on and no issuer and JWKS settings are configured.
const ENROL_WITHOUT_IDENTITY: &str =
    "FLEET_ENROL_LISTEN is set without FLEET_INTERNAL_ISSUER: refusing to start";

/// The token verifiers of the listeners that are on. Both share one key cache.
struct Identities {
    client: Option<ClientIdentity>,
    enrol: Option<EnrolVerifier<HttpsJwks, SystemClock>>,
}

/// Builds the verifiers over one [`TokenVerifier`] on the API server JWKS: a [`ClientVerifier`]
/// for the internal listener's allowlist and an [`EnrolVerifier`] for the enrolment listener.
/// Each is `None` when its listener is off.
///
/// # Errors
///
/// Refuses with [`INTERNAL_WITHOUT_CLIENTS`] when the internal listener is on without an
/// allowlist, and with [`ENROL_WITHOUT_IDENTITY`] when the enrolment listener is on without the
/// issuer settings.
fn identities(config: &Config) -> Result<Identities, BoxError> {
    let identity = config.internal_client.as_ref();
    if config.internal_listen.is_some() && identity.is_none() {
        return Err(INTERNAL_WITHOUT_CLIENTS.into());
    }
    if config.enrol_listen.is_some() && identity.is_none() {
        return Err(ENROL_WITHOUT_IDENTITY.into());
    }
    let Some(identity) = identity else {
        return Ok(Identities {
            client: None,
            enrol: None,
        });
    };
    let core = Arc::new(TokenVerifier::new(
        identity.issuer().to_owned(),
        HttpsJwks::new(identity),
        SystemClock,
    ));
    Ok(Identities {
        client: config.internal_listen.map(|_| {
            ClientIdentity::new(ClientVerifier::with_core(
                Arc::clone(&core),
                identity.clients().to_vec(),
            ))
        }),
        enrol: config.enrol_listen.map(|_| EnrolVerifier::new(core)),
    })
}

/// Serves the enrolment listener until `stop` flips, or resolves at once when
/// `FLEET_ENROL_LISTEN` is unset.
fn enrol_server(
    users: Users,
    incoming: Option<(TcpIncoming, EnrolVerifier<HttpsJwks, SystemClock>)>,
    stop: watch::Receiver<bool>,
) -> Pin<Box<dyn Future<Output = Result<(), BoxError>> + Send>> {
    Box::pin(async move {
        let Some((incoming, verifier)) = incoming else {
            return Ok(());
        };
        let handler = EnrolHandler::new(users, Arc::new(verifier), EnrolTtl::default());
        serve_enrol(handler, incoming, stopped(stop))
            .await
            .map_err(BoxError::from)
    })
}

/// Logs a warning for each listener bound off the loopback interface.
fn warn_exposed(config: &Config) {
    for bind in exposed_binds(
        &config.listen,
        &config.health_listen,
        config.internal_listen,
    ) {
        tracing::warn!(listen = %bind.addr, "{}", bind.warning);
    }
}

/// What the internal listener serves: the same services as the public one.
struct Internal {
    store: Store,
    auth: BearerAuth,
    credentials: Option<CredentialService>,
    environments: Option<EnvironmentService>,
    update: UpdateRelay,
}

/// Serves the internal gRPC listener behind its client identity check until `stop` flips, or
/// resolves at once when `FLEET_INTERNAL_LISTEN` is unset.
fn internal_server(
    routes: Internal,
    incoming: Option<(TcpIncoming, ClientIdentity)>,
    stop: watch::Receiver<bool>,
) -> Pin<Box<dyn Future<Output = Result<(), BoxError>> + Send>> {
    Box::pin(async move {
        let Some((incoming, client)) = incoming else {
            return Ok(());
        };
        serve_internal(
            &routes.store,
            &client,
            &routes.auth,
            routes.credentials,
            routes.environments,
            routes.update,
            incoming,
            stopped(stop),
        )
        .await
        .map_err(BoxError::from)
    })
}

async fn admin_pool() -> Result<sqlx::PgPool, AdminError> {
    let url = std::env::var("FLEET_DATABASE_URL").map_err(|_| AdminError::MissingDatabaseUrl)?;
    let options = PgConnectOptions::from_str(&url)?;
    Ok(PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(ACQUIRE_TIMEOUT)
        .connect_with(options)
        .await?)
}

async fn catalog_convert_dry_run() -> Result<(), AdminError> {
    let pool = admin_pool().await?;
    let report = convert(&pool, Mode::DryRun)
        .await
        .map_err(|_| AdminError::Conversion)?;
    let text = report.map_or_else(
        || "catalog conversion already ran\n".to_owned(),
        |r| r.to_string(),
    );
    std::io::stdout()
        .write_all(text.as_bytes())
        .map_err(|_| AdminError::Output)
}

async fn admin(args: &[String]) -> Result<(), AdminError> {
    let cmd = match parse(args)? {
        AdminInvocation::CatalogConvertDryRun => return catalog_convert_dry_run().await,
        AdminInvocation::User(cmd) => cmd,
    };
    let pool = admin_pool().await?;
    let operator = std::env::var("USER")
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());
    let done = run_admin(&pool, &cmd, &operator).await?;
    let report = match (&done.setup_code, done.admin) {
        (Some(code), _) => format!(
            "user: {}\npasskeys removed: {}\nsessions revoked: {}\napi tokens revoked: {}\nsetup code: {}\nthe code works once and expires in {} hours\n",
            done.username,
            done.passkeys_removed,
            done.sessions_revoked,
            done.tokens_revoked,
            String::from_utf8_lossy(code.expose()),
            SETUP_CODE_TTL_HOURS
        ),
        (None, flag) => format!(
            "user: {}\nadmin: {}\n",
            done.username,
            flag.unwrap_or(false)
        ),
    };
    std::io::stdout()
        .write_all(report.as_bytes())
        .map_err(|_| AdminError::Output)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some((first, rest)) = args.split_first()
        && first == "admin"
    {
        return match admin(rest).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("fleet-server admin: {err}");
                ExitCode::from(err.exit_code())
            }
        };
    }
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
    match Box::pin(run()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(%err, "fleet-server failed");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn config(allowlist: Option<&'static str>) -> Config {
        Config::from_lookup(|var| match var {
            "FLEET_DATABASE_URL" => Some("postgres://h/db".to_owned()),
            "FLEET_TOKEN" => Some(TOKEN.to_owned()),
            "FLEET_MODEL_ALLOWLIST" => allowlist.map(str::to_owned),
            _ => None,
        })
        .unwrap()
    }

    #[sqlx::test]
    async fn startup_conversion_converts_each_profile_once(pool: sqlx::PgPool) {
        Store::new(pool.clone()).migrate().await.unwrap();
        let profile = fleet_core::Profile::default();
        let (hash, canonical) = (profile.hash(), profile.canonical_json());
        sqlx::query(
            "WITH u AS (INSERT INTO users (username) VALUES ('alice') RETURNING id), \
             b AS (INSERT INTO profile_blob (hash, content, size) VALUES ($1, $2, $3)), \
             p AS (INSERT INTO profile (owner_user_id, name) SELECT id, 'p' FROM u RETURNING id) \
             INSERT INTO profile_version (profile_id, version, hash) SELECT id, 1, $1 FROM p",
        )
        .bind(hash.as_bytes().as_slice())
        .bind(canonical.as_slice())
        .bind(i32::try_from(canonical.len()).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO catalog_items (id, kind, name, content, digest, admin_enabled) \
             VALUES ('s', 'skill', 's', 'body', decode(repeat('00', 32), 'hex'), true)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let first = convert_catalog(&pool).await.unwrap().unwrap();
        assert_eq!(first.converted(), 1);
        assert_eq!(convert_catalog(&pool).await.unwrap(), None);
    }

    #[test]
    fn only_catalog_convert_dry_run_selects_the_dry_run() {
        let args = |list: &[&str]| list.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse(&args(&["catalog-convert", "--dry-run"])).unwrap(),
            AdminInvocation::CatalogConvertDryRun
        );
        for refused in [
            &["catalog-convert"][..],
            &["catalog-convert", "--apply"],
            &["catalog-convert", "--dry-run", "x"],
            &["--dry-run", "catalog-convert"],
            &["Catalog-Convert", "--dry-run"],
        ] {
            assert!(
                matches!(parse(&args(refused)), Err(AdminError::Usage)),
                "{refused:?}"
            );
        }
        assert!(matches!(
            fleet_server::cred::admin::parse_args(&args(&["catalog-convert", "--dry-run"])),
            Err(AdminError::Usage)
        ));
    }

    #[derive(Clone, Default)]
    struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn logged_by_warn(config: &Config) -> String {
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || warn_repo_hosts_ignored(config));
        let bytes = capture.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn a_set_repo_hosts_variable_logs_one_warning_and_an_unset_one_logs_none() {
        let set = Config::from_lookup(|var| match var {
            "FLEET_DATABASE_URL" => Some("postgres://h/db".to_owned()),
            "FLEET_TOKEN" => Some(TOKEN.to_owned()),
            "FLEET_REPO_HOSTS" => Some(String::new()),
            _ => None,
        })
        .unwrap();
        let line = logged_by_warn(&set);
        assert_eq!(line.matches("WARN").count(), 1, "{line}");
        assert!(line.contains("FLEET_REPO_HOSTS"), "{line}");
        assert!(line.contains("git_hosts rows replace it"), "{line}");
        assert_eq!(logged_by_warn(&config(None)), "");
    }

    fn internal_config(listen: bool) -> Config {
        Config::from_lookup(|var| match var {
            "FLEET_DATABASE_URL" => Some("postgres://127.0.0.1:1/db".to_owned()),
            "FLEET_TOKEN" => Some(TOKEN.to_owned()),
            "FLEET_INTERNAL_LISTEN" if listen => Some("127.0.0.1:0".to_owned()),
            "FLEET_INTERNAL_CLIENTS" if listen => {
                Some("system:serviceaccount:fleet:fleet-poc".to_owned())
            }
            "FLEET_INTERNAL_ISSUER" if listen => {
                Some("https://kubernetes.default.svc.cluster.local".to_owned())
            }
            _ => None,
        })
        .unwrap()
    }

    #[test]
    fn internal_identity_is_built_only_for_a_configured_listener() {
        let off = identities(&internal_config(false)).unwrap();
        assert!(off.client.is_none() && off.enrol.is_none());
        let on = identities(&internal_config(true)).unwrap();
        assert!(on.client.is_some() && on.enrol.is_none());
    }

    #[tokio::test]
    async fn startup_refuses_an_internal_listener_without_a_client_config() {
        let mut config = internal_config(true);
        config.internal_client = None;
        let err = run_with(config).await.unwrap_err();
        assert_eq!(err.to_string(), INTERNAL_WITHOUT_CLIENTS);
        let configured = run_with(internal_config(true)).await.unwrap_err();
        assert_ne!(configured.to_string(), INTERNAL_WITHOUT_CLIENTS);
    }

    fn enrol_config() -> Config {
        Config::from_lookup(|var| match var {
            "FLEET_DATABASE_URL" => Some("postgres://127.0.0.1:1/db".to_owned()),
            "FLEET_TOKEN" => Some(TOKEN.to_owned()),
            "FLEET_ENROL_LISTEN" => Some("127.0.0.1:0".to_owned()),
            "FLEET_INTERNAL_ISSUER" => {
                Some("https://kubernetes.default.svc.cluster.local".to_owned())
            }
            _ => None,
        })
        .unwrap()
    }

    #[test]
    fn enrol_verifier_is_built_only_for_a_configured_enrol_listener() {
        let on = identities(&enrol_config()).unwrap();
        assert!(on.enrol.is_some() && on.client.is_none());
    }

    #[tokio::test]
    async fn startup_refuses_an_enrol_listener_without_the_issuer_settings() {
        let mut config = enrol_config();
        config.internal_client = None;
        assert_eq!(
            run_with(config).await.unwrap_err().to_string(),
            ENROL_WITHOUT_IDENTITY
        );
        let configured = run_with(enrol_config()).await.unwrap_err();
        assert_ne!(configured.to_string(), ENROL_WITHOUT_IDENTITY);
    }

    fn unreachable_db(repo_hosts: Option<&'static str>) -> Config {
        Config::from_lookup(|var| match var {
            "FLEET_DATABASE_URL" => Some("postgres://127.0.0.1:1/db".to_owned()),
            "FLEET_TOKEN" => Some(TOKEN.to_owned()),
            "FLEET_REPO_HOSTS" => repo_hosts.map(str::to_owned),
            _ => None,
        })
        .unwrap()
    }

    async fn run_logged(config: Config) -> String {
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        assert!(run_with(config).await.is_err());
        drop(guard);
        let bytes = capture.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[tokio::test]
    async fn startup_logs_the_repo_hosts_warning_before_connecting() {
        let set = Box::pin(run_logged(unreachable_db(Some("")))).await;
        assert_eq!(set.matches("FLEET_REPO_HOSTS is set").count(), 1, "{set}");
        let unset = Box::pin(run_logged(unreachable_db(None))).await;
        assert_eq!(unset.matches("FLEET_REPO_HOSTS").count(), 0, "{unset}");
    }

    struct Counting(Arc<std::sync::atomic::AtomicUsize>);

    #[tonic::async_trait]
    impl FeedSource for Counting {
        async fn fetch_pair(
            &self,
        ) -> Result<(Vec<u8>, Vec<u8>), fleet_server::cred::release::ReleaseRefusal> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok((b"{\"seq\":1}".to_vec(), b"sig".to_vec()))
        }
    }

    fn feed_source() -> UpdateSource {
        UpdateSource::new(
            fleet_proto::UpdateHost::parse("forge.example").unwrap(),
            fleet_server::config::UpdateRepo::parse("acme/fleet").unwrap(),
        )
    }

    mod release_grants {
        use std::io;
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::Mutex;

        use fleet_server::cred::https::tls_config;
        use fleet_server::cred::pinned::{Dial, Resolve};
        use fleet_server::cred::release::ReleaseRefusal;
        use sqlx::PgPool;
        use tokio::net::TcpStream;

        use super::*;

        const RESOLVED: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));

        struct Private;

        #[tonic::async_trait]
        impl Resolve for Private {
            async fn resolve(&self, _: &str) -> io::Result<Vec<IpAddr>> {
                Ok(vec![RESOLVED])
            }
        }

        #[derive(Clone, Default)]
        struct Refusing(Arc<Mutex<Vec<SocketAddr>>>);

        #[tonic::async_trait]
        impl Dial for Refusing {
            async fn dial(&self, addr: SocketAddr) -> io::Result<TcpStream> {
                self.0.lock().unwrap().push(addr);
                Err(io::ErrorKind::ConnectionRefused.into())
            }
        }

        #[sqlx::test]
        async fn the_production_fetcher_reads_the_release_host_grant(pool: PgPool) {
            Store::new(pool.clone()).migrate().await.unwrap();
            sqlx::query(
                "INSERT INTO git_hosts (host, kind, allow_private, approved_ips) \
                 VALUES ('forge.example', 'forgejo', true, ARRAY['10.0.0.5'::inet])",
            )
            .execute(&pool)
            .await
            .unwrap();
            let dials = Refusing::default();
            let transport = PinnedHttps::new(Private, dials.clone(), tls_config().unwrap());
            let fetcher = release_fetcher(&feed_source(), Arc::new(transport), pool);
            assert_eq!(
                fetcher
                    .fetch("/acme/fleet/releases/download/latest/manifest.json", 1024)
                    .await,
                Err(ReleaseRefusal::Unavailable)
            );
            assert_eq!(
                *dials.0.lock().unwrap(),
                vec![SocketAddr::new(RESOLVED, 443)]
            );
        }
    }

    #[tokio::test]
    async fn the_feed_poller_starts_only_when_the_repo_is_set() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let built = Arc::new(AtomicUsize::new(0));
        let (stop_tx, stop_rx) = watch::channel(false);
        let make = |built: &Arc<AtomicUsize>, calls: &Arc<AtomicUsize>| {
            let (built, calls) = (Arc::clone(built), Arc::clone(calls));
            move |_: &UpdateSource| -> Result<Arc<dyn FeedSource>, BoxError> {
                built.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(Counting(calls)))
            }
        };
        let none = spawn_update_feed(
            None,
            Duration::from_secs(60),
            stop_rx.clone(),
            make(&built, &calls),
        )
        .unwrap();
        assert!(none.is_none());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(built.load(Ordering::SeqCst), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let repo = feed_source();
        let (cache, task) = spawn_update_feed(
            Some(&repo),
            Duration::from_secs(60),
            stop_rx,
            make(&built, &calls),
        )
        .unwrap()
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while cache.current().is_none() {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(built.load(Ordering::SeqCst), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        stop_tx.send_replace(true);
        tokio::time::timeout(Duration::from_secs(30), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_source_that_cannot_be_built_fails_startup() {
        let (_stop_tx, stop_rx) = watch::channel(false);
        let repo = feed_source();
        let err = spawn_update_feed(Some(&repo), Duration::from_secs(60), stop_rx, |_| {
            Err("no tls".into())
        })
        .map(|_| ())
        .unwrap_err();
        assert_eq!(err.to_string(), "no tls");
    }

    #[sqlx::test]
    async fn the_configured_store_carries_the_model_allowlist(pool: sqlx::PgPool) {
        let set = configured_store(pool.clone(), &config(Some("claude-opus-4-1")));
        assert_eq!(
            set.model_allowlist().map(|l| l.entries().to_vec()),
            Some(vec!["claude-opus-4-1".to_owned()])
        );
        assert_eq!(
            configured_store(pool, &config(None)).model_allowlist(),
            None
        );
    }

    mod repo_wiring {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use fleet_core::credential::{CredentialKind, CredentialShape, Secret};
        use fleet_proto::v1::AddRepoRequest;
        use fleet_server::cred::https::{FetchError, ForgeGet, ForgeReply};
        use fleet_server::cred::seal::FileSealer;
        use sqlx::PgPool;

        use super::*;

        const TOKEN: &str = "0123456789abcdef0123456789abcdef01234567";
        const HOST: &str = "git.example.org";

        static FILES: AtomicUsize = AtomicUsize::new(0);

        struct Upstream {
            seen: Mutex<Vec<(String, String, String)>>,
        }

        #[tonic::async_trait]
        impl ForgeTransport for Upstream {
            async fn get(&self, request: &ForgeGet<'_>) -> Result<ForgeReply, FetchError> {
                let auth = request.authorization.map_or_else(String::new, |value| {
                    String::from_utf8_lossy(value.as_bytes()).into_owned()
                });
                self.seen.lock().unwrap().push((
                    request.host.to_owned(),
                    request.path.to_owned(),
                    auth,
                ));
                Ok(ForgeReply {
                    status: hyper::StatusCode::OK,
                    body: br#"{"permissions":{"push":true}}"#.to_vec(),
                    location: None,
                })
            }
        }

        struct World {
            pool: PgPool,
            service: RepoService,
            store: CredentialStore,
            upstream: Arc<Upstream>,
            user: i64,
        }

        async fn world(pool: PgPool) -> World {
            Store::new(pool.clone()).migrate().await.unwrap();
            let path = std::env::temp_dir().join(format!(
                "fleet-main-wiring-{}-{}.keys",
                std::process::id(),
                FILES.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&path, format!("k1:{}\n", "ab".repeat(32))).unwrap();
            let sealer = FileSealer::load(&path);
            std::fs::remove_file(&path).unwrap();
            let store = CredentialStore::new(pool.clone(), Arc::new(sealer.unwrap()));
            let upstream = Arc::new(Upstream {
                seen: Mutex::new(Vec::new()),
            });
            let service = repo_service(&pool, &store, upstream.clone());
            let user: i64 = sqlx::query_scalar("SELECT bootstrap_user_id()")
                .fetch_one(&pool)
                .await
                .unwrap();
            World {
                pool,
                service,
                store,
                upstream,
                user,
            }
        }

        async fn add(w: &World, repo: &str) -> Result<fleet_proto::v1::RepoInfo, tonic::Status> {
            w.service
                .add(
                    w.user,
                    &AddRepoRequest {
                        repo: repo.to_owned(),
                    },
                )
                .await
        }

        #[sqlx::test]
        async fn a_forgejo_row_and_pat_verify_through_the_production_wiring(pool: PgPool) {
            let w = world(pool).await;
            sqlx::query("INSERT INTO git_hosts (host, kind) VALUES ($1, 'forgejo')")
                .bind(HOST)
                .execute(&w.pool)
                .await
                .unwrap();
            w.store
                .put_for_host(
                    w.user,
                    HOST,
                    CredentialKind::ForgejoPat,
                    CredentialShape::StaticSecret,
                    Secret::new(TOKEN.to_owned()),
                    None,
                    None,
                )
                .await
                .unwrap();
            let info = add(&w, "git.example.org/Octo/Hello").await.unwrap();
            assert_eq!(info.forge_kind, "forgejo");
            assert_eq!(info.path, "octo/hello");
            assert_eq!(info.push, Some(true));
            let seen = w.upstream.seen.lock().unwrap().clone();
            assert_eq!(
                seen,
                vec![(
                    HOST.to_owned(),
                    "/api/v1/repos/octo/hello".to_owned(),
                    format!("token {TOKEN}")
                )]
            );
            let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM user_repos WHERE host = $1")
                .bind(HOST)
                .fetch_one(&w.pool)
                .await
                .unwrap();
            assert_eq!(rows, 1);
        }

        #[sqlx::test]
        async fn a_host_without_a_row_is_refused_before_any_request(pool: PgPool) {
            let w = world(pool).await;
            let err = add(&w, "git.unlisted.org/o/r").await.unwrap_err();
            assert_eq!(
                err.message(),
                fleet_proto::PRECONDITION_REPO_NOT_ALLOWED_HOST
            );
            assert_eq!(w.upstream.seen.lock().unwrap().len(), 0);
            let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM user_repos")
                .fetch_one(&w.pool)
                .await
                .unwrap();
            assert_eq!(rows, 0);
        }
    }

    const IMAGE: &str = "registry.example.org/fleet/box@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn boxes_config() -> Config {
        let mut config = config(None);
        config.boxes = Some(
            fleet_server::boxes::BoxesConfig::new(fleet_server::boxes::BoxesSettings::defaults(
                IMAGE,
            ))
            .unwrap(),
        );
        config
    }

    fn lazy_pool() -> sqlx::PgPool {
        sqlx::PgPool::connect_lazy("postgres://127.0.0.1:1/db").unwrap()
    }

    fn mock_client() -> kube::Client {
        use axum::http::{Request, Response};
        use kube::client::Body;
        let (service, _handle) = tower_test::mock::pair::<Request<Body>, Response<Body>>();
        kube::Client::new(service, "fleet-boxes")
    }

    #[tokio::test]
    async fn boxes_off_builds_nothing_and_never_asks_for_a_client() {
        let (_stop_tx, stop_rx) = watch::channel(false);
        let built = managed_boxes(&config(None), &lazy_pool(), stop_rx, async {
            Err::<kube::Client, _>("unreachable")
        })
        .await
        .unwrap();
        assert!(built.control.is_none() && built.reconciler.is_none());
    }

    #[tokio::test]
    async fn boxes_on_without_a_cluster_client_refuses_start_with_a_fixed_message() {
        let (_stop_tx, stop_rx) = watch::channel(false);
        let err = managed_boxes(&boxes_config(), &lazy_pool(), stop_rx, async {
            Err::<kube::Client, _>("kubeconfig at /secret/path is unreadable")
        })
        .await
        .err()
        .unwrap();
        assert_eq!(err.to_string(), BOXES_CLIENT_FAILED);
    }

    #[tokio::test]
    async fn boxes_on_starts_a_reconciler_that_ends_on_the_stop_flag() {
        let (stop_tx, stop_rx) = watch::channel(true);
        let built = managed_boxes(&boxes_config(), &lazy_pool(), stop_rx, async {
            Ok::<_, std::convert::Infallible>(mock_client())
        })
        .await
        .unwrap();
        assert!(built.control.is_some());
        let task = built.reconciler.unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        drop(stop_tx);
    }
}
