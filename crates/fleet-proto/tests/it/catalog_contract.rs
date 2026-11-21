//! The catalog contract: kind values, the shared content limit and the migration that backs it.

use fleet_core::catalog::{CatalogItem as CoreItem, CatalogKind as CoreKind};
use fleet_proto::v1::{CatalogItem, CatalogKind, GetProfileBlobReply};
use fleet_proto::{
    MAX_BLOB_CATALOG_BYTES, MAX_BLOB_CATALOG_ITEMS, MAX_CATALOG_CONTENT_BYTES, blob_catalog_within,
    validate_blob_catalog,
};
use prost::Message;

const MIGRATION: &str = include_str!("../../../fleet-server/migrations/0024_catalog_items.sql");
const PROTO: &str = include_str!("../../proto/fleet/v1/fleet.proto");

const CORE_KINDS: [CoreKind; 4] = [
    CoreKind::Skill,
    CoreKind::Subagent,
    CoreKind::Tool,
    CoreKind::Context,
];

#[test]
fn kind_values_are_pinned() {
    assert_eq!(CatalogKind::Unspecified as i32, 0);
    assert_eq!(CatalogKind::Skill as i32, 1);
    assert_eq!(CatalogKind::Subagent as i32, 2);
    assert_eq!(CatalogKind::Tool as i32, 3);
    assert_eq!(CatalogKind::Context as i32, 4);
}

#[test]
fn wire_kind_names_match_the_core_kinds() {
    let wire = [
        CatalogKind::Skill,
        CatalogKind::Subagent,
        CatalogKind::Tool,
        CatalogKind::Context,
    ];
    for (wire, core) in wire.into_iter().zip(CORE_KINDS) {
        let suffix = core.as_str().to_ascii_uppercase();
        assert_eq!(wire.as_str_name(), format!("CATALOG_KIND_{suffix}"));
    }
}

#[test]
fn the_migration_kind_check_lists_exactly_the_core_kinds() {
    let list = MIGRATION
        .split("kind IN (")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .unwrap_or_default();
    let listed: Vec<&str> = list
        .split(',')
        .map(|part| part.trim().trim_matches('\''))
        .collect();
    let expected: Vec<&str> = CORE_KINDS.iter().map(|kind| kind.as_str()).collect();
    assert_eq!(listed, expected);
}

#[test]
fn the_migration_content_limit_equals_the_shared_const() {
    let literal: usize = MIGRATION
        .split("octet_length(content) BETWEEN 1 AND ")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .and_then(|digits| digits.trim().parse().ok())
        .unwrap_or_default();
    assert_eq!(literal, MAX_CATALOG_CONTENT_BYTES);
}

#[test]
fn the_shared_limit_is_the_core_limit() {
    assert_eq!(
        MAX_CATALOG_CONTENT_BYTES,
        fleet_core::catalog::MAX_BODY_BYTES
    );
    let at = "a".repeat(MAX_CATALOG_CONTENT_BYTES);
    assert!(CoreItem::new(CoreKind::Skill, "s", "s", &at).is_ok());
    assert!(CoreItem::new(CoreKind::Skill, "s", "s", &format!("{at}a")).is_err());
}

#[test]
fn an_item_round_trips() {
    let item = CatalogItem {
        id: "skill-a".to_owned(),
        kind: CatalogKind::Skill as i32,
        name: "skill-a".to_owned(),
        content: "body".to_owned(),
        digest: vec![7; 32],
        admin_enabled: true,
    };
    let decoded = CatalogItem::decode(item.encode_to_vec().as_slice()).unwrap_or_default();
    assert_eq!(decoded, item);
}

#[test]
fn the_proto_has_no_catalog_services() {
    for gone in [
        "service FleetCatalog {",
        "service FleetCatalogAdmin {",
        "ListCatalog",
        "UpsertCatalogItem",
        "SetCatalogItemEnabled",
    ] {
        assert!(!PROTO.contains(gone), "{gone}");
    }
}

#[test]
fn the_migration_pins_uniqueness_and_default_off() {
    assert!(MIGRATION.contains("UNIQUE (kind, name)"));
    assert!(MIGRATION.contains("admin_enabled boolean NOT NULL DEFAULT false"));
}

fn item_with(content: &str) -> CatalogItem {
    CatalogItem {
        id: "s".to_owned(),
        kind: CatalogKind::Skill as i32,
        name: "s".to_owned(),
        content: content.to_owned(),
        digest: Vec::new(),
        admin_enabled: true,
    }
}

#[test]
fn the_blob_reply_catalog_is_field_three_on_the_wire() {
    let reply = GetProfileBlobReply {
        profile: None,
        content: Vec::new(),
        catalog: vec![item_with("b")],
    };
    let inner = item_with("b").encode_to_vec();
    let mut expected = vec![0x1a, u8::try_from(inner.len()).unwrap_or(0)];
    expected.extend_from_slice(&inner);
    assert_eq!(reply.encode_to_vec(), expected);
    let decoded = GetProfileBlobReply::decode(expected.as_slice()).unwrap_or_default();
    assert_eq!(decoded, reply);
    assert!(PROTO.contains("repeated CatalogItem catalog = 3;"));
}

#[test]
fn the_blob_catalog_caps_are_pinned() {
    assert_eq!(MAX_BLOB_CATALOG_ITEMS, 256);
    assert_eq!(MAX_BLOB_CATALOG_BYTES, 4 * 1024 * 1024);
}

#[test]
fn the_blob_catalog_item_cap_is_exact() {
    let items: Vec<CatalogItem> = (0..4).map(|_| item_with("a")).collect();
    assert!(blob_catalog_within(&items, 4, 100));
    assert!(!blob_catalog_within(&items, 3, 100));
    assert!(blob_catalog_within(&[], 0, 0));
    let full: Vec<CatalogItem> = (0..MAX_BLOB_CATALOG_ITEMS)
        .map(|_| item_with("a"))
        .collect();
    assert!(validate_blob_catalog(&full));
    let mut over = full;
    over.push(item_with("a"));
    assert!(!validate_blob_catalog(&over));
}

#[test]
fn the_blob_catalog_byte_cap_is_exact() {
    let items = vec![item_with("abc"), item_with("de")];
    assert!(blob_catalog_within(&items, 2, 5));
    assert!(!blob_catalog_within(&items, 2, 4));
    let big = "a".repeat(MAX_CATALOG_CONTENT_BYTES);
    let fit = MAX_BLOB_CATALOG_BYTES / MAX_CATALOG_CONTENT_BYTES;
    let at: Vec<CatalogItem> = (0..fit).map(|_| item_with(&big)).collect();
    assert!(validate_blob_catalog(&at));
    let mut over = at;
    over.push(item_with("a"));
    assert!(!validate_blob_catalog(&over));
}
