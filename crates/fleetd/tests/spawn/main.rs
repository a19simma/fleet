//! Integration tests for fleetd that spawn child processes, built as one binary.

mod askpass_process;
#[path = "../it/common/bounded.rs"]
mod bounded;
mod hook_process;
mod journey_box_setup;
mod login_check_process;
mod login_probe_process;
#[path = "../it/common/logs.rs"]
mod logs;
#[path = "../it/common/reader.rs"]
mod reader;
mod runner;
mod shell_process;
mod systemd_launcher;
mod tool_install_exec;
