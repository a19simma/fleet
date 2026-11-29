//! fleetd: the per-box Fleet daemon.
//!
//! Hooks and local tools post events. fleetd normalizes and redacts them, then commits
//! each to a SQLite queue before it answers.
//!
//! While `FLEET_SERVER_URL` and `FLEET_TOKEN` are set, the daemon also runs jobs: [`poller`]
//! claims them, [`workspace`] prepares git worktrees, and [`runner`] runs the agent as a child
//! process, then pushes the branch and opens the pull request. Each run also reports tool events
//! and a summary parsed from the agent's output ([`telemetry`]). The push's `GIT_ASKPASS` is
//! `fleetd askpass` ([`askpass`]).

pub mod agent;
pub mod agent_config;
pub mod agent_exec;
mod app;
pub mod ask;
pub mod ask_cli;
pub mod ask_mcp;
mod ask_text;
pub mod askpass;
pub mod auth_signal;
pub mod backoff;
pub mod bg_command;
pub mod box_backup;
pub mod box_log;
pub mod broker;
pub mod checkpoint;
mod config;
pub mod connect_proxy;
pub mod cred;
mod dump;
pub mod enrol;
pub mod enrol_config;
pub mod enrol_store;
pub mod env_launcher;
pub mod env_setup;
pub mod envd;
mod error;
pub mod events;
pub mod facts;
mod feed;
pub mod fetch;
pub mod fetch_policy;
pub mod fetch_service;
pub mod floor;
pub mod forge;
pub mod forwarder;
mod group;
pub mod heartbeat;
mod hook;
pub mod http1;
pub mod jobenv;
mod jobs;
pub mod jobsock;
pub mod layers;
pub mod limit;
pub mod login;
pub mod login_refresh;
pub mod login_status;
pub mod managed_settings;
pub mod netguard;
pub mod otel;
pub mod otel_parse;
pub mod own_enrol;
pub mod phase;
pub mod poller;
mod proc;
pub mod profile_apply;
pub mod publish;
pub mod refresher;
pub mod resume;
pub mod revoke;
pub mod runner;
mod runtime;
pub mod shell;
pub mod shell_timing;
mod store;
pub mod stuck;
mod system;
pub mod systemd;
pub mod telemetry;
pub mod token;
pub mod toolhook;
pub mod tools;
pub mod transport;
pub mod update;
pub mod workspace;

pub use app::{AppState, hook_router, hook_socket_router, socket_router};
pub use config::{
    AgentLauncher, CLAUDE_BIN_NOT_ABSOLUTE, Config, DEFAULT_CONFIG_PATH, DEFAULT_SECRETS_PATH,
    LoginConfig, SecretsFile,
};
pub use dump::dump;
pub use enrol_config::{ManagedConfig, OwnBoxConfig};
pub use error::Error;
pub use events::{Enqueued, Limits, OVERFLOW_KIND, QueuedEvent};
pub use hook::{forward_hook, run_hook};
#[doc(hidden)]
pub use jobs::{BrokerWiring, DaemonRunner, DynBroker, JobServices, job_services_with};
pub use runtime::{Signals, bind_hook_socket, bind_socket, run, run_with_env, run_with_shell};
pub use store::Store;
pub use system::{fresh_id, now_ms, read_identity};
pub use toolhook::{HookHub, ToolReport};
