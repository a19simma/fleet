//! Managed Box settings from `FLEET_BOXES_*` (ADR-0088, ADR-0091).
//!
//! Boxes are on exactly when `FLEET_BOXES_IMAGE` is set to a digest-pinned image reference.
//! `FLEET_BOXES_NAMESPACE`, `FLEET_BOXES_STORAGE_CLASS` and `FLEET_BOXES_SCRATCH_STORAGE_CLASS`
//! override the defaults of [`BoxesSettings::defaults`]; `FLEET_BOXES_SERVER_URL` and
//! `FLEET_BOXES_ENROL_URL` set the `https` URLs the guest receives. They are read only when the
//! image is set, so a Deployment can carry them while boxes are off. Boxes also need
//! `FLEET_ENROL_LISTEN`, since a pod that cannot enrol never leaves `starting`; that check is
//! in [`super::Config::from_lookup`]. Every refusal names the variable and holds a fixed
//! reason: no value is echoed.

use crate::boxes::{BoxesConfig, BoxesSettings, ConfigError as BoxesError, ScratchAccessMode};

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

/// Variable that sets the access mode of the persistent scratch claim: `rwop` (the default,
/// `ReadWriteOncePod`) or `rwo` (`ReadWriteOnce`, the fallback when the lvm driver refuses
/// `ReadWriteOncePod` on `Block` volumes). Ignored while the lifecycle is off.
pub(super) const BOXES_SCRATCH_ACCESS_MODE_VAR: &str = "FLEET_BOXES_SCRATCH_ACCESS_MODE";

/// Variable that sets the box pod CPU request and limit in whole cores, 1 to 4 (default 4).
pub const BOXES_CPU_VAR: &str = "FLEET_BOXES_CPU";

/// Variable that sets the box pod memory request and limit as `<n>Mi` or `<n>Gi`, at most `8Gi`
/// (default `8Gi`).
pub const BOXES_MEMORY_VAR: &str = "FLEET_BOXES_MEMORY";

/// Variable that turns the Box shell on (`on`) or off (`off`, the default). The shell needs
/// Managed Boxes.
pub const BOX_SHELL_VAR: &str = "FLEET_BOX_SHELL";

/// Variable that turns the box lifecycle on (`on`) or off (`off`, the default): pause, resume
/// and the volume expiry clocks of ADR-0111. It needs Managed Boxes.
pub const BOXES_LIFECYCLE_VAR: &str = "FLEET_BOXES_LIFECYCLE";

/// Variable that turns the image roll on (`on`, the default) or off (`off`): the reconciler
/// recreates a box whose pod runs an older image than `FLEET_BOXES_IMAGE` (ADR-0130).
pub(super) const BOXES_ROLL_IMAGE_VAR: &str = "FLEET_BOXES_ROLL_IMAGE";

/// Variable with the `https` URL boxes report to, passed to the guest as `FLEET_SERVER_URL`.
pub const BOXES_SERVER_URL_VAR: &str = "FLEET_BOXES_SERVER_URL";

/// Variable with the `https` URL of the enrolment listener as boxes reach it, passed to the
/// guest as `FLEETD_ENROL_URL` with `FLEETD_MANAGED=1`.
pub const BOXES_ENROL_URL_VAR: &str = "FLEET_BOXES_ENROL_URL";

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
        Some("cpu") => BOXES_CPU_VAR,
        Some("memory") => BOXES_MEMORY_VAR,
        Some("home_storage_class") => BOXES_STORAGE_CLASS_VAR,
        Some("scratch_storage_class") => BOXES_SCRATCH_STORAGE_CLASS_VAR,
        Some("server_url") => BOXES_SERVER_URL_VAR,
        Some("enrol_url") => BOXES_ENROL_URL_VAR,
        _ => BOXES_IMAGE_VAR,
    }
}

/// Reads the box settings. `None` when `FLEET_BOXES_IMAGE` is unset or empty; the overrides are
/// then ignored.
///
/// # Errors
///
/// [`ConfigError::Invalid`] naming the variable when the image is not a digest-pinned
/// reference, a name or class is not a DNS-1123 subdomain, or a URL is not an `https` origin.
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
        (BOXES_SERVER_URL_VAR, present(lookup, BOXES_SERVER_URL_VAR)),
        (BOXES_ENROL_URL_VAR, present(lookup, BOXES_ENROL_URL_VAR)),
    ];
    let Some(image) = present(lookup, BOXES_IMAGE_VAR) else {
        return Ok(None);
    };
    let mut settings = BoxesSettings::defaults(image);
    let [namespace, home, scratch, server, enrol] = overrides;
    if let Some(value) = namespace.1 {
        settings.namespace = value;
    }
    if let Some(value) = home.1 {
        settings.home_storage_class = value;
    }
    if let Some(value) = scratch.1 {
        settings.scratch_storage_class = value;
    }
    if let Some(value) = present(lookup, BOXES_CPU_VAR) {
        settings.cpu = value.parse().map_err(|_| ConfigError::Invalid {
            var: BOXES_CPU_VAR,
            reason: "must be a whole number of cores".to_owned(),
        })?;
    }
    if let Some(value) = present(lookup, BOXES_MEMORY_VAR) {
        settings.memory = value;
    }
    settings.server_url = server.1;
    settings.enrol_url = enrol.1;
    settings.scratch_access_mode = match present(lookup, BOXES_SCRATCH_ACCESS_MODE_VAR).as_deref() {
        None | Some("rwop") => ScratchAccessMode::ReadWriteOncePod,
        Some("rwo") => ScratchAccessMode::ReadWriteOnce,
        Some(_) => {
            return Err(ConfigError::Invalid {
                var: BOXES_SCRATCH_ACCESS_MODE_VAR,
                reason: "must be rwop or rwo".to_owned(),
            });
        }
    };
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

/// Reads `FLEET_BOXES_LIFECYCLE`: unset, empty or `off` is off, `on` is on.
///
/// # Errors
///
/// [`ConfigError::Invalid`] naming the variable for any other value, and for `on` while
/// Managed Boxes are off.
pub(super) fn resolve_lifecycle(
    lookup: &impl Fn(&str) -> Option<String>,
    boxes_on: bool,
) -> Result<bool, ConfigError> {
    match present(lookup, BOXES_LIFECYCLE_VAR).as_deref() {
        None | Some("off") => Ok(false),
        Some("on") if boxes_on => Ok(true),
        Some("on") => Err(ConfigError::Invalid {
            var: BOXES_LIFECYCLE_VAR,
            reason: NEEDS_IMAGE.to_owned(),
        }),
        Some(_) => Err(ConfigError::Invalid {
            var: BOXES_LIFECYCLE_VAR,
            reason: "must be off or on".to_owned(),
        }),
    }
}

/// Applies `FLEET_BOXES_LIFECYCLE` and `FLEET_BOXES_ROLL_IMAGE` to the box settings and returns
/// them with the lifecycle flag.
///
/// # Errors
///
/// The errors of [`resolve_lifecycle`] and [`resolve_roll_image`].
pub(super) fn with_flags(
    lookup: &impl Fn(&str) -> Option<String>,
    boxes: Option<BoxesConfig>,
) -> Result<(Option<BoxesConfig>, bool), ConfigError> {
    let lifecycle = resolve_lifecycle(lookup, boxes.is_some())?;
    let roll = resolve_roll_image(lookup)?;
    let boxes = boxes.map(|b| b.with_scratch_persistent(lifecycle).with_roll_image(roll));
    Ok((boxes, lifecycle))
}

/// Reads `FLEET_BOXES_ROLL_IMAGE`: unset, empty or `on` is on, `off` is off.
///
/// # Errors
///
/// [`ConfigError::Invalid`] naming the variable for any other value.
pub(super) fn resolve_roll_image(
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<bool, ConfigError> {
    match present(lookup, BOXES_ROLL_IMAGE_VAR).as_deref() {
        None | Some("on") => Ok(true),
        Some("off") => Ok(false),
        Some(_) => Err(ConfigError::Invalid {
            var: BOXES_ROLL_IMAGE_VAR,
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
    fn the_lifecycle_is_off_by_default_and_needs_boxes_to_turn_on() {
        let lookup = |value: &'static str| move |_: &str| Some(value.to_owned());
        assert!(!resolve_lifecycle(&|_: &str| None, true).unwrap());
        assert!(!resolve_lifecycle(&lookup("off"), false).unwrap());
        assert!(resolve_lifecycle(&lookup("on"), true).unwrap());
        for (value, boxes_on) in [("on", false), ("ON", true), ("true", true), ("1", true)] {
            let (var, _) =
                var_and_reason(resolve_lifecycle(&lookup(value), boxes_on).map(|_| None));
            assert_eq!(var, BOXES_LIFECYCLE_VAR);
        }
    }

    #[test]
    fn the_image_roll_is_on_by_default_and_refuses_other_values() {
        let lookup = |value: &'static str| move |_: &str| Some(value.to_owned());
        assert!(resolve_roll_image(&|_: &str| None).unwrap());
        assert!(resolve_roll_image(&lookup("on")).unwrap());
        assert!(!resolve_roll_image(&lookup("off")).unwrap());
        for value in ["ON", "true", "0"] {
            let (var, reason) = var_and_reason(resolve_roll_image(&lookup(value)).map(|_| None));
            assert_eq!(var, BOXES_ROLL_IMAGE_VAR);
            assert!(!reason.contains(value));
        }
    }

    #[test]
    fn the_box_size_defaults_to_the_cap_and_refuses_more_with_a_fixed_message() {
        let image = image();
        let size = |extra: &[(&str, &str)]| {
            let mut pairs = vec![(BOXES_IMAGE_VAR, image.as_str())];
            pairs.extend_from_slice(extra);
            run(&pairs)
        };
        let config = size(&[]).unwrap().unwrap();
        assert_eq!((config.cpu(), config.memory()), (4, "8Gi"));
        let config = size(&[(BOXES_CPU_VAR, "2"), (BOXES_MEMORY_VAR, "4Gi")])
            .unwrap()
            .unwrap();
        assert_eq!((config.cpu(), config.memory()), (2, "4Gi"));
        for (var, value) in [
            (BOXES_CPU_VAR, "5"),
            (BOXES_CPU_VAR, "many"),
            (BOXES_MEMORY_VAR, "9Gi"),
            (BOXES_MEMORY_VAR, "8G"),
        ] {
            let (got, reason) = var_and_reason(size(&[(var, value)]));
            assert_eq!(got, var, "{value}");
            assert!(!reason.contains(value), "{value}");
        }
    }

    #[test]
    fn scratch_access_mode_is_rwop_unless_rwo_is_asked_for() {
        let mode = |value: Option<&str>| {
            let mut pairs = vec![(BOXES_IMAGE_VAR, image())];
            pairs.extend(value.map(|v| (BOXES_SCRATCH_ACCESS_MODE_VAR, v.to_owned())));
            let pairs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
            run(&pairs)
        };
        let got =
            |r: Result<Option<BoxesConfig>, ConfigError>| r.unwrap().unwrap().scratch_access_mode();
        assert_eq!(got(mode(None)), ScratchAccessMode::ReadWriteOncePod);
        assert_eq!(got(mode(Some("rwo"))), ScratchAccessMode::ReadWriteOnce);
        let (var, _) = var_and_reason(mode(Some("RWO")));
        assert_eq!(var, BOXES_SCRATCH_ACCESS_MODE_VAR);
    }

    #[test]
    fn guest_urls_are_https_origins_and_idle_without_the_image() {
        let config = run(&[
            (BOXES_IMAGE_VAR, &image()),
            (BOXES_SERVER_URL_VAR, "https://fleet.example"),
            (BOXES_ENROL_URL_VAR, "https://fleet-enrol.example:7073"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(config.server_url(), Some("https://fleet.example"));
        assert_eq!(config.enrol_url(), Some("https://fleet-enrol.example:7073"));
        for var in [BOXES_SERVER_URL_VAR, BOXES_ENROL_URL_VAR] {
            for bad in [
                "http://fleet.example",
                "https://u@fleet.example",
                "https://fleet.example/path",
                "https://fleet.example?q=1",
                "https://",
                "https://a b",
            ] {
                let (named, reason) =
                    var_and_reason(run(&[(BOXES_IMAGE_VAR, &image()), (var, bad)]));
                assert_eq!(named, var, "{bad:?}");
                assert_eq!(reason, "boxes config field invalid");
            }
            assert!(run(&[(var, "https://fleet.example")]).unwrap().is_none());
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
