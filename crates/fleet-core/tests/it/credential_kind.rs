//! The credential kind table: wire names, agent and forge classes, and the host each kind needs.

use fleet_core::credential::{CredentialKind as K, CredentialShape, GITHUB_HOST};
use fleet_core::host::HostKind;

struct Row {
    kind: K,
    wire: &'static str,
    agent: bool,
    forge: bool,
    host: HostKind,
    needs_host: bool,
}

const fn row(kind: K, wire: &'static str, agent: bool, forge: bool, forgejo: bool) -> Row {
    Row {
        kind,
        wire,
        agent,
        forge,
        host: if forgejo {
            HostKind::Forgejo
        } else {
            HostKind::Github
        },
        needs_host: forgejo,
    }
}

const TABLE: [Row; 8] = [
    row(K::AnthropicApiKey, "anthropic_api_key", true, false, false),
    row(
        K::ClaudeSubscriptionToken,
        "claude_subscription_token",
        true,
        false,
        false,
    ),
    row(K::GithubPat, "github_pat", false, true, false),
    row(K::GithubApp, "github_app", false, true, false),
    row(K::ForgejoPat, "forgejo_pat", false, false, true),
    row(
        K::KimiMembershipKey,
        "kimi_membership_key",
        true,
        false,
        false,
    ),
    row(K::KimiPlatformKey, "kimi_platform_key", true, false, false),
    row(K::CodexApiKey, "codex_api_key", true, false, false),
];

#[test]
fn every_kind_has_one_row_in_declaration_order() {
    assert_eq!(K::ALL.len(), TABLE.len());
    for (kind, row) in K::ALL.into_iter().zip(&TABLE) {
        assert_eq!(kind, row.kind);
        assert_eq!(kind.wire_name(), row.wire, "{}", row.wire);
        assert_eq!(K::from_wire_name(row.wire), Some(kind), "{}", row.wire);
        assert_eq!(kind.is_agent(), row.agent, "{}", row.wire);
        assert_eq!(kind.is_forge(), row.forge, "{}", row.wire);
        assert_eq!(kind.host_kind(), row.host, "{}", row.wire);
        assert_eq!(kind.needs_host(), row.needs_host, "{}", row.wire);
    }
    assert_eq!(GITHUB_HOST, "github.com");
}

#[test]
fn unknown_wire_names_do_not_parse() {
    for name in ["", "nope", "github_installation_token", "GITHUB_PAT"] {
        assert_eq!(K::from_wire_name(name), None, "{name:?}");
    }
    assert_eq!(
        CredentialShape::RefreshingFile.wire_name(),
        "refreshing_file"
    );
    assert_eq!(CredentialShape::StaticSecret.wire_name(), "static_secret");
}
