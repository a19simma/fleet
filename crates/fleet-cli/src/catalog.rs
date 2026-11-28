//! The `fleet user cap` commands.

use std::io::Write;

use crate::trace::TracedChannel;
use clap::Subcommand;
use fleet_proto::v1::fleet_capability_admin_client::FleetCapabilityAdminClient;
use fleet_proto::v1::{
    GrantCapabilityRequest, ListCapabilitiesRequest, RevokeCapabilityRequest, UserCapability,
};
use tonic::service::interceptor::InterceptedService;

use super::{Bearer, CliError, MAX_DECODE_BYTES, Resolution, Scrub, bearer, open_channel};

/// A `FleetCapabilityAdmin` client carrying the bearer token.
pub(crate) type CapabilityClient =
    FleetCapabilityAdminClient<InterceptedService<TracedChannel, Bearer>>;

/// A `fleet user` area.
#[derive(Debug, Subcommand)]
pub enum UserArea {
    /// Grant, revoke and list the capabilities of a user. Admin only.
    Cap {
        /// The capability action.
        #[command(subcommand)]
        action: CapAction,
    },
}

/// A `fleet user cap` action.
#[derive(Debug, Subcommand)]
pub enum CapAction {
    /// List the capabilities a user holds, in the order the server returns them.
    List {
        /// User id.
        user: u64,
    },
    /// Grant a capability to a user.
    Grant {
        /// User id.
        user: u64,
        /// Capability name, such as `profile:tools`.
        capability: String,
    },
    /// Revoke a capability from a user.
    Revoke {
        /// User id.
        user: u64,
        /// Capability name, such as `profile:tools`.
        capability: String,
    },
}

async fn connect(
    env: &Resolution,
    timeouts: bool,
) -> Result<(TracedChannel, Bearer, Scrub), CliError> {
    let resolved = env.as_ref().map_err(Clone::clone)?;
    let config = &resolved.config;
    if let Some(warning) = config.token_warning() {
        let _ = writeln!(std::io::stderr(), "fleet: warning: {warning}");
    }
    let channel = open_channel(config, timeouts, &resolved.trace).await?;
    Ok((channel, bearer(config)?, resolved.scrub.clone()))
}

async fn capability(
    env: &Resolution,
    timeouts: bool,
) -> Result<(CapabilityClient, Scrub), CliError> {
    let (channel, token, scrub) = connect(env, timeouts).await?;
    let client = FleetCapabilityAdminClient::with_interceptor(channel, token)
        .max_decoding_message_size(MAX_DECODE_BYTES);
    Ok((client, scrub))
}

fn write_capability(
    out: &mut impl Write,
    scrub: &Scrub,
    row: &UserCapability,
) -> std::io::Result<()> {
    writeln!(
        out,
        "{}\t{}\t{}\t{}",
        row.user_id,
        scrub.ident(&row.capability),
        row.granted_by,
        row.granted_at_ms,
    )
}

/// Runs a `fleet user` area.
///
/// `list` and `grant` print one `user, capability, granted_by, granted_at_ms` row per
/// capability, tab separated, in the order the server returns them. `revoke` prints
/// `revoked` or `not held`, a tab, the user id and the capability. The acting admin is the
/// caller's token.
///
/// # Errors
/// Returns [`CliError::Io`] when the output cannot be written and [`CliError::Rpc`] for a
/// server refusal such as `admin required`, an unknown user or an unknown capability.
pub(crate) async fn run_user(
    area: UserArea,
    env: &Resolution,
    timeouts: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let UserArea::Cap { action } = area;
    let (mut client, scrub) = capability(env, timeouts).await?;
    match action {
        CapAction::List { user } => {
            let reply = client
                .list_capabilities(ListCapabilitiesRequest { user_id: user })
                .await?
                .into_inner();
            for row in &reply.capabilities {
                write_capability(out, &scrub, row)?;
            }
        }
        CapAction::Grant { user, capability } => {
            let row = client
                .grant_capability(GrantCapabilityRequest {
                    user_id: user,
                    capability,
                })
                .await?
                .into_inner();
            write_capability(out, &scrub, &row)?;
        }
        CapAction::Revoke { user, capability } => {
            let reply = client
                .revoke_capability(RevokeCapabilityRequest {
                    user_id: user,
                    capability: capability.clone(),
                })
                .await?
                .into_inner();
            let verdict = if reply.removed { "revoked" } else { "not held" };
            writeln!(out, "{verdict}\t{user}\t{}", scrub.ident(&capability))?;
        }
    }
    Ok(())
}
