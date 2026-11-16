//! Tests for `fleet_core::profile::pull`: the shared Profile pull of ADR-0079.

use std::error::Error;
use std::future::Future;
use std::io::{self, Cursor, Read};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use fleet_core::catalog::{CatalogItem, CatalogKind};
use fleet_core::profile::local_path::LocalPathRefusal;
use fleet_core::profile::pull::{
    Fetched, MAX_BLOB_CATALOG_BYTES, MAX_BLOB_CATALOG_ITEMS, MAX_PROFILE_JSON_BYTES, ProfilePin,
    ProfileSource, PullError, Pulled, SnapshotItem, SnapshotPolicy, SourceError, pull,
    verify_snapshot,
};
use fleet_core::{
    ContextFile, PROFILE_HASH_DOMAIN, PROFILE_HASH_DOMAIN_V2, PROFILE_HASH_DOMAIN_V3,
    PROFILE_HASH_DOMAIN_V4, Profile, ProfileInvalid, PromptText, Skill, Subagent,
};
use sha2::{Digest, Sha256};

type TestResult = Result<(), Box<dyn Error>>;

#[derive(Clone)]
enum Reply {
    Ok {
        pin: ProfilePin,
        bytes: Vec<u8>,
        snapshot: Vec<SnapshotItem>,
    },
    NotFound,
    PermissionDenied,
    Unavailable,
    Oversize {
        pin: ProfilePin,
        len: usize,
    },
    Truncated {
        pin: ProfilePin,
        bytes: Vec<u8>,
    },
    BrokenBody {
        pin: ProfilePin,
    },
}

struct FakeSource {
    reply: Reply,
    consumed: Arc<AtomicUsize>,
}

enum FakeBody {
    Bytes(Cursor<Vec<u8>>, Arc<AtomicUsize>),
    Broken,
}

impl Read for FakeBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Bytes(cursor, consumed) => {
                let n = cursor.read(buf)?;
                consumed.fetch_add(n, Ordering::SeqCst);
                Ok(n)
            }
            Self::Broken => Err(io::Error::other("reset")),
        }
    }
}

impl FakeSource {
    fn new(reply: Reply) -> Self {
        Self {
            reply,
            consumed: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn answer(&self) -> Result<Fetched<FakeBody>, SourceError> {
        let body = |bytes: Vec<u8>| FakeBody::Bytes(Cursor::new(bytes), Arc::clone(&self.consumed));
        match self.reply.clone() {
            Reply::Ok {
                pin,
                bytes,
                snapshot,
            } => Ok(Fetched {
                pin,
                body: body(bytes),
                snapshot,
            }),
            Reply::NotFound => Err(SourceError::NotFound),
            Reply::PermissionDenied => Err(SourceError::PermissionDenied),
            Reply::Unavailable => Err(SourceError::Unavailable),
            Reply::Oversize { pin, len } => Ok(Fetched {
                pin,
                body: body(vec![b' '; len]),
                snapshot: Vec::new(),
            }),
            Reply::Truncated { pin, mut bytes } => {
                bytes.truncate(bytes.len() / 2);
                Ok(Fetched {
                    pin,
                    body: body(bytes),
                    snapshot: Vec::new(),
                })
            }
            Reply::BrokenBody { pin } => Ok(Fetched {
                pin,
                body: FakeBody::Broken,
                snapshot: Vec::new(),
            }),
        }
    }
}

impl ProfileSource for FakeSource {
    type Body = FakeBody;

    fn fetch(&self) -> impl Future<Output = Result<Fetched<FakeBody>, SourceError>> + Send {
        std::future::ready(self.answer())
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
    }
}

fn run(
    source: &FakeSource,
    expected: Option<&ProfilePin>,
    policy: SnapshotPolicy,
) -> Result<Pulled, PullError> {
    block_on(pull(source, expected, policy))
}

fn pin_for(profile: &Profile) -> ProfilePin {
    ProfilePin {
        name: "work".to_owned(),
        version: 3,
        hash: profile.hash().to_string(),
    }
}

fn ok_reply(profile: &Profile) -> Reply {
    Reply::Ok {
        pin: pin_for(profile),
        bytes: profile.canonical_json(),
        snapshot: Vec::new(),
    }
}

fn plain() -> Profile {
    Profile {
        claude_md: Some("be brief".to_owned()),
        ..Profile::default()
    }
}

fn refusal(reply: Reply, expected: Option<&ProfilePin>) -> Option<PullError> {
    run(&FakeSource::new(reply), expected, SnapshotPolicy::Refuse).err()
}

#[test]
fn a_not_found_source_is_refused() {
    assert_eq!(refusal(Reply::NotFound, None), Some(PullError::NotFound));
}

#[test]
fn a_permission_denied_source_is_refused() {
    assert_eq!(
        refusal(Reply::PermissionDenied, None),
        Some(PullError::PermissionDenied)
    );
}

#[test]
fn an_unavailable_source_is_refused() {
    assert_eq!(
        refusal(Reply::Unavailable, None),
        Some(PullError::Unavailable)
    );
}

#[test]
fn a_body_read_error_is_refused() {
    let pin = pin_for(&plain());
    assert_eq!(
        refusal(Reply::BrokenBody { pin }, None),
        Some(PullError::Read)
    );
}

#[test]
fn an_oversize_body_is_read_to_cap_plus_one_and_refused() {
    let source = FakeSource::new(Reply::Oversize {
        pin: pin_for(&plain()),
        len: MAX_PROFILE_JSON_BYTES + 4096,
    });
    assert_eq!(
        run(&source, None, SnapshotPolicy::Refuse).err(),
        Some(PullError::TooLarge)
    );
    assert_eq!(
        source.consumed.load(Ordering::SeqCst),
        MAX_PROFILE_JSON_BYTES + 1
    );
}

#[test]
fn a_body_at_the_cap_is_read_whole_and_parsed() {
    let source = FakeSource::new(Reply::Oversize {
        pin: pin_for(&plain()),
        len: MAX_PROFILE_JSON_BYTES,
    });
    assert_eq!(
        run(&source, None, SnapshotPolicy::Refuse).err(),
        Some(PullError::Malformed)
    );
    assert_eq!(
        source.consumed.load(Ordering::SeqCst),
        MAX_PROFILE_JSON_BYTES
    );
}

#[test]
fn a_truncated_body_is_refused_as_malformed() {
    let profile = plain();
    let reply = Reply::Truncated {
        pin: pin_for(&profile),
        bytes: profile.canonical_json(),
    };
    assert_eq!(refusal(reply, None), Some(PullError::Malformed));
}

#[test]
fn a_malformed_reply_ref_hash_is_refused() {
    let profile = plain();
    let mut pin = pin_for(&profile);
    pin.hash = pin.hash.to_uppercase();
    let reply = Reply::Ok {
        pin,
        bytes: profile.canonical_json(),
        snapshot: Vec::new(),
    };
    assert_eq!(refusal(reply, None), Some(PullError::RefHash));
}

#[test]
fn a_malformed_expected_hash_is_refused() {
    let profile = plain();
    let mut expected = pin_for(&profile);
    expected.hash.push('0');
    assert_eq!(
        refusal(ok_reply(&profile), Some(&expected)),
        Some(PullError::RefHash)
    );
}

#[test]
fn non_canonical_bytes_are_refused() -> TestResult {
    let profile = plain();
    let value: serde_json::Value = serde_json::from_slice(&profile.canonical_json())?;
    let reply = Reply::Ok {
        pin: pin_for(&profile),
        bytes: serde_json::to_vec_pretty(&value)?,
        snapshot: Vec::new(),
    };
    assert_eq!(refusal(reply, None), Some(PullError::NotCanonical));
    Ok(())
}

#[test]
fn a_hash_other_than_the_reply_ref_is_refused() {
    let profile = plain();
    let reply = Reply::Ok {
        pin: pin_for(&Profile::default()),
        bytes: profile.canonical_json(),
        snapshot: Vec::new(),
    };
    assert_eq!(refusal(reply, None), Some(PullError::HashMismatch));
}

#[test]
fn a_hash_other_than_the_expected_pin_is_refused() {
    let profile = plain();
    let mut expected = pin_for(&profile);
    expected.hash = Profile::default().hash().to_string();
    assert_eq!(
        refusal(ok_reply(&profile), Some(&expected)),
        Some(PullError::PinMismatch)
    );
}

#[test]
fn a_name_or_version_other_than_the_expected_pin_is_refused() {
    let profile = plain();
    let mut by_name = pin_for(&profile);
    by_name.name = "other".to_owned();
    let mut by_version = pin_for(&profile);
    by_version.version += 1;
    for expected in [by_name, by_version] {
        assert_eq!(
            refusal(ok_reply(&profile), Some(&expected)),
            Some(PullError::PinMismatch)
        );
    }
}

#[test]
fn a_validator_failure_is_refused() {
    let profile = Profile {
        claude_md: Some("a\u{0}b".to_owned()),
        ..Profile::default()
    };
    assert_eq!(
        refusal(ok_reply(&profile), None),
        Some(PullError::Invalid(ProfileInvalid::NulByte))
    );
}

#[test]
fn skill_names_that_differ_only_in_case_are_refused_by_the_path_guard() {
    let skill = |name: &str| Skill {
        name: name.to_owned(),
        files: vec![ContextFile {
            path: "SKILL.md".to_owned(),
            text: "do it".to_owned(),
        }],
    };
    let profile = Profile {
        skills: vec![skill("Review"), skill("review")],
        ..Profile::default()
    };
    assert_eq!(profile.validate(), Ok(()));
    assert_eq!(
        refusal(ok_reply(&profile), None),
        Some(PullError::Path(LocalPathRefusal::CaseCollision))
    );
}

#[test]
fn a_windows_device_context_path_is_refused_by_the_path_guard() {
    let profile = Profile {
        context_files: vec![ContextFile {
            path: "docs/CON".to_owned(),
            text: "x".to_owned(),
        }],
        ..Profile::default()
    };
    assert_eq!(profile.validate(), Ok(()));
    assert_eq!(
        refusal(ok_reply(&profile), None),
        Some(PullError::Path(LocalPathRefusal::WindowsReserved))
    );
}

#[test]
fn context_paths_that_fold_onto_one_file_are_refused_by_the_path_guard() {
    let ctx = |path: &str| ContextFile {
        path: path.to_owned(),
        text: "x".to_owned(),
    };
    let profile = Profile {
        context_files: vec![ctx("Notes.md"), ctx("notes.md")],
        ..Profile::default()
    };
    assert_eq!(profile.validate(), Ok(()));
    assert_eq!(
        refusal(ok_reply(&profile), None),
        Some(PullError::Path(LocalPathRefusal::CaseCollision))
    );
}

#[test]
fn a_context_path_on_a_subagent_file_is_refused_by_the_path_guard() -> TestResult {
    let profile = Profile {
        context_files: vec![ContextFile {
            path: "agents/Planner.md".to_owned(),
            text: "x".to_owned(),
        }],
        subagents: vec![Subagent::new("planner", "plan things")?],
        ..Profile::default()
    };
    assert_eq!(profile.validate(), Ok(()));
    assert_eq!(
        refusal(ok_reply(&profile), None),
        Some(PullError::Path(LocalPathRefusal::CaseCollision))
    );
    Ok(())
}

fn assert_domain(profile: &Profile, domain: &[u8]) -> TestResult {
    let expected = pin_for(profile);
    let pulled = run(
        &FakeSource::new(ok_reply(profile)),
        Some(&expected),
        SnapshotPolicy::Refuse,
    )?;
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(profile.canonical_json());
    let want: [u8; 32] = hasher.finalize().into();
    assert_eq!(pulled.hash.as_bytes(), &want);
    assert_eq!(&pulled.profile, profile);
    assert_eq!(pulled.pin, expected);
    assert_eq!(pulled.snapshot.len(), 0);
    Ok(())
}

#[test]
fn a_v1_profile_pulls() -> TestResult {
    assert_domain(&plain(), PROFILE_HASH_DOMAIN)
}

#[test]
fn a_v2_profile_with_tools_pulls() -> TestResult {
    let profile = Profile::from_toml("[[tools]]\nname = \"jq\"\nversion = \"1.7.1\"\n")?;
    assert_domain(&profile, PROFILE_HASH_DOMAIN_V2)
}

#[test]
fn a_v3_profile_with_an_authored_prompt_pulls() -> TestResult {
    let profile = Profile {
        authored_prompt: PromptText::new("review the diff")?,
        ..plain()
    };
    assert_domain(&profile, PROFILE_HASH_DOMAIN_V3)
}

#[test]
fn a_v4_profile_with_a_subagent_pulls() -> TestResult {
    let profile = Profile {
        subagents: vec![Subagent::new("reviewer", "be terse")?],
        ..plain()
    };
    assert_domain(&profile, PROFILE_HASH_DOMAIN_V4)
}

fn item(id: &str, name: &str, content: &str) -> SnapshotItem {
    let digest = CatalogItem::new(CatalogKind::Skill, id, name, content)
        .map(|item| item.digest().to_vec())
        .unwrap_or_default();
    SnapshotItem {
        kind: Some(CatalogKind::Skill),
        id: id.to_owned(),
        name: name.to_owned(),
        content: content.to_owned(),
        digest,
        admin_enabled: true,
    }
}

fn skills(count: usize) -> Vec<SnapshotItem> {
    (0..count)
        .map(|n| item(&format!("s{n}"), &format!("n{n}"), "x"))
        .collect()
}

fn with_snapshot(snapshot: Vec<SnapshotItem>, policy: SnapshotPolicy) -> Result<Pulled, PullError> {
    let profile = plain();
    let source = FakeSource::new(Reply::Ok {
        pin: pin_for(&profile),
        bytes: profile.canonical_json(),
        snapshot,
    });
    run(&source, None, policy)
}

#[test]
fn a_snapshot_is_refused_where_none_is_allowed() {
    assert_eq!(
        with_snapshot(skills(1), SnapshotPolicy::Refuse).err(),
        Some(PullError::SnapshotNotAllowed)
    );
}

#[test]
fn a_verified_snapshot_at_the_item_cap_pulls() -> TestResult {
    let pulled = with_snapshot(skills(MAX_BLOB_CATALOG_ITEMS), SnapshotPolicy::Verify)?;
    assert_eq!(pulled.snapshot.len(), MAX_BLOB_CATALOG_ITEMS);
    assert_eq!(pulled.snapshot[0].item().id().as_str(), "s0");
    assert!(pulled.snapshot[0].enabled());
    Ok(())
}

#[test]
fn a_snapshot_one_item_over_the_cap_is_refused() {
    assert_eq!(
        verify_snapshot(&skills(MAX_BLOB_CATALOG_ITEMS + 1)).err(),
        Some(PullError::CatalogTooLarge)
    );
    assert_eq!(
        with_snapshot(skills(MAX_BLOB_CATALOG_ITEMS + 1), SnapshotPolicy::Verify).err(),
        Some(PullError::CatalogTooLarge)
    );
}

#[test]
fn a_snapshot_at_the_byte_cap_pulls_and_one_byte_over_is_refused() -> TestResult {
    let per = MAX_BLOB_CATALOG_BYTES / 16;
    let at: Vec<_> = (0..16)
        .map(|n| item(&format!("s{n}"), &format!("n{n}"), &"x".repeat(per)))
        .collect();
    verify_snapshot(&at)?;
    let mut over = at;
    over[0] = item("s0", "n0", &"x".repeat(per + 1));
    assert_eq!(
        verify_snapshot(&over).err(),
        Some(PullError::CatalogTooLarge)
    );
    assert_eq!(
        with_snapshot(over, SnapshotPolicy::Verify).err(),
        Some(PullError::CatalogTooLarge)
    );
    Ok(())
}

#[test]
fn a_repeated_snapshot_id_is_refused() {
    let mut first = item("a", "one", "x");
    first.admin_enabled = false;
    let twice = vec![first, item("a", "two", "x")];
    assert_eq!(
        verify_snapshot(&twice).err(),
        Some(PullError::CatalogDuplicate)
    );
    assert_eq!(
        with_snapshot(twice, SnapshotPolicy::Verify).err(),
        Some(PullError::CatalogDuplicate)
    );
}

#[test]
fn a_tampered_snapshot_digest_is_refused() {
    let mut cases = Vec::new();
    for field in 0..5 {
        let mut items = skills(4);
        match field {
            0 => items[0].content.push('x'),
            1 => items[0].name = "other".to_owned(),
            2 => items[0].digest[0] ^= 1,
            3 => {
                items[0].digest.pop();
            }
            _ => items[0].digest.clear(),
        }
        cases.push(items);
    }
    for items in cases {
        assert_eq!(
            verify_snapshot(&items).err(),
            Some(PullError::CatalogDigest)
        );
        assert_eq!(
            with_snapshot(items, SnapshotPolicy::Verify).err(),
            Some(PullError::CatalogDigest)
        );
    }
}

#[test]
fn refused_snapshot_items_keep_their_reasons() {
    let mut name = item("a", "n", "x");
    name.name = "Bad Name".to_owned();
    let mut body = item("a", "n", "x");
    body.content = String::new();
    let mut kind = item("a", "n", "x");
    kind.kind = None;
    for (raw, want) in [
        (name, PullError::CatalogName),
        (body, PullError::CatalogBody),
        (kind, PullError::Catalog),
    ] {
        assert_eq!(
            with_snapshot(vec![raw], SnapshotPolicy::Verify).err(),
            Some(want)
        );
    }
}

#[test]
fn refusal_messages_are_fixed_and_echo_no_reply_value() {
    let hostile = "evil-name-0123";
    let profile = plain();
    let mut pin = pin_for(&profile);
    pin.name = hostile.to_owned();
    let mut expected = pin.clone();
    expected.version += 1;
    let err = refusal(ok_reply(&profile), Some(&expected));
    assert_eq!(err, Some(PullError::PinMismatch));
    for err in [
        PullError::NotFound,
        PullError::PermissionDenied,
        PullError::Unavailable,
        PullError::Read,
        PullError::TooLarge,
        PullError::RefHash,
        PullError::Malformed,
        PullError::NotCanonical,
        PullError::HashMismatch,
        PullError::PinMismatch,
        PullError::Invalid(ProfileInvalid::NulByte),
        PullError::Path(LocalPathRefusal::CaseCollision),
        PullError::SnapshotNotAllowed,
        PullError::CatalogTooLarge,
        PullError::CatalogDuplicate,
        PullError::CatalogDigest,
        PullError::CatalogName,
        PullError::CatalogBody,
        PullError::Catalog,
    ] {
        let text = err.to_string();
        assert_ne!(text, "");
        assert!(!text.contains(hostile));
        assert!(!text.contains(&pin.hash));
    }
}
