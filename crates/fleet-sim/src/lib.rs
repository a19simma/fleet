//! Box simulation harness (ADR-0127): the real `fleet-server`, the real box image in docker with a
//! fake `claude`, a set-up user, jobs and a local git server, driven through the real `fleet` CLI.
//!
//! This file fixes the interface only. Lane C implements it, lane D (parity) and lane E (journeys)
//! code against it. Every method is a signature with a contract in its doc comment.

#![expect(
    clippy::missing_errors_doc,
    reason = "every method fails with SimError; the variants are documented once on the type"
)]

use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

/// Failure of a harness step.
#[derive(Debug)]
pub enum SimError {
    /// Docker is missing or refused a call. Carries the command and its stderr.
    Docker(String),
    /// A prerequisite is absent, such as the image tag, the `fleet` binary or the Postgres URL.
    Missing(String),
    /// A wait ran past its outer timeout.
    Timeout(String),
    /// The server, CLI or box answered in a way the step did not expect.
    Unexpected(String),
}

/// Inputs of [`Rig::start`].
#[derive(Debug, Clone)]
pub struct RigConfig {
    /// Local tag of the box image with the fake-claude overlay.
    pub image: String,
    /// Path of the built `fleet` CLI, normally `target/debug/fleet`.
    pub fleet_bin: PathBuf,
    /// Postgres 17 URL for the in-process server.
    pub database_url: String,
    /// Outer bound for box boot and every wait.
    pub timeout: Duration,
}

/// A user created through `fleet_server::cred::admin`, with an API token.
#[derive(Debug, Clone)]
pub struct SimUser {
    /// User name.
    pub name: String,
    /// Value of `FLEET_CLIENT_TOKEN` for the CLI. Never logged.
    pub client_token: String,
}

/// Output of one CLI run.
#[derive(Debug, Clone)]
pub struct CliOutput {
    /// Exit code, or `None` when killed by a signal.
    pub code: Option<i32>,
    /// Captured terminal output, with ANSI sequences stripped.
    pub text: String,
}

/// Output of one command run inside the box.
#[derive(Debug, Clone)]
pub struct ExecOutput {
    /// Exit code of the command.
    pub code: i32,
    /// Standard output.
    pub stdout: String,
    /// Standard error.
    pub stderr: String,
}

/// Identity of the simulated box container.
#[derive(Debug, Clone)]
pub struct BoxHandle {
    /// Container name, equal to the pod name `spec::pod()` produced.
    pub container: String,
    /// Box name as the server knows it.
    pub box_name: String,
}

/// The local git server: a bare repo served over smart HTTP by `git http-backend`.
#[derive(Debug, Clone)]
pub struct GitServerInfo {
    /// Clone URL a job passes as `--repo`, reachable from inside the box.
    pub clone_url: String,
    /// Directory of the bare repo on the host, for the test to inspect pushed branches.
    pub bare_dir: PathBuf,
}

/// The git server half of the rig.
pub trait GitServer {
    /// Connection facts of the running server.
    fn info(&self) -> &GitServerInfo;

    /// Branch names present in the bare repo.
    fn branches(&self) -> Result<Vec<String>, SimError>;

    /// Commit a file on the default branch of the bare repo, so a job has something to clone.
    fn seed(&self, path: &str, contents: &str) -> Result<(), SimError>;
}

/// The `fleet` CLI as a subprocess under a PTY.
pub trait Cli {
    /// Run `fleet <args>` as `user`, with `FLEET_SERVER_URL` and `FLEET_CLIENT_TOKEN` set, and
    /// wait for exit within the rig timeout.
    fn run(
        &self,
        user: &SimUser,
        args: &[&str],
    ) -> impl Future<Output = Result<CliOutput, SimError>> + Send;

    /// Run an interactive `fleet` command: write each `(expect, send)` pair in order, waiting for
    /// `expect` in the output before sending `send`. Used for `fleet exec` and the login prompts.
    fn run_script(
        &self,
        user: &SimUser,
        args: &[&str],
        script: &[(&str, &str)],
    ) -> impl Future<Output = Result<CliOutput, SimError>> + Send;
}

/// The simulated box platform. Implements `fleet_server::boxes::BoxPlatform` over docker.
///
/// `create_pod` calls `spec::pod(spec, config)` and translates every `Container` and `Volume`
/// field exhaustively, failing on a field it does not know. See ADR-0127.
pub trait DockerPlatform {
    /// Number of containers the platform created and has not removed. Journey step 9 asserts it
    /// does not change on a re-run of `fleet box setup`.
    fn container_count(&self) -> impl Future<Output = Result<usize, SimError>> + Send;

    /// The `docker inspect` JSON text of a box container, for the parity test.
    fn inspect(&self, handle: &BoxHandle) -> impl Future<Output = Result<String, SimError>> + Send;

    /// Run a command inside the box as `user`, through `docker exec`.
    fn exec(
        &self,
        handle: &BoxHandle,
        user: &str,
        argv: &[&str],
    ) -> impl Future<Output = Result<ExecOutput, SimError>> + Send;
}

/// The whole rig: server, platform, a set-up user, the git server and the CLI.
///
/// One `Rig` boots the box once and tests share it. Process-spawning tests use their own binary.
pub trait Rig {
    /// The docker platform type of this rig.
    type Platform: DockerPlatform;
    /// The git server type of this rig.
    type Git: GitServer;
    /// The CLI type of this rig.
    type Cli: Cli;

    /// Start the in-process server on `config.database_url` with the Box shell on, the test
    /// enrol JWKS and listeners on `0.0.0.0`, and start the git server. Does not create a box.
    fn start(config: RigConfig) -> impl Future<Output = Result<Self, SimError>> + Send
    where
        Self: Sized;

    /// Create a user named `name` with an API token. Idempotent per name within one rig.
    fn user(&self, name: &str) -> impl Future<Output = Result<SimUser, SimError>> + Send;

    /// Set the box up for `user` by running `fleet box setup` through [`Cli`], then wait for
    /// fleetd in the container to enrol and report ready.
    fn box_setup(&self, user: &SimUser)
    -> impl Future<Output = Result<BoxHandle, SimError>> + Send;

    /// Run `box-facts.sh` in the box and return its JSON, shaped by `deploy/sim/box-facts.schema.json`.
    fn facts(&self, handle: &BoxHandle) -> impl Future<Output = Result<String, SimError>> + Send;

    /// The docker platform.
    fn platform(&self) -> &Self::Platform;

    /// The local git server.
    fn git(&self) -> &Self::Git;

    /// The CLI runner.
    fn cli(&self) -> &Self::Cli;

    /// Stop the box container, the git server and the in-process server.
    fn shutdown(self) -> impl Future<Output = Result<(), SimError>> + Send
    where
        Self: Sized;
}
