//! Hostile-input table rows 1 to 13 for `fleet_core::profile::local_path`.

use std::collections::BTreeSet;

use fleet_core::MAX_PATH_BYTES;
use fleet_core::profile::local_path::{LocalPath, LocalPathRefusal, SkillName, check_collisions};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

const CASE_FOLDING: &str = include_str!("data/CaseFolding.txt");

fn refused(path: &str) -> Option<LocalPathRefusal> {
    LocalPath::new(path).err()
}

fn paths(raw: &[&str]) -> Result<Vec<LocalPath>, LocalPathRefusal> {
    raw.iter().map(|p| LocalPath::new(p)).collect()
}

fn collision(raw: &[&str]) -> Result<(), LocalPathRefusal> {
    paths(raw).and_then(|list| check_collisions(&list))
}

fn at_cap_path() -> String {
    let tail = "a".repeat(63);
    let path = ["a".repeat(64), tail.clone(), tail.clone(), tail].join("/");
    assert_eq!(path.len(), MAX_PATH_BYTES);
    path
}

#[test]
fn row01_traversal_refused() {
    assert_eq!(refused("../x"), Some(LocalPathRefusal::Traversal));
    assert_eq!(refused("a/../../x"), Some(LocalPathRefusal::Traversal));
    assert_eq!(refused("a/.."), Some(LocalPathRefusal::Traversal));
}

#[test]
fn row02_absolute_refused() {
    for path in [
        "/etc/passwd",
        "C:\\x",
        "C:x",
        "c:/x",
        "\\\\server\\share\\x",
        "//x",
        "/",
    ] {
        assert_eq!(refused(path), Some(LocalPathRefusal::Absolute), "{path:?}");
    }
}

#[test]
fn row03_backslash_refused() {
    assert_eq!(refused("a\\b"), Some(LocalPathRefusal::Backslash));
    assert_eq!(refused("a\\"), Some(LocalPathRefusal::Backslash));
}

#[test]
fn row04_empty_and_dot_components_refused() {
    assert_eq!(refused("a//b"), Some(LocalPathRefusal::EmptyComponent));
    assert_eq!(refused("a/"), Some(LocalPathRefusal::EmptyComponent));
    assert_eq!(refused("a/./b"), Some(LocalPathRefusal::DotComponent));
    assert_eq!(refused("./b"), Some(LocalPathRefusal::DotComponent));
    assert_eq!(refused(""), Some(LocalPathRefusal::Empty));
}

#[test]
fn row05_leading_dot_refused() {
    for path in [".git/config", ".claude/x", ".credentials.json", "a/.hidden"] {
        assert_eq!(
            refused(path),
            Some(LocalPathRefusal::LeadingDot),
            "{path:?}"
        );
    }
}

#[test]
fn row06_hostile_characters_refused() {
    let hostile = [
        '\0',
        '\r',
        '\n',
        '\t',
        '\u{7f}',
        '\u{85}',
        '\u{2028}',
        '\u{2029}',
        '\u{202A}',
        '\u{202E}',
        '\u{2066}',
        '\u{2069}',
        '\u{200B}',
        '\u{FEFF}',
        '\u{AD}',
        '\u{E0001}',
        '\u{E0041}',
        '\u{E007F}',
    ];
    for c in hostile {
        let path = format!("dir/a{c}b.md");
        assert_eq!(
            refused(&path),
            Some(LocalPathRefusal::Hostile),
            "U+{:04X}",
            c as u32
        );
    }
    assert_eq!(refused("a\r\nb"), Some(LocalPathRefusal::Hostile));
}

#[test]
fn row06_left_to_right_mark_refused() {
    assert_eq!(
        refused("dir/a\u{200E}b.md"),
        Some(LocalPathRefusal::Hostile)
    );
}

#[test]
fn row06_right_to_left_mark_refused() {
    assert_eq!(
        refused("dir/a\u{200F}b.md"),
        Some(LocalPathRefusal::Hostile)
    );
}

#[test]
fn row07_byte_cap_counts_bytes_not_chars() {
    let at_cap = at_cap_path();
    assert_eq!(at_cap.len(), MAX_PATH_BYTES);
    let over = at_cap + "d";
    assert_eq!(refused(&over), Some(LocalPathRefusal::TooLong));
    let segment = "\u{e9}".repeat(30);
    let mut multi = Vec::new();
    while multi.join("/").len() <= MAX_PATH_BYTES {
        multi.push(segment.clone());
    }
    let multi = multi.join("/");
    assert!(multi.len() > MAX_PATH_BYTES);
    assert!(multi.chars().count() <= MAX_PATH_BYTES);
    assert_eq!(refused(&multi), Some(LocalPathRefusal::TooLong));
}

#[test]
fn row07_component_cap_counts_bytes() {
    let component = "\u{e9}".repeat(33);
    assert!(component.chars().count() < 64);
    assert_eq!(
        refused(&component),
        Some(LocalPathRefusal::ComponentTooLong)
    );
    assert_eq!(refused(&"a".repeat(64)), None);
}

#[test]
fn row08_case_collision_refused() {
    assert_eq!(
        collision(&["Skill/A.md", "skill/a.md"]),
        Err(LocalPathRefusal::CaseCollision)
    );
    assert_eq!(
        collision(&["stra\u{df}e.md", "STRASSE.md"]),
        Err(LocalPathRefusal::CaseCollision)
    );
}

fn folding_rows() -> Vec<(char, String)> {
    let mut rows = Vec::new();
    for line in CASE_FOLDING.lines() {
        let data = line.split('#').next().unwrap_or_default();
        let fields: Vec<&str> = data.split(';').map(str::trim).collect();
        let [code, status, mapping, ..] = fields.as_slice() else {
            continue;
        };
        if !matches!(*status, "C" | "F") {
            continue;
        }
        let Some(c) = u32::from_str_radix(code, 16).ok().and_then(char::from_u32) else {
            continue;
        };
        let folded: Option<String> = mapping
            .split(' ')
            .map(|hex| u32::from_str_radix(hex, 16).ok().and_then(char::from_u32))
            .collect();
        if let Some(folded) = folded {
            rows.push((c, folded));
        }
    }
    rows
}

#[test]
fn row08_case_collision_over_every_case_folding_row() {
    assert!(CASE_FOLDING.starts_with("# CaseFolding-18.0.0.txt"));
    let rows = folding_rows();
    assert!(
        rows.iter().any(|(c, f)| *c == '\u{1E9E}' && f == "ss"),
        "positive control: U+1E9E folds to ss"
    );
    assert!(rows.iter().any(|(c, f)| *c == 'A' && f == "a"));
    let mut checked = 0_u32;
    for (c, folded) in &rows {
        let a = format!("d/x{c}y.md");
        let b = format!("d/x{folded}y.md");
        if a.nfc().collect::<String>() == b.nfc().collect::<String>() {
            continue;
        }
        let (Ok(pa), Ok(pb)) = (LocalPath::new(&a), LocalPath::new(&b)) else {
            continue;
        };
        assert_eq!(pa.key(), pb.key(), "U+{:04X}", *c as u32);
        assert_eq!(
            check_collisions(&[pa, pb]),
            Err(LocalPathRefusal::CaseCollision),
            "U+{:04X}",
            *c as u32
        );
        checked += 1;
    }
    assert!(checked > 1400, "{checked}");
}

#[test]
fn row09_nfc_nfd_collision_refused() {
    assert_eq!(
        collision(&["\u{e9}.md", "e\u{301}.md"]),
        Err(LocalPathRefusal::NormalizationCollision)
    );
}

#[test]
fn row09_normalization_collision_over_every_decomposable_scalar() {
    let mut checked = 0_u32;
    for c in (0..=0x0010_FFFF_u32).filter_map(char::from_u32) {
        let raw = c.to_string();
        let nfd: String = raw.nfd().collect();
        if nfd == raw || is_combining_mark(c) {
            continue;
        }
        let a = format!("d/x{raw}y.md");
        let b = format!("d/x{nfd}y.md");
        let (Ok(pa), Ok(pb)) = (LocalPath::new(&a), LocalPath::new(&b)) else {
            continue;
        };
        assert_eq!(
            check_collisions(&[pa, pb]),
            Err(LocalPathRefusal::NormalizationCollision),
            "U+{:04X}",
            c as u32
        );
        checked += 1;
    }
    assert!(checked > 10_000, "{checked}");
}

#[test]
fn row10_windows_reserved_names_refused() {
    let mut stems: Vec<String> = ["CON", "PRN", "AUX", "NUL"].map(String::from).to_vec();
    for base in ["COM", "LPT"] {
        for digit in [
            "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "\u{b9}", "\u{b2}", "\u{b3}",
        ] {
            stems.push(format!("{base}{digit}"));
        }
    }
    for stem in &stems {
        for name in [
            stem.clone(),
            stem.to_lowercase(),
            format!("{stem}.txt"),
            format!("{}.tar.gz", stem.to_lowercase()),
            format!("{stem} .md"),
        ] {
            let path = format!("dir/{name}");
            assert_eq!(
                refused(&path),
                Some(LocalPathRefusal::WindowsReserved),
                "{path:?}"
            );
        }
    }
    for stem in ["CONIN$", "CONOUT$", "CLOCK$"] {
        for name in [
            stem.to_owned(),
            stem.to_lowercase(),
            format!("{stem}.txt"),
            format!("{stem} .md"),
        ] {
            let path = format!("dir/{name}");
            assert_eq!(
                refused(&path),
                Some(LocalPathRefusal::WindowsReserved),
                "{path:?}"
            );
        }
    }
    assert_eq!(refused("CONIN$x.md"), None);
    assert_eq!(refused("a:b"), Some(LocalPathRefusal::Absolute));
    for path in ["CON", "nul.txt", "aux", "COM1", "Aux/x.md"] {
        assert_eq!(
            refused(path),
            Some(LocalPathRefusal::WindowsReserved),
            "{path:?}"
        );
    }
}

#[test]
fn row10_trailing_dot_space_and_stream_refused() {
    for path in ["a.", "a ", "dir./x", "dir /x", "x/a.md."] {
        assert_eq!(
            refused(path),
            Some(LocalPathRefusal::TrailingDotOrSpace),
            "{path:?}"
        );
    }
    for path in ["ab:c", "dir/file.md:stream", "x/a::$DATA"] {
        assert_eq!(
            refused(path),
            Some(LocalPathRefusal::StreamSeparator),
            "{path:?}"
        );
    }
}

#[test]
fn row11_skill_name_refused() {
    let long = "a".repeat(65);
    for name in [
        "../x",
        "a/b",
        ".x",
        "",
        "a b",
        "\u{e9}",
        "a\\b",
        "a:b",
        long.as_str(),
    ] {
        assert_eq!(
            SkillName::new(name).err(),
            Some(LocalPathRefusal::SkillName),
            "{name:?}"
        );
    }
    assert_eq!(
        SkillName::new(&"a".repeat(64)).map(|n| n.as_str().len()),
        Ok(64)
    );
}

#[test]
fn row11_skill_name_windows_reserved_refused() {
    for name in ["CON", "nul", "Com1", "lpt9"] {
        assert_eq!(
            SkillName::new(name).err(),
            Some(LocalPathRefusal::WindowsReserved),
            "{name:?}"
        );
    }
}

#[test]
fn row12_credential_locations_refused() {
    let ssh = [".", "ssh"].concat();
    let aws = [".", "aws"].concat();
    for path in [
        "oauth/token.md".to_owned(),
        format!("keys{ssh}/k"),
        format!("cfg{aws}"),
        "x/id_rsa".to_owned(),
        "OAuth.md".to_owned(),
    ] {
        assert_eq!(
            refused(&path),
            Some(LocalPathRefusal::Credential),
            "{path:?}"
        );
    }
    for name in ["oauth", "my-OAUTH_skill", "id_ed25519"] {
        assert_eq!(
            SkillName::new(name).err(),
            Some(LocalPathRefusal::Credential),
            "{name:?}"
        );
    }
}

#[test]
fn row13_file_dir_collision_refused() {
    for raw in [
        &["a", "a/b"][..],
        &["a/b", "a"],
        &["Notes", "notes/x"],
        &["notes/x", "Notes"],
        &["d/e/F", "x.md", "d/e/f/g/h.md"],
        &["a", "a-b", "a/b"],
        &["caf\u{e9}", "CAFE\u{301}/x.md"],
    ] {
        assert_eq!(
            collision(raw),
            Err(LocalPathRefusal::FileDirCollision),
            "{raw:?}"
        );
    }
    assert_eq!(collision(&["ab", "a/b", "a-b", "b/a"]), Ok(()));
}

#[test]
fn key_is_folded_nfc_components() {
    let key = |p: &str| LocalPath::new(p).map(|p| p.key());
    assert_eq!(key("Notes/X.md"), key("notes/x.md"));
    assert_eq!(key("STRASSE/a"), key("stra\u{df}e/A"));
    assert_eq!(key("caf\u{e9}/a"), key("CAFE\u{301}/a"));
    assert_ne!(key("a/b"), key("ab"));
    let (Ok(file), Ok(dir), Ok(other)) = (key("Notes/X/y.md"), key("notes/x"), key("notes/xy"))
    else {
        panic!("positive controls must pass");
    };
    assert!(file.starts_with(&dir));
    assert!(!other.starts_with(&dir));
    assert!(dir.starts_with(&dir));
}

#[test]
fn exact_duplicate_refused() {
    assert_eq!(
        collision(&["a.md", "b.md", "a.md"]),
        Err(LocalPathRefusal::Duplicate)
    );
}

#[test]
fn positive_controls_accepted() {
    let at_cap = at_cap_path();
    let multi_at_cap = [
        "\u{e9}".repeat(32),
        "\u{e9}".repeat(32),
        "\u{e9}".repeat(32),
    ]
    .join("/");
    let multi_at_cap = multi_at_cap[..multi_at_cap.len() - 2].to_owned() + "zz";
    assert!(multi_at_cap.len() <= MAX_PATH_BYTES);
    let ok = [
        "CLAUDE.md".to_owned(),
        "docs/guide/intro.md".to_owned(),
        "a/b/c/d/e.md".to_owned(),
        "notes/caf\u{e9}.md".to_owned(),
        "\u{65e5}\u{672c}/\u{6587}\u{66f8}.md".to_owned(),
        "emoji/\u{1F469}\u{200D}\u{1F4BB}.md".to_owned(),
        "fa/\u{645}\u{6CC}\u{200C}\u{62E}\u{648}\u{627}\u{647}\u{645}.md".to_owned(),
        "console.md".to_owned(),
        "COM10.md".to_owned(),
        "conx/aux-notes.md".to_owned(),
        "a b/c d.md".to_owned(),
        "v1.2/x.md".to_owned(),
        at_cap,
        multi_at_cap,
    ];
    for path in &ok {
        assert_eq!(
            LocalPath::new(path).map(|p| p.as_str().to_owned()),
            Ok(path.clone()),
            "{path:?}"
        );
    }
    let Ok(list) = paths(&ok.iter().map(String::as_str).collect::<Vec<_>>()) else {
        panic!("positive controls must pass one by one");
    };
    assert_eq!(check_collisions(&list), Ok(()));
    for name in ["review", "my-skill_2", "A"] {
        assert_eq!(
            SkillName::new(name).map(|n| n.as_str().to_owned()),
            Ok(name.to_owned())
        );
    }
}

#[test]
fn messages_are_fixed_distinct_and_never_echo_input() {
    let all = [
        LocalPathRefusal::Empty,
        LocalPathRefusal::TooLong,
        LocalPathRefusal::ComponentTooLong,
        LocalPathRefusal::Hostile,
        LocalPathRefusal::Absolute,
        LocalPathRefusal::Backslash,
        LocalPathRefusal::EmptyComponent,
        LocalPathRefusal::DotComponent,
        LocalPathRefusal::Traversal,
        LocalPathRefusal::LeadingDot,
        LocalPathRefusal::TrailingDotOrSpace,
        LocalPathRefusal::StreamSeparator,
        LocalPathRefusal::WindowsReserved,
        LocalPathRefusal::Credential,
        LocalPathRefusal::CorePath,
        LocalPathRefusal::SkillName,
        LocalPathRefusal::Duplicate,
        LocalPathRefusal::NormalizationCollision,
        LocalPathRefusal::CaseCollision,
        LocalPathRefusal::FileDirCollision,
    ];
    let messages: BTreeSet<String> = all.iter().map(ToString::to_string).collect();
    assert_eq!(messages.len(), all.len());
    let marker = "zqxjmarkerkvw";
    for input in [
        format!("../{marker}"),
        format!("{marker}:s"),
        format!("/{marker}"),
    ] {
        let Err(err) = LocalPath::new(&input) else {
            panic!("hostile input accepted");
        };
        assert!(!err.to_string().contains(marker));
    }
}
