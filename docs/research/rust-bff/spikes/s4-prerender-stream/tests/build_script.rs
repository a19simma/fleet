//! `build.rs` reruns when the embedded web bundle changes.

#[test]
fn build_script_reruns_on_web_build_change() {
    let src = include_str!("../build.rs");
    assert!(src.contains("println!(\"cargo:rerun-if-changed=web/build\");"));
    assert!(src.contains("println!(\"cargo:rerun-if-changed=proto\");"));
}
