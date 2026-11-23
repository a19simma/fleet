//! The login fan-out switch from `FLEET_LOGIN_FANOUT` (ADR-0121).

use super::ConfigError;

/// Variable that turns the interactive login fan-out on (`on`) or off (`off`, the default). It
/// needs the Box shell, since the broker moves the credential through shell sessions.
pub const LOGIN_FANOUT_VAR: &str = "FLEET_LOGIN_FANOUT";

/// Reads `FLEET_LOGIN_FANOUT`: unset, empty or `off` is off, `on` is on.
///
/// # Errors
///
/// [`ConfigError::Invalid`] naming the variable for any other value, and for `on` while the
/// Box shell is off.
pub(super) fn resolve(
    lookup: &impl Fn(&str) -> Option<String>,
    shell_on: bool,
) -> Result<bool, ConfigError> {
    match lookup(LOGIN_FANOUT_VAR)
        .filter(|v| !v.is_empty())
        .as_deref()
    {
        None | Some("off") => Ok(false),
        Some("on") if shell_on => Ok(true),
        Some("on") => Err(ConfigError::Invalid {
            var: LOGIN_FANOUT_VAR,
            reason: "requires FLEET_BOX_SHELL".to_owned(),
        }),
        Some(_) => Err(ConfigError::Invalid {
            var: LOGIN_FANOUT_VAR,
            reason: "must be off or on".to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fanout_is_off_by_default_and_needs_the_shell_to_turn_on() {
        let lookup = |value: &'static str| move |_: &str| Some(value.to_owned());
        assert_eq!(resolve(&|_: &str| None, true), Ok(false));
        assert_eq!(resolve(&lookup("off"), false), Ok(false));
        assert_eq!(resolve(&lookup("on"), true), Ok(true));
        for (value, shell_on) in [("on", false), ("ON", true), ("true", true), ("1", true)] {
            assert!(matches!(
                resolve(&lookup(value), shell_on),
                Err(ConfigError::Invalid {
                    var: LOGIN_FANOUT_VAR,
                    ..
                })
            ));
        }
    }
}
