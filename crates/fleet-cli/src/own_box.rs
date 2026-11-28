//! `fleet box own add|list|remove` for boxes on the User's own hardware (ADR-0105, ADR-0106).
//!
//! Every server-supplied field prints through [`Scrub`]. A refusal prints fixed text and never a
//! server message or an input. All three actions need a per-user API token. `add` prints the
//! one-time enrol code once, with the command that redeems it on the box.

use std::io::Write;

use crate::trace::TracedChannel;
use clap::Subcommand;
use fleet_core::stamp::utc_stamp;
use fleet_proto::v1::fleet_own_box_client::FleetOwnBoxClient;
use fleet_proto::v1::{
    AddOwnBoxRequest, ListMyBoxesRequest, ListOwnBoxesRequest, OwnBoxInfo, OwnBoxState,
    RemoveOwnBoxRequest,
};
use tonic::service::interceptor::InterceptedService;
use tonic::{Code, Status};

use super::{Bearer, CliError, Scrub};

/// A `FleetOwnBox` client carrying the bearer token.
pub(crate) type OwnBoxClient = FleetOwnBoxClient<InterceptedService<TracedChannel, Bearer>>;

const HEADER: &str = "name\tlabel\tstate\tlast_seen\tversion\ttoken_expires";

/// Seconds since the last heartbeat after which an enrolled own box counts as offline.
pub(crate) const OFFLINE_AFTER_SECS: i64 = 120;

/// A `fleet box own` action.
#[derive(Debug, Subcommand)]
pub enum OwnBoxAction {
    /// Create an enrol code for a new own box and print the command that redeems it.
    Add {
        /// A short label for the box, at most 64 characters.
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        label: Option<String>,
    },
    /// List your own boxes: name, label, state, last heartbeat, version and token expiry.
    List,
    /// Remove an own box you own. Its token is revoked and the box disappears.
    Remove {
        /// The box name, as listed.
        #[arg(allow_hyphen_values = true)]
        name: String,
    },
}

pub(crate) fn refuse(status: &Status) -> CliError {
    CliError::Refused(match status.code() {
        Code::PermissionDenied => "a per-user API token is required to manage your own boxes",
        Code::ResourceExhausted => "too many pending codes or own boxes, remove one or wait",
        Code::NotFound => "you have no such own box",
        Code::InvalidArgument => "the box name or label is invalid",
        Code::Unauthenticated => "the server refused the token",
        Code::Unavailable => "the server is unavailable",
        _ => "the request failed",
    })
}

fn state_name(info: &OwnBoxInfo) -> &'static str {
    match OwnBoxState::try_from(info.state) {
        Ok(OwnBoxState::Pending) => "pending",
        Ok(OwnBoxState::Enrolled) => "enrolled",
        Ok(OwnBoxState::Revoked) => "revoked",
        _ => "unknown",
    }
}

fn stamp(seconds: Option<i64>) -> String {
    seconds
        .and_then(|s| u64::try_from(s).ok())
        .map_or_else(|| "-".to_owned(), |s| utc_stamp(s.saturating_mul(1000)))
}

fn row(scrub: &Scrub, info: &OwnBoxInfo) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}",
        scrub.ident(&info.box_name),
        scrub.ident(&info.label),
        state_name(info),
        stamp(info.last_seen_at_unix),
        info.fleetd_version
            .as_deref()
            .map_or_else(|| "-".to_owned(), |v| scrub.ident(v)),
        stamp(info.token_expires_at_unix),
    )
}

/// Creates an enrol code and prints the box name, the expiry and the redeem command.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn add(
    client: &mut OwnBoxClient,
    scrub: &Scrub,
    server: &str,
    label: Option<String>,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .add_own_box(AddOwnBoxRequest {
            label: label.unwrap_or_default(),
        })
        .await
        .map_err(|s| refuse(&s))?
        .into_inner();
    writeln!(
        out,
        "box {} expires {}",
        scrub.ident(&reply.box_name),
        stamp(Some(reply.code_expires_at_unix))
    )?;
    writeln!(out, "run on the box, once:")?;
    writeln!(
        out,
        "sudo fleetd enrol-own --server {} --code {}",
        scrub.ident(server),
        scrub.ident(&reply.code)
    )?;
    Ok(())
}

/// Prints the caller's own boxes.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn list(
    client: &mut OwnBoxClient,
    scrub: &Scrub,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let reply = client
        .list_own_boxes(ListOwnBoxesRequest {})
        .await
        .map_err(|s| refuse(&s))?
        .into_inner();
    writeln!(out, "{HEADER}")?;
    for info in &reply.boxes {
        writeln!(out, "{}", row(scrub, info))?;
    }
    Ok(())
}

/// Removes an own box of the caller.
///
/// # Errors
///
/// Returns [`CliError::Refused`] with fixed text for a server refusal and [`CliError::Io`] when
/// writing fails.
pub(crate) async fn remove(
    client: &mut OwnBoxClient,
    scrub: &Scrub,
    name: &str,
    out: &mut impl Write,
) -> Result<(), CliError> {
    client
        .remove_own_box(RemoveOwnBoxRequest {
            box_name: name.to_owned(),
        })
        .await
        .map_err(|s| refuse(&s))?;
    writeln!(out, "removed {}", scrub.ident(name))?;
    Ok(())
}

/// Whether every own box of the caller is offline and no other box could take the Job.
///
/// A box counts only when enrolled. A Job with no Claude login runs on a shared box, so the
/// caller passes `needs_own` as false and gets no warning.
pub(crate) fn only_eligible_offline(
    boxes: &[OwnBoxInfo],
    now_secs: i64,
    needs_own: bool,
    has_managed: bool,
) -> bool {
    if !needs_own || has_managed {
        return false;
    }
    let enrolled: Vec<&OwnBoxInfo> = boxes
        .iter()
        .filter(|b| b.state == i32::from(OwnBoxState::Enrolled))
        .collect();
    !enrolled.is_empty()
        && enrolled.iter().all(|b| {
            b.last_seen_at_unix
                .is_none_or(|seen| now_secs.saturating_sub(seen) > OFFLINE_AFTER_SECS)
        })
}

/// Fixed text printed on stderr after a submit when [`only_eligible_offline`] holds.
pub(crate) const OFFLINE_WARNING: &str =
    "warning: your own boxes are all offline, the Job stays QUEUED until one reconnects";

fn now_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Warns on `err` after a submit that stays queued because every own box is offline.
///
/// Best effort: a failed lookup prints nothing, since the Job is already stored.
pub(crate) async fn warn_if_offline(
    own: &mut OwnBoxClient,
    managed: &mut crate::box_cmd::MyBoxClient,
    needs_own: bool,
    err: &mut impl Write,
) {
    if !needs_own {
        return;
    }
    let Ok(reply) = own.list_own_boxes(ListOwnBoxesRequest {}).await else {
        return;
    };
    let has_managed = managed
        .list_my_boxes(ListMyBoxesRequest {})
        .await
        .map_or(true, |listed| !listed.into_inner().boxes.is_empty());
    if only_eligible_offline(
        &reply.into_inner().boxes,
        now_secs(),
        needs_own,
        has_managed,
    ) {
        let _ = writeln!(err, "{OFFLINE_WARNING}");
    }
}

#[cfg(test)]
mod tests {
    //! The offline warning rule of `fleet submit`.

    use super::*;

    fn info(state: OwnBoxState, seen: Option<i64>) -> OwnBoxInfo {
        OwnBoxInfo {
            state: state.into(),
            last_seen_at_unix: seen,
            ..OwnBoxInfo::default()
        }
    }

    #[test]
    fn the_warning_needs_every_enrolled_box_offline_and_no_other_box() {
        let online = info(OwnBoxState::Enrolled, Some(1000));
        let stale = info(OwnBoxState::Enrolled, Some(1000 - OFFLINE_AFTER_SECS - 1));
        let never = info(OwnBoxState::Enrolled, None);
        let revoked = info(OwnBoxState::Revoked, None);
        assert!(only_eligible_offline(
            &[stale.clone(), never],
            1000,
            true,
            false
        ));
        assert!(only_eligible_offline(
            &[stale.clone(), revoked.clone()],
            1000,
            true,
            false
        ));
        assert!(!only_eligible_offline(
            &[stale.clone(), online],
            1000,
            true,
            false
        ));
        assert!(!only_eligible_offline(
            std::slice::from_ref(&stale),
            1000,
            false,
            false
        ));
        assert!(!only_eligible_offline(&[stale], 1000, true, true));
        assert!(!only_eligible_offline(&[revoked], 1000, true, false));
        assert!(!only_eligible_offline(&[], 1000, true, false));
    }
}
