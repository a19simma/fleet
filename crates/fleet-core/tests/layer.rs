//! Instruction layer types, their text hash, and `compose` order and caps (ADR-0080).

use fleet_core::profile::projection::JOB_CTX_DIR;
use fleet_core::{
    BoxLayer, BoxLayerMode, Composed, LayerError, MAX_INSTRUCTION_BYTES, MAX_LAYER_TEXT_BYTES,
    PlatformLayer, PlatformLayerText, compose,
};

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

const NON_ASCII_TEXT: &str = "h\u{e9}llo w\u{f6}rld \u{2713}\n";

const NON_ASCII_SHA256: &str = "5dabebe58c514e4fd624bc7c6177454c78b654fd58e20fb99ea2337e0847ea2c";

fn platform(text: &str) -> Result<PlatformLayerText, LayerError> {
    PlatformLayerText::new(text.to_owned())
}

fn boxed(mode: BoxLayerMode, text: &str) -> Result<BoxLayer, LayerError> {
    BoxLayer::new(mode, text.to_owned())
}

fn text_of(composed: &Composed) -> &str {
    assert_eq!(composed.claude_md, composed.agents_md);
    &composed.claude_md
}

#[test]
fn platform_hash_is_sha256_of_text() -> Result<(), LayerError> {
    assert_eq!(platform("")?.hash().to_string(), EMPTY_SHA256);
    assert_eq!(
        platform(NON_ASCII_TEXT)?.hash().to_string(),
        NON_ASCII_SHA256
    );
    Ok(())
}

#[test]
fn box_hash_is_sha256_of_text() -> Result<(), LayerError> {
    assert_eq!(
        boxed(BoxLayerMode::Append, "")?.hash().to_string(),
        EMPTY_SHA256
    );
    assert_eq!(
        boxed(BoxLayerMode::Replace, NON_ASCII_TEXT)?
            .hash()
            .to_string(),
        NON_ASCII_SHA256
    );
    Ok(())
}

#[test]
fn box_mode_does_not_change_hash() -> Result<(), LayerError> {
    assert_eq!(
        boxed(BoxLayerMode::Append, "B")?.hash(),
        boxed(BoxLayerMode::Replace, "B")?.hash()
    );
    Ok(())
}

#[test]
fn compose_with_no_layers_is_the_profile_text() -> Result<(), LayerError> {
    let composed = compose(None, PlatformLayer::On, "P", None, JOB_CTX_DIR, &[])?;
    assert_eq!(text_of(&composed), "P");
    Ok(())
}

#[test]
fn compose_platform_only_puts_platform_first() -> Result<(), LayerError> {
    let base = platform("A")?;
    let composed = compose(Some(&base), PlatformLayer::On, "P", None, JOB_CTX_DIR, &[])?;
    assert_eq!(text_of(&composed), "A\nP");
    Ok(())
}

#[test]
fn compose_platform_off_drops_platform() -> Result<(), LayerError> {
    let base = platform("A")?;
    let composed = compose(Some(&base), PlatformLayer::Off, "P", None, JOB_CTX_DIR, &[])?;
    assert_eq!(text_of(&composed), "P");
    Ok(())
}

#[test]
fn compose_append_orders_platform_profile_box() -> Result<(), LayerError> {
    let base = platform("A\n")?;
    let layer = boxed(BoxLayerMode::Append, "B")?;
    let composed = compose(
        Some(&base),
        PlatformLayer::On,
        "P",
        Some(&layer),
        JOB_CTX_DIR,
        &[],
    )?;
    assert_eq!(text_of(&composed), "A\nP\nB");
    Ok(())
}

#[test]
fn compose_replace_swaps_only_the_profile_text() -> Result<(), LayerError> {
    let base = platform("A")?;
    let layer = boxed(BoxLayerMode::Replace, "B")?;
    let composed = compose(
        Some(&base),
        PlatformLayer::On,
        "P",
        Some(&layer),
        JOB_CTX_DIR,
        &[],
    )?;
    assert_eq!(text_of(&composed), "A\nB");
    Ok(())
}

#[test]
fn compose_keeps_ctx_imports_last() -> Result<(), LayerError> {
    let base = platform("A")?;
    let layer = boxed(BoxLayerMode::Append, "B")?;
    let composed = compose(
        Some(&base),
        PlatformLayer::On,
        "P",
        Some(&layer),
        JOB_CTX_DIR,
        &[("a/x.md", "X\n"), ("y.md", "Y")],
    )?;
    assert_eq!(
        composed.claude_md,
        "A\nP\nB\n@.claude/ctx/a/x.md\n@.claude/ctx/y.md\n"
    );
    assert_eq!(composed.agents_md, "A\nP\nB\nX\nY");
    Ok(())
}

#[test]
fn layer_text_at_cap_is_accepted() {
    let at_cap = "a".repeat(MAX_LAYER_TEXT_BYTES);
    assert!(PlatformLayerText::new(at_cap.clone()).is_ok());
    assert!(BoxLayer::new(BoxLayerMode::Append, at_cap).is_ok());
}

#[test]
fn layer_text_one_byte_over_cap_is_refused() {
    let over = "a".repeat(MAX_LAYER_TEXT_BYTES + 1);
    assert_eq!(
        PlatformLayerText::new(over.clone()),
        Err(LayerError::LayerTooLarge)
    );
    assert_eq!(
        BoxLayer::new(BoxLayerMode::Replace, over),
        Err(LayerError::LayerTooLarge)
    );
}

#[test]
fn layer_text_cap_is_counted_in_bytes() {
    let over = "\u{e9}".repeat(MAX_LAYER_TEXT_BYTES / 2 + 1);
    assert!(over.chars().count() < MAX_LAYER_TEXT_BYTES);
    assert!(over.len() > MAX_LAYER_TEXT_BYTES);
    assert_eq!(
        PlatformLayerText::new(over.clone()),
        Err(LayerError::LayerTooLarge)
    );
    assert_eq!(
        BoxLayer::new(BoxLayerMode::Replace, over),
        Err(LayerError::LayerTooLarge)
    );
}

#[test]
fn composed_cap_refuses_one_byte_over() -> Result<(), LayerError> {
    let base = platform("a")?;
    let fits_md = "x".repeat(MAX_INSTRUCTION_BYTES - 2);
    let fits = compose(
        Some(&base),
        PlatformLayer::On,
        &fits_md,
        None,
        JOB_CTX_DIR,
        &[],
    )?;
    assert_eq!(fits.claude_md.len(), MAX_INSTRUCTION_BYTES);
    let over_md = "x".repeat(MAX_INSTRUCTION_BYTES - 1);
    assert_eq!(
        compose(
            Some(&base),
            PlatformLayer::On,
            &over_md,
            None,
            JOB_CTX_DIR,
            &[]
        ),
        Err(LayerError::ComposedTooLarge)
    );
    Ok(())
}

#[test]
fn agents_md_inlines_the_context_and_has_no_import_line() -> Result<(), LayerError> {
    let context = "context bytes \u{e9}\n";
    let composed = compose(
        None,
        PlatformLayer::On,
        "P",
        None,
        JOB_CTX_DIR,
        &[("a/x.md", context)],
    )?;
    assert!(!composed.agents_md.lines().any(|l| l.starts_with('@')));
    assert!(composed.agents_md.contains(context));
    assert!(composed.claude_md.contains("@.claude/ctx/a/x.md\n"));
    Ok(())
}

#[test]
fn layer_too_large_names_the_layer_size_cap() {
    assert_eq!(
        LayerError::LayerTooLarge.to_string(),
        "layer text exceeds the layer size cap"
    );
}
