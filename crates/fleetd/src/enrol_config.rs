//! The settings of a managed box (ADR-0089): the enrol URL, the projected token file and the
//! switch.
//!
//! A managed box has no mounted box token. fleetd reads a projected `ServiceAccount` token from
//! [`DEFAULT_TOKEN_FILE`] and exchanges it for a box token through `EnrolBox`. Every refusal
//! here is a fixed text: no URL or path from the operator reaches an error line.

use std::path::PathBuf;

use tonic::codegen::http::Uri;

use crate::Error;
use crate::enrol::Timing;
use crate::jobs::{ALLOW_PLAINTEXT_ENV, credential_channel_allowed};

/// Where the projected token is mounted in a managed box.
pub const DEFAULT_TOKEN_FILE: &str = "/run/box-enrol/token";

/// Longest accepted enrol URL, in bytes.
pub const MAX_ENROL_URL_BYTES: usize = 2048;

/// Environment variable that turns managed mode on, `1` or `true`. Off is `0` or `false`.
pub const MANAGED_ENV: &str = "FLEETD_MANAGED";

/// Environment variable holding the enrol URL.
pub const ENROL_URL_ENV: &str = "FLEETD_ENROL_URL";

/// Environment variable holding the projected token file path.
pub const TOKEN_FILE_ENV: &str = "FLEETD_ENROL_TOKEN_FILE";

/// Where and how a managed box enrols.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedConfig {
    /// The `EnrolService` URL. `https`, or `http` for a loopback host, because the projected
    /// token and the box token travel in it. `FLEETD_ALLOW_PLAINTEXT_CREDENTIALS` is refused
    /// in managed mode.
    pub enrol_url: String,
    /// The absolute path of the projected token file.
    pub token_file: PathBuf,
}

pub(crate) type ManagedFile = (Option<bool>, Option<String>, Option<PathBuf>);

fn redacted(name: &'static str) -> Error {
    Error::InvalidValue {
        name,
        value: String::from("<redacted>"),
    }
}

fn url_is_valid(url: &str, opt_in: bool) -> bool {
    if url.is_empty() || url.len() > MAX_ENROL_URL_BYTES || !url.is_ascii() || url.contains('#') {
        return false;
    }
    let Ok(uri) = url.parse::<Uri>() else {
        return false;
    };
    let Some(authority) = uri.authority() else {
        return false;
    };
    !authority.as_str().contains('@')
        && !authority.host().is_empty()
        && uri.query().is_none()
        && uri.path() == "/"
        && credential_channel_allowed(url, opt_in)
}

/// Resolves the managed settings, `None` when the switch is off.
///
/// Env wins over the file. A managed box takes its name from `EnrolBox`, so a `box_name` is
/// refused with it.
pub(crate) fn resolve_managed(
    env: &dyn Fn(&str) -> Option<String>,
    (managed, enrol_url, token_file): ManagedFile,
    box_name: Option<&str>,
) -> Result<Option<ManagedConfig>, Error> {
    let on = match env(MANAGED_ENV).as_deref() {
        Some("1" | "true") => true,
        Some("0" | "false") => false,
        Some(_) => return Err(redacted(MANAGED_ENV)),
        None => managed.unwrap_or(false),
    };
    if !on {
        return Ok(None);
    }
    if box_name.is_some() {
        return Err(Error::Managed(
            "box_name is set; a managed box takes its name from enrolment",
        ));
    }
    let enrol_url = env(ENROL_URL_ENV)
        .or(enrol_url)
        .ok_or(Error::Managed("enrol_url is not set"))?;
    if env(ALLOW_PLAINTEXT_ENV).is_some_and(|value| !value.is_empty()) {
        return Err(Error::Managed(
            "FLEETD_ALLOW_PLAINTEXT_CREDENTIALS is not allowed in managed mode",
        ));
    }
    if !url_is_valid(&enrol_url, false) {
        return Err(redacted(ENROL_URL_ENV));
    }
    let token_file = env(TOKEN_FILE_ENV)
        .map(PathBuf::from)
        .or(token_file)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_TOKEN_FILE));
    if !token_file.is_absolute() {
        return Err(redacted(TOKEN_FILE_ENV));
    }
    Ok(Some(ManagedConfig {
        enrol_url,
        token_file,
    }))
}

/// Environment variable that turns own-box mode on, `1` or `true`. Off is `0` or `false`.
pub const OWN_BOX_ENV: &str = "FLEETD_OWN_BOX";

/// Environment variable holding the directory of the own-box code and saved token.
pub const OWN_BOX_DIR_ENV: &str = "FLEETD_OWN_BOX_DIR";

/// The own-box directory when neither [`OWN_BOX_DIR_ENV`] nor `STATE_DIRECTORY` names one.
pub const DEFAULT_OWN_BOX_DIR: &str = "/var/lib/fleetd";

/// Where and how an own box enrols (ADR-0105, ADR-0106).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnBoxConfig {
    /// Absolute directory that holds `enrol-code` before the first start and `own-box`, the
    /// saved token, after it. It is private to the fleetd user.
    pub dir: PathBuf,
    /// Waits and deadlines of the exchange and the renewal. A test shortens them.
    pub timing: Timing,
}

/// Whether `url` is a server URL an own box may send its code and token to: `https`, or `http`
/// for a loopback host, with no userinfo, path or query.
pub(crate) fn server_url_is_valid(url: &str) -> bool {
    url_is_valid(url, false)
}

/// Resolves the own-box settings, `None` when the switch is off.
///
/// Env wins over the file. An own box takes its name from the exchange, so a `box_name` is
/// refused, and it cannot also be a managed box.
pub(crate) fn resolve_own(
    env: &dyn Fn(&str) -> Option<String>,
    own_box: Option<bool>,
    box_name: Option<&str>,
    managed: bool,
) -> Result<Option<OwnBoxConfig>, Error> {
    let on = match env(OWN_BOX_ENV).as_deref() {
        Some("1" | "true") => true,
        Some("0" | "false") => false,
        Some(_) => return Err(redacted(OWN_BOX_ENV)),
        None => own_box.unwrap_or(false),
    };
    if !on {
        return Ok(None);
    }
    if managed {
        return Err(Error::OwnBox("managed mode is also on"));
    }
    if box_name.is_some() {
        return Err(Error::OwnBox(
            "box_name is set; an own box takes its name from enrolment",
        ));
    }
    let dir = env(OWN_BOX_DIR_ENV)
        .or_else(|| {
            env("STATE_DIRECTORY").and_then(|raw| {
                raw.split(':')
                    .find(|part| !part.is_empty())
                    .map(str::to_owned)
            })
        })
        .map_or_else(|| PathBuf::from(DEFAULT_OWN_BOX_DIR), PathBuf::from);
    if !dir.is_absolute() {
        return Err(redacted(OWN_BOX_DIR_ENV));
    }
    Ok(Some(OwnBoxConfig {
        dir,
        timing: crate::own_enrol::own_timing(),
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name| map.get(name).filter(|v| !v.is_empty()).cloned()
    }

    fn resolve(pairs: &[(&str, &str)]) -> Result<Option<ManagedConfig>, Error> {
        resolve_managed(&env_of(pairs), (None, None, None), None)
    }

    fn on(url: &str) -> Vec<(&str, &str)> {
        vec![(MANAGED_ENV, "1"), (ENROL_URL_ENV, url)]
    }

    #[test]
    fn off_by_default_and_by_value() {
        assert_eq!(resolve(&[]).ok(), Some(None));
        assert_eq!(resolve(&[(MANAGED_ENV, "0")]).ok(), Some(None));
        assert_eq!(resolve(&[(MANAGED_ENV, "false")]).ok(), Some(None));
        let file = (Some(false), Some("https://enrol.example".to_owned()), None);
        assert_eq!(resolve_managed(&env_of(&[]), file, None).ok(), Some(None));
    }

    #[test]
    fn a_switch_value_that_is_not_a_boolean_is_refused_without_echo() {
        for bad in ["yes", "2", "TRUE", " 1", "1\n", "on", "tru\u{e9}"] {
            let err = resolve(&[(MANAGED_ENV, bad)]).err().map(|e| e.to_string());
            let text = err.unwrap_or_default();
            assert!(text.contains("<redacted>"), "{bad:?}: {text}");
        }
    }

    #[test]
    fn the_defaults_and_both_sources() {
        let cfg = resolve(&on("https://enrol.example:7073")).ok().flatten();
        assert_eq!(
            cfg,
            Some(ManagedConfig {
                enrol_url: "https://enrol.example:7073".to_owned(),
                token_file: PathBuf::from(DEFAULT_TOKEN_FILE),
            })
        );
        let file = (
            Some(true),
            Some("https://file.example".to_owned()),
            Some(PathBuf::from("/f/token")),
        );
        let from_file = resolve_managed(&env_of(&[]), file.clone(), None)
            .ok()
            .flatten();
        assert_eq!(
            from_file.map(|c| (c.enrol_url, c.token_file)),
            Some(("https://file.example".to_owned(), PathBuf::from("/f/token")))
        );
        let env = env_of(&[
            (ENROL_URL_ENV, "https://env.example"),
            (TOKEN_FILE_ENV, "/e/token"),
        ]);
        let from_env = resolve_managed(&env, file, None).ok().flatten();
        assert_eq!(
            from_env.map(|c| (c.enrol_url, c.token_file)),
            Some(("https://env.example".to_owned(), PathBuf::from("/e/token")))
        );
    }

    #[test]
    fn a_missing_url_is_refused() {
        let err = resolve(&[(MANAGED_ENV, "1")]).err().map(|e| e.to_string());
        assert_eq!(err.as_deref(), Some("managed mode: enrol_url is not set"));
    }

    #[test]
    fn a_box_name_is_refused_in_managed_mode() {
        let err = resolve_managed(
            &env_of(&on("https://enrol.example")),
            (None, None, None),
            Some("alpha"),
        )
        .err()
        .map(|e| e.to_string());
        let text = err.unwrap_or_default();
        assert!(text.starts_with("managed mode: box_name"), "{text}");
        assert!(!text.contains("alpha"), "{text}");
    }

    #[test]
    fn hostile_urls_are_refused_without_echo() {
        let long = format!("https://{}.example", "a".repeat(MAX_ENROL_URL_BYTES));
        let cases = [
            "enrol.example",
            "ftp://enrol.example",
            "https://",
            "https://user@enrol.example",
            "https://user:pw@enrol.example",
            "https://enrol.example@evil.example",
            "https://enrol.example/path",
            "https://enrol.example/?q=1",
            "https://enrol.example#frag",
            "https://enrol .example",
            "https://enrol.example\r\nx-evil: 1",
            "https://enrol.example\n",
            "https://enrol.example\u{85}",
            "https://enrol.example\u{2028}",
            "https://enrol\\.example",
            "https://[::1",
            "https://h\u{f4}st.example",
            "https://enrol.example\0",
            " https://enrol.example",
            "https://enrol.example ",
            "http://enrol.example",
            "http://enrol.example:7073",
            "HTTP://enrol.example",
            long.as_str(),
        ];
        for bad in cases {
            let err = resolve(&on(bad)).err().map(|e| e.to_string());
            let text = err.unwrap_or_else(|| format!("accepted {bad:?}"));
            assert!(text.contains("<redacted>"), "{bad:?}: {text}");
            assert!(!text.contains("example"), "{bad:?}: {text}");
        }
    }

    #[test]
    fn an_empty_url_counts_as_unset() {
        let text = resolve(&on("")).err().map(|e| e.to_string());
        assert_eq!(text.as_deref(), Some("managed mode: enrol_url is not set"));
    }

    #[test]
    fn good_urls_are_accepted() {
        for good in [
            "https://enrol.example",
            "https://enrol.example/",
            "https://enrol.example:7073",
            "https://[2001:db8::1]:7073",
            "http://127.0.0.1:7073",
            "http://localhost:7073",
            "http://[::1]:7073",
        ] {
            assert!(resolve(&on(good)).is_ok_and(|c| c.is_some()), "{good}");
        }
    }

    #[test]
    fn plaintext_off_loopback_is_refused_and_so_is_the_opt_in() {
        let url = "http://fleet-server.svc:7073";
        assert!(resolve(&on(url)).is_err());
        for opt in ["0", "1", "true", "yes", "11"] {
            for target in [url, "https://enrol.example", "http://127.0.0.1:7073"] {
                let mut pairs = on(target);
                pairs.push((ALLOW_PLAINTEXT_ENV, opt));
                let text = resolve(&pairs).err().map(|e| e.to_string());
                assert_eq!(
                    text.as_deref(),
                    Some(
                        "managed mode: FLEETD_ALLOW_PLAINTEXT_CREDENTIALS is not allowed in managed mode"
                    ),
                    "{opt:?} {target}"
                );
            }
        }
    }

    #[test]
    fn a_relative_or_hostile_token_file_is_refused_without_echo() {
        for bad in ["token", "./token", "run/box-enrol/token", "../token"] {
            let mut pairs = on("https://enrol.example");
            pairs.push((TOKEN_FILE_ENV, bad));
            let text = resolve(&pairs)
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(text.contains("<redacted>"), "{bad:?}: {text}");
            assert!(!text.contains("token\""), "{bad:?}: {text}");
        }
    }

    fn own(
        pairs: &[(&str, &str)],
        box_name: Option<&str>,
        managed: bool,
    ) -> Result<Option<OwnBoxConfig>, Error> {
        resolve_own(&env_of(pairs), None, box_name, managed)
    }

    #[test]
    fn own_mode_is_off_by_default_and_takes_the_state_directory() {
        assert_eq!(own(&[], None, false).ok(), Some(None));
        let dir = own(
            &[(OWN_BOX_ENV, "1"), ("STATE_DIRECTORY", "/var/lib/x:/y")],
            None,
            false,
        )
        .ok()
        .flatten()
        .map(|c| c.dir);
        assert_eq!(dir, Some(PathBuf::from("/var/lib/x")));
        let default = own(&[(OWN_BOX_ENV, "true")], None, false)
            .ok()
            .flatten()
            .map(|c| c.dir);
        assert_eq!(default, Some(PathBuf::from(DEFAULT_OWN_BOX_DIR)));
    }

    #[test]
    fn own_mode_refuses_a_name_a_managed_box_and_a_relative_dir_without_echo() {
        let on = [(OWN_BOX_ENV, "1")];
        let named = own(&on, Some("alpha"), false)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(named.starts_with("own box mode: box_name"), "{named}");
        assert!(!named.contains("alpha"), "{named}");
        let both = own(&on, None, true).err().map(|e| e.to_string());
        assert_eq!(
            both.as_deref(),
            Some("own box mode: managed mode is also on")
        );
        let relative = own(
            &[(OWN_BOX_ENV, "1"), (OWN_BOX_DIR_ENV, "rel/dir")],
            None,
            false,
        )
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
        assert!(
            relative.contains("<redacted>") && !relative.contains("rel/dir"),
            "{relative}"
        );
        let bad = own(&[(OWN_BOX_ENV, "yes")], None, false)
            .err()
            .map(|e| e.to_string());
        assert!(bad.is_some_and(|text| text.contains("<redacted>")));
    }
}
