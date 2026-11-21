//! Caps that fleet-proto, the server and the CLI each declare must agree.

use fleet_core::layer::MAX_LAYER_TEXT_BYTES;
use fleet_proto::{MAX_BATCH_JOBS, MAX_LAYER_REPLY_BYTES, MAX_PULL_PROFILES, PULL_PAGE};

const CLI_ALL: &str = include_str!("../../../fleet-cli/src/profile_sync/all.rs");
const CLI_BATCH: &str = include_str!("../../../fleet-cli/src/profile_sync/batch.rs");
const SERVER_BATCHES: &str = include_str!("../../../fleet-server/src/batches.rs");

fn value(source: &str, name: &str) -> Option<u64> {
    let line = source
        .lines()
        .find(|l| l.contains(&format!("const {name}:")))?;
    let expr = line.split_once('=')?.1.trim().trim_end_matches(';');
    expr.split('*')
        .map(|f| f.trim().replace('_', "").parse::<u64>().ok())
        .try_fold(1_u64, |acc, f| f.map(|f| acc * f))
}

#[test]
fn the_batch_cap_is_the_same_on_the_wire_the_server_and_the_cli() {
    let want = Some(MAX_BATCH_JOBS as u64);
    assert_eq!(value(SERVER_BATCHES, "MAX_BATCH_PROFILES"), want);
    assert_eq!(value(CLI_BATCH, "MAX_BATCH_JOBS"), want);
}

#[test]
fn the_layer_reply_cap_is_the_core_text_cap_plus_framing() {
    assert_eq!(MAX_LAYER_REPLY_BYTES, MAX_LAYER_TEXT_BYTES + 1024);
}

#[test]
fn the_pull_page_and_page_bound_match_the_cli() {
    let page = value(CLI_ALL, "PULL_PAGE");
    assert_eq!(page, Some(u64::from(PULL_PAGE)));
    let pages = value(CLI_ALL, "MAX_PULL_PAGES");
    assert_eq!(
        pages.zip(page).map(|(a, b)| a * b),
        Some(MAX_PULL_PROFILES as u64)
    );
}
