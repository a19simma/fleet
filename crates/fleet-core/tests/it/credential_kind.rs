//! The credential kind table: wire names, forge classes, and the host each kind needs.

use fleet_core::credential::{CredentialKind as K, CredentialShape, GITHUB_HOST};
use fleet_core::host::HostKind;

struct Row {
    kind: K,
    wire: &'static str,
    forge: bool,
    host: HostKind,
    needs_host: bool,
}

const fn row(kind: K, wire: &'static str, forge: bool, forgejo: bool) -> Row {
    Row {
        kind,
        wire,
        forge,
        host: if forgejo {
            HostKind::Forgejo
        } else {
            HostKind::Github
        },
        needs_host: forgejo,
    }
}

const TABLE: [Row; 3] = [
    row(K::GithubPat, "github_pat", true, false),
    row(K::GithubApp, "github_app", true, false),
    row(K::ForgejoPat, "forgejo_pat", false, true),
];

#[test]
fn every_kind_has_one_row_in_declaration_order() {
    assert_eq!(K::ALL.len(), TABLE.len());
    for (kind, row) in K::ALL.into_iter().zip(&TABLE) {
        assert_eq!(kind, row.kind);
        assert_eq!(kind.wire_name(), row.wire, "{}", row.wire);
        assert_eq!(K::from_wire_name(row.wire), Some(kind), "{}", row.wire);
        assert_eq!(kind.is_forge(), row.forge, "{}", row.wire);
        assert_eq!(kind.host_kind(), row.host, "{}", row.wire);
        assert_eq!(kind.needs_host(), row.needs_host, "{}", row.wire);
    }
    assert_eq!(GITHUB_HOST, "github.com");
}

#[test]
fn removed_agent_kinds_and_unknown_names_do_not_parse() {
    for name in [
        "",
        "nope",
        "github_installation_token",
        "GITHUB_PAT",
        "anthropic_api_key",
        "claude_subscription_token",
        "kimi_membership_key",
        "kimi_platform_key",
        "codex_api_key",
    ] {
        assert_eq!(K::from_wire_name(name), None, "{name:?}");
    }
    assert_eq!(
        CredentialShape::RefreshingFile.wire_name(),
        "refreshing_file"
    );
    assert_eq!(CredentialShape::StaticSecret.wire_name(), "static_secret");
}
