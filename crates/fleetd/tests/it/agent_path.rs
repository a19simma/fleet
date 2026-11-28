//! The agent PATH builder: cache bin dirs in list order, the fixed system tail, refusals for a
//! miss, a hostile key or a PATH override, and the command environment that never inherits.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

use fleetd::agent_exec::{
    AgentPathError, MAX_PATH_TOOLS, SYSTEM_PATH_TAIL, apply_agent_path, build_agent_path,
    refuse_path_override,
};
use fleetd::tools::ToolCache;
use tempfile::TempDir;

fn pair(name: &str, version: &str) -> (String, String) {
    (name.to_owned(), version.to_owned())
}

fn entry(root: &Path, name: &str, version: &str) {
    let name_dir = root.join("installs").join(name);
    let bin = name_dir.join(version).join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join(name), b"").unwrap();
    for dir in [
        root.join("installs"),
        name_dir.clone(),
        name_dir.join(version),
        bin,
    ] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn cache(root: &Path) -> ToolCache {
    ToolCache::new(root, fs::metadata(root).unwrap().uid())
}

fn setup() -> (TempDir, ToolCache) {
    let dir = TempDir::new().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let cache = cache(dir.path());
    (dir, cache)
}

#[test]
fn an_empty_list_gives_the_fixed_tail_only() {
    let (_dir, cache) = setup();
    assert_eq!(build_agent_path(&cache, &[]).unwrap(), SYSTEM_PATH_TAIL);
    assert_eq!(SYSTEM_PATH_TAIL, "/usr/local/bin:/usr/bin:/bin");
}

#[test]
fn bin_dirs_come_in_list_order_before_the_tail() {
    let (dir, cache) = setup();
    entry(dir.path(), "node", "22.1.0");
    entry(dir.path(), "go", "1.23.0");
    let path = build_agent_path(&cache, &[pair("node", "22.1.0"), pair("go", "1.23.0")]).unwrap();
    let root = dir.path().display();
    assert_eq!(
        path,
        format!("{root}/installs/node/22.1.0/bin:{root}/installs/go/1.23.0/bin:{SYSTEM_PATH_TAIL}")
    );
    let flipped =
        build_agent_path(&cache, &[pair("go", "1.23.0"), pair("node", "22.1.0")]).unwrap();
    assert!(flipped.starts_with(&format!("{root}/installs/go/")));
}

#[test]
fn cargo_nextest_puts_its_entry_directory_on_the_path() {
    let (dir, cache) = setup();
    let name_dir = dir
        .path()
        .join("installs")
        .join("aqua-nextest-rs-nextest-cargo-nextest");
    let entry = name_dir.join("0.9.150");
    fs::create_dir_all(&entry).unwrap();
    fs::write(entry.join("cargo-nextest"), b"").unwrap();
    for path in [dir.path().join("installs"), name_dir, entry.clone()] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = build_agent_path(&cache, &[pair("cargo-nextest", "0.9.150")]).unwrap();
    assert_eq!(path, format!("{}:{SYSTEM_PATH_TAIL}", entry.display()));
}

#[test]
fn a_miss_is_an_error_not_a_skip() {
    let (dir, cache) = setup();
    entry(dir.path(), "node", "22.1.0");
    assert_eq!(
        build_agent_path(&cache, &[pair("node", "22.1.0"), pair("go", "1.23.0")]),
        Err(AgentPathError::NotCached {
            tool: "go",
            shape: "installs/<tool>/<version>"
        })
    );
}

#[test]
fn a_missing_bin_dir_is_an_error() {
    let (dir, cache) = setup();
    entry(dir.path(), "node", "22.1.0");
    fs::remove_dir_all(dir.path().join("installs/node/22.1.0/bin")).unwrap();
    assert_eq!(
        build_agent_path(&cache, &[pair("node", "22.1.0")]),
        Err(AgentPathError::BinDir {
            tool: "node",
            shape: "<entry>/{bin,.}"
        })
    );
}

#[test]
fn a_symlinked_or_writable_bin_dir_is_an_error() {
    let (dir, cache) = setup();
    entry(dir.path(), "node", "22.1.0");
    let bin = dir.path().join("installs/node/22.1.0/bin");
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(
        build_agent_path(&cache, &[pair("node", "22.1.0")]),
        Err(AgentPathError::BinDir {
            tool: "node",
            shape: "<entry>/{bin,.}"
        })
    );
    fs::remove_dir_all(&bin).unwrap();
    fs::create_dir(dir.path().join("elsewhere")).unwrap();
    symlink(dir.path().join("elsewhere"), &bin).unwrap();
    assert_eq!(
        build_agent_path(&cache, &[pair("node", "22.1.0")]),
        Err(AgentPathError::BinDir {
            tool: "node",
            shape: "<entry>/{bin,.}"
        })
    );
}

#[test]
fn a_failed_cache_check_is_an_error() {
    let (dir, _) = setup();
    entry(dir.path(), "node", "22.1.0");
    let other = ToolCache::new(dir.path(), fs::metadata(dir.path()).unwrap().uid() + 1);
    assert_eq!(
        build_agent_path(&other, &[pair("node", "22.1.0")]),
        Err(AgentPathError::NotCached {
            tool: "node",
            shape: "installs/<tool>/<version>"
        })
    );
}

#[test]
fn duplicate_names_are_refused() {
    let (dir, cache) = setup();
    entry(dir.path(), "node", "22.1.0");
    entry(dir.path(), "node", "20.0.0");
    assert_eq!(
        build_agent_path(&cache, &[pair("node", "22.1.0"), pair("node", "20.0.0")]),
        Err(AgentPathError::DuplicateTool)
    );
    assert_eq!(
        build_agent_path(&cache, &[pair("node", "22.1.0"), pair("node", "22.1.0")]),
        Err(AgentPathError::DuplicateTool)
    );
}

#[test]
fn hostile_names_and_versions_are_refused() {
    let (dir, cache) = setup();
    entry(dir.path(), "node", "22.1.0");
    let long = "9".repeat(5000);
    let names = [
        "node:go", "node\n", "node\0", "..", "../node", "Node", "NODE", "node ", "", "no/de",
        "nodé",
    ];
    for name in names {
        assert_eq!(
            build_agent_path(&cache, &[pair(name, "22.1.0")]),
            Err(AgentPathError::InvalidTool),
            "name {name:?}"
        );
    }
    let versions = [
        "22.1.0:/tmp",
        "22.1.0\n",
        "22.1.0\0",
        "..",
        "../22.1.0",
        "",
        "latest",
        "22.1.0/bin",
        &long,
    ];
    for version in versions {
        assert_eq!(
            build_agent_path(&cache, &[pair("node", version)]),
            Err(AgentPathError::InvalidTool),
            "version {version:?}"
        );
    }
}

#[test]
fn an_over_long_list_is_refused() {
    let (_dir, cache) = setup();
    let list = vec![pair("node", "22.1.0"); MAX_PATH_TOOLS + 1];
    assert_eq!(
        build_agent_path(&cache, &list),
        Err(AgentPathError::TooMany)
    );
}

#[test]
fn a_path_key_in_the_env_is_refused_in_any_case() {
    for key in ["PATH", "path", "Path", "pAtH"] {
        assert_eq!(
            refuse_path_override([key, "HOME"]),
            Err(AgentPathError::PathOverride),
            "key {key}"
        );
    }
    assert_eq!(refuse_path_override(["HOME", "PATHS", "MYPATH"]), Ok(()));
    assert_eq!(refuse_path_override(std::iter::empty::<&str>()), Ok(()));
}

#[test]
fn the_command_never_inherits_path() {
    let mut command = Command::new("true");
    apply_agent_path(&mut command, "/a/bin:/usr/bin");
    let paths: Vec<_> = command
        .get_envs()
        .filter(|(key, _)| *key == "PATH")
        .collect();
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0].1.unwrap(), "/a/bin:/usr/bin");
    assert!(
        command
            .get_envs()
            .filter(|(key, _)| key.eq_ignore_ascii_case("PATH") && *key != "PATH")
            .all(|(_, value)| value.is_none())
    );
}

#[test]
fn a_real_mise_rust_and_aqua_layout_resolves_both_bin_dirs() {
    let (dir, cache) = setup();
    let root = dir.path();
    let toolchain = root.join("rustup/toolchains/1.99.0-x86_64-unknown-linux-gnu");
    let nextest = root.join("installs/aqua-nextest-rs-nextest-cargo-nextest/0.9.150");
    fs::create_dir_all(toolchain.join("bin")).unwrap();
    fs::create_dir_all(root.join("cargo/bin")).unwrap();
    fs::create_dir_all(&nextest).unwrap();
    fs::write(toolchain.join("bin/cargo"), b"").unwrap();
    fs::write(nextest.join("cargo-nextest"), b"").unwrap();
    fs::create_dir_all(root.join("installs/rust")).unwrap();
    symlink(root.join("cargo/bin"), root.join("installs/rust/1.99.0")).unwrap();
    for path in [
        root.join("rustup"),
        root.join("rustup/toolchains"),
        toolchain.clone(),
        toolchain.join("bin"),
        root.join("installs"),
        root.join("installs/aqua-nextest-rs-nextest-cargo-nextest"),
        nextest.clone(),
    ] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = build_agent_path(
        &cache,
        &[pair("rust", "1.99.0"), pair("cargo-nextest", "0.9.150")],
    )
    .unwrap();
    assert_eq!(
        path,
        format!(
            "{}:{}:{SYSTEM_PATH_TAIL}",
            toolchain.join("bin").display(),
            nextest.display()
        )
    );
}

#[test]
fn a_bin_dir_symlinked_outside_the_cache_is_refused() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("tools");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&outside).unwrap();
    for path in [tmp.path(), &root, &outside] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    entry(&root, "node", "22.1.0");
    let entry_dir = root.join("installs/node/22.1.0");
    fs::remove_dir_all(entry_dir.join("bin")).unwrap();
    symlink(&outside, entry_dir.join("bin")).unwrap();
    assert_eq!(
        build_agent_path(&cache(&root), &[pair("node", "22.1.0")]),
        Err(AgentPathError::BinDir {
            tool: "node",
            shape: "<entry>/{bin,.}"
        })
    );
}

#[test]
fn every_probe_shape_resolves_and_the_path_holds_the_canonical_dir() {
    let shapes = [
        ("jq", "1.7.1", "aqua-jqlang-jq", "jq"),
        ("jq", "1.7.1", "jq", "jq"),
        ("just", "1.40.0", "aqua-casey-just", "just"),
        (
            "uv",
            "0.5.1",
            "aqua-astral-sh-uv",
            "uv-x86_64-unknown-linux-musl/uv",
        ),
        ("uv", "0.5.1", "uv", "bin/uv"),
        ("go", "1.23.0", "go", "bin/go"),
        ("java", "21.0.1", "java", "bin/java"),
        ("python", "3.12.1", "python", "bin/python3"),
    ];
    for (name, version, dir, binary) in shapes {
        let (tmp, cache) = setup();
        let entry_dir = tmp.path().join("installs").join(dir).join(version);
        let bin = entry_dir.join(binary).parent().unwrap().to_path_buf();
        fs::create_dir_all(&bin).unwrap();
        fs::write(entry_dir.join(binary), b"").unwrap();
        let mut dirs = vec![
            tmp.path().join("installs"),
            entry_dir.parent().unwrap().to_path_buf(),
        ];
        dirs.extend(
            bin.ancestors()
                .take_while(|a| *a != tmp.path().join("installs"))
                .map(Path::to_path_buf),
        );
        for path in dirs {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = build_agent_path(&cache, &[pair(name, version)]).unwrap();
        let real = fs::canonicalize(&bin).unwrap();
        assert_eq!(
            path,
            format!("{}:{SYSTEM_PATH_TAIL}", real.display()),
            "{dir}"
        );
    }
}
