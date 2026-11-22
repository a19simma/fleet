//! Integration tests for fleetd, built as one binary.

mod agent_config;
mod agent_path;
mod agent_probe;
mod ask;
mod bg_command;
#[path = "common/bounded.rs"]
mod bounded;
mod cred;
mod daemon_jobs;
mod e2e_jobs;
mod enrol;
mod env_delivery;
mod env_launcher;
mod env_probe_script;
mod env_setup;
mod envd;
mod finish;
mod forwarder;
mod heartbeat;
mod hook;
mod ingest;
mod judge;
mod kimi;
mod layers;
#[path = "common/logs.rs"]
mod logs;
#[path = "common/minisign.rs"]
mod minisign;
mod mirror_owner;
mod otel;
mod otel_parse;
mod own_box;
mod peek;
mod poller;
mod profile_golden;
#[path = "common/reader.rs"]
mod reader;
mod runners;
mod shell_timing;
mod stuck;
mod telemetry;
mod tls;
mod tool_installer;
mod tool_preflight;
mod toolhook;
mod tools;
mod tools_seed;
mod update;
mod update_archive;
mod update_drain;
mod update_drive;
mod update_fetch;
mod update_guard;
mod update_guard_process;
mod update_restart;
mod update_stage;
mod update_swap;
mod update_trust;
mod wire_timing;
mod wired_services;
mod workspace;
mod workspace_guards;
