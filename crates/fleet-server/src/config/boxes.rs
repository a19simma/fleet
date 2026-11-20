//! Managed Box settings from `FLEET_BOXES_*` (ADR-0088, ADR-0091).
//!
//! Boxes are on exactly when `FLEET_BOXES_IMAGE` is set to a digest-pinned image reference.
//! `FLEET_BOXES_NAMESPACE`, `FLEET_BOXES_STORAGE_CLASS` and `FLEET_BOXES_SCRATCH_STORAGE_CLASS`
//! override the defaults of [`BoxesSettings::defaults`] and are refused when the image is unset,
//! so a half-set configuration does not silently leave boxes off. Boxes also need
//! `FLEET_ENROL_LISTEN`, since a pod that cannot enrol never leaves `starting`; that check is
//! in [`super::Config::from_lookup`]. Every refusal names the variable and holds a fixed
//! reason: no value is echoed.

use crate::boxes::{BoxesConfig, BoxesSettings, ConfigError as BoxesError};

use super::ConfigError;

/// Variable with the digest-pinned box image. Setting it turns Managed Boxes on.
pub const BOXES_IMAGE_VAR: &str = "FLEET_BOXES_IMAGE";

/// Variable that overrides the namespace boxes run in (default `fleet-boxes`).
pub const BOXES_NAMESPACE_VAR: &str = "FLEET_BOXES_NAMESPACE";

/// Variable that overrides the storage class of the home PVC (default `fleet-box-home`).
pub const BOXES_STORAGE_CLASS_VAR: &str = "FLEET_BOXES_STORAGE_CLASS";

/// Variable that overrides the storage class of the scratch block volume (default
/// `fleet-box-scratch`).
pub const BOXES_SCRATCH_STORAGE_CLASS_VAR: &str = "FLEET_BOXES_SCRATCH_STORAGE_CLASS";

/// Variable that turns the Box shell on (`on`) or off (`off`, the default). The shell needs
/// Managed Boxes.
pub const BOX_SHELL_VAR: &str = "FLEET_BOX_SHELL";

const NEEDS_IMAGE: &str = "requires FLEET_BOXES_IMAGE";

fn present(lookup: &impl Fn(&str) -> Option<String>, var: &str) -> Option<String> {
    lookup(var).filter(|v| !v.is_empty())
}

fn invalid(var: &'static str, err: BoxesError) -> ConfigError {
    ConfigError::Invalid {
        var,
        reason: err.reason().to_owned(),
    }
}

fn var_of(err: BoxesError) -> &'static str {
    match err.field() {
        Some("namespace") => BOXES_NAMESPACE_VAR,
        Some("home_storage_class") => BOXES_STORAGE_CLASS_VAR,
        Some("scratch_storage_class") => BOXES_SCRATCH_STORAGE_CLASS_VAR,
        _ => BOXES_IMAGE_VAR,
    }
}

/// Reads the box settings. `None` when `FLEET_BOXES_IMAGE` is unset or empty.
///
/// # Errors
///
/// [`ConfigError::Invalid`] naming the variable when the image is not a digest-pinned
/// reference, a name or class is not a DNS-1123 subdomain, or an override is set without the
/// image.
pub(super) fn resolve(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<Option<BoxesConfig>, ConfigError> {
    let overrides = [
        (BOXES_NAMESPACE_VAR, present(lookup, BOXES_NAMESPACE_VAR)),
        (
            BOXES_STORAGE_CLASS_VAR,
            present(lookup, BOXES_STORAGE_CLASS_VAR),
        ),
        (
            BOXES_SCRATCH_STORAGE_CLASS_VAR,
            present(lookup, BOXES_SCRATCH_STORAGE_CLASS_VAR),
        ),
    ];
    let Some(image) = present(lookup, BOXES_IMAGE_VAR) else {
        return match overrides.into_iter().find(|(_, value)| value.is_some()) {
            Some((var, _)) => Err(ConfigError::Invalid {
                var,
                reason: NEEDS_IMAGE.to_owned(),
            }),
            None => Ok(None),
        };
    };
    let mut settings = BoxesSettings::defaults(image);
    let [namespace, home, scratch] = overrides;
    if let Some(value) = namespace.1 {
        settings.namespace = value;
    }
    if let Some(value) = home.1 {
        settings.home_storage_class = value;
    }
    if let Some(value) = scratch.1 {
        settings.scratch_storage_class = value;
    }
    BoxesConfig::new(settings)
        .map(Some)
        .map_err(|err| invalid(var_of(err), err))
}

/// Reads `FLEET_BOX_SHELL`: unset, empty or `off` is off, `on` is on.
///
/// # Errors
///
/// [`ConfigError::Invalid`] naming the variable for any other value, and for `on` while
/// Managed Boxes are off.
pub(super) fn resolve_shell(
    lookup: &impl Fn(&str) -> Option<String>,
    boxes_on: bool,
) -> Result<bool, ConfigError> {
    match present(lookup, BOX_SHELL_VAR).as_deref() {
        None | Some("off") => Ok(false),
        Some("on") if boxes_on => Ok(true),
        Some("on") => Err(ConfigError::Invalid {
            var: BOX_SHELL_VAR,
            reason: NEEDS_IMAGE.to_owned(),
        }),
        Some(_) => Err(ConfigError::Invalid {
            var: BOX_SHELL_VAR,
            reason: "must be off or on".to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn image() -> String {
        format!("registry.example.org/fleet/box@sha256:{HEX}")
    }

    fn run(pairs: &[(&str, &str)]) -> Result<Option<BoxesConfig>, ConfigError> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        resolve(&move |var: &str| map.get(var).cloned())
    }

    fn var_and_reason(result: Result<Option<BoxesConfig>, ConfigError>) -> (&'static str, String) {
        match result {
            Err(ConfigError::Invalid { var, reason }) => (var, reason),
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn the_shell_is_off_by_default_and_needs_boxes_to_turn_on() {
        let lookup = |value: &'static str| move |_: &str| Some(value.to_owned());
        assert!(!resolve_shell(&|_: &str| None, true).unwrap());
        assert!(!resolve_shell(&lookup("off"), false).unwrap());
        assert!(resolve_shell(&lookup("on"), true).unwrap());
        for (value, boxes_on) in [("on", false), ("ON", true), ("true", true), ("1", true)] {
            let (var, _) = var_and_reason(resolve_shell(&lookup(value), boxes_on).map(|_| None));
            assert_eq!(var, BOX_SHELL_VAR);
        }
    }

    #[test]
    fn unset_or_empty_image_leaves_boxes_off() {
        assert_eq!(run(&[]).unwrap(), None);
        assert_eq!(run(&[(BOXES_IMAGE_VAR, "")]).unwrap(), None);
    }

    #[test]
    fn a_digest_pinned_image_turns_boxes_on_with_the_adr_defaults() {
        let config = run(&[(BOXES_IMAGE_VAR, &image())]).unwrap().unwrap();
        assert_eq!(config.image().as_str(), image());
        assert_eq!(config.namespace(), "fleet-boxes");
        assert_eq!(config.home_storage_class(), "fleet-box-home");
        assert_eq!(config.scratch_storage_class(), "fleet-box-scratch");
    }

    #[test]
    fn overrides_reach_the_config() {
        let config = run(&[
            (BOXES_IMAGE_VAR, &image()),
            (BOXES_NAMESPACE_VAR, "other-boxes"),
            (BOXES_STORAGE_CLASS_VAR, "home-class"),
            (BOXES_SCRATCH_STORAGE_CLASS_VAR, "scratch-class"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(config.namespace(), "other-boxes");
        assert_eq!(config.home_storage_class(), "home-class");
        assert_eq!(config.scratch_storage_class(), "scratch-class");
    }

    #[test]
    fn an_empty_override_means_the_default() {
        let config = run(&[
            (BOXES_IMAGE_VAR, &image()),
            (BOXES_NAMESPACE_VAR, ""),
            (BOXES_STORAGE_CLASS_VAR, ""),
            (BOXES_SCRATCH_STORAGE_CLASS_VAR, ""),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(config.namespace(), "fleet-boxes");
        assert_eq!(config.home_storage_class(), "fleet-box-home");
        assert_eq!(config.scratch_storage_class(), "fleet-box-scratch");
    }

    #[test]
    fn an_override_without_the_image_is_refused_naming_its_variable() {
        for var in [
            BOXES_NAMESPACE_VAR,
            BOXES_STORAGE_CLASS_VAR,
            BOXES_SCRATCH_STORAGE_CLASS_VAR,
        ] {
            let (named, reason) = var_and_reason(run(&[(var, "x")]));
            assert_eq!(named, var);
            assert_eq!(reason, NEEDS_IMAGE);
        }
    }

    #[test]
    fn hostile_images_are_refused_without_echoing_them() {
        let over_long = format!("{}@sha256:{HEX}", "a/".repeat(200));
        let cases: Vec<String> = vec![
            "registry.example.org/box:latest".into(),
            "registry.example.org/box".into(),
            format!("registry.example.org/box@sha256:{}", &HEX[..63]),
            format!("registry.example.org/box@sha256:{}", HEX.to_uppercase()),
            format!("Registry.Example.org/box@sha256:{HEX}"),
            format!("registry.example.org/box:1@sha256:{HEX}"),
            format!("registry.example.org/box @sha256:{HEX}"),
            format!("registry.example.org/box\n@sha256:{HEX}"),
            format!("registry.example.org/box\r\n@sha256:{HEX}"),
            format!("registry.example.org/box\u{85}@sha256:{HEX}"),
            format!("registry.example.org/box\u{2028}@sha256:{HEX}"),
            format!("user@registry.example.org/box@sha256:{HEX}"),
            format!("registry.example.org\\box@sha256:{HEX}"),
            format!("registry.example.org//box@sha256:{HEX}"),
            format!("registry.example.org/caf\u{e9}@sha256:{HEX}"),
            format!("@sha256:{HEX}"),
            over_long,
        ];
        for case in cases {
            let (var, reason) = var_and_reason(run(&[(BOXES_IMAGE_VAR, &case)]));
            assert_eq!(var, BOXES_IMAGE_VAR, "{case:?}");
            assert!(!reason.contains("registry"), "{case:?}");
            assert!(!reason.contains(HEX), "{case:?}");
        }
    }

    #[test]
    fn hostile_names_and_classes_name_their_own_variable() {
        let long = "a".repeat(254);
        for bad in [
            "Upper",
            "a b",
            "a\n",
            "a\r\nb",
            "a\u{85}",
            "a\u{2028}",
            "-a",
            "a_b",
            "a/b",
            "caf\u{e9}",
            long.as_str(),
        ] {
            for (var, field) in [
                (BOXES_NAMESPACE_VAR, "namespace"),
                (BOXES_STORAGE_CLASS_VAR, "home_storage_class"),
                (BOXES_SCRATCH_STORAGE_CLASS_VAR, "scratch_storage_class"),
            ] {
                let (named, reason) =
                    var_and_reason(run(&[(BOXES_IMAGE_VAR, &image()), (var, bad)]));
                assert_eq!(named, var, "{field} {bad:?}");
                assert_eq!(reason, "boxes config field invalid");
                assert!(!reason.contains(bad));
            }
        }
    }
}
