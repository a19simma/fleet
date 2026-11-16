//! `push --all` and `pull --all`: run the single-item push or pull once per Profile, print one
//! fixed line per failed item and go on.
//!
//! A failed item prints `failed <label>: <fixed message>`. The label is a validated local ref
//! name, or `#<position>` for a listed server name that is not one, so no server text reaches
//! the output. The command then fails with [`PARTIAL`] under the highest exit code of its items.

use std::io::Write;

use fleet_proto::v1::{ListProfilesRequest, ProfileSummary};

use super::pull::{self, Item, PullArgs};
use crate::CliError;
use crate::profile::ProfilesClient;
use crate::profile::local::{self, LocalEnv};
use crate::profile_store::Store;

/// The command error after `--all` reported at least one failed item.
pub const PARTIAL: &str = "one or more profiles failed: see the lines above";
/// Exit 5: the server profile list repeats a page or passes [`MAX_PULL_PAGES`].
pub const LIST_REFUSED: &str =
    "refused: the server profile list repeats a page or exceeds the page limit";
/// Exit 5: a listed server name is not a valid or free local profile name.
pub const PULL_NAME: &str = "refused: the server profile name is not a valid local profile name";
/// Most `ListProfiles` pages `pull --all` follows.
pub const MAX_PULL_PAGES: usize = 5_000;
/// Profiles asked for per `ListProfiles` call.
const PULL_PAGE: u32 = 200;

/// The worst exit code among the failed items of one `--all` run.
#[derive(Debug, Default)]
pub(crate) struct Failures {
    worst: Option<u8>,
}

impl Failures {
    /// Prints `failed <label>: <error>` and records the error's exit code.
    pub(crate) fn report(
        &mut self,
        out: &mut impl Write,
        label: &str,
        error: &CliError,
    ) -> Result<(), CliError> {
        writeln!(out, "failed {label}: {error}")?;
        let code = error.exit_code();
        self.worst = Some(self.worst.map_or(code, |worst| worst.max(code)));
        Ok(())
    }

    /// `Ok` when no item failed, else [`PARTIAL`] under the highest item exit code.
    pub(crate) fn finish(self) -> Result<(), CliError> {
        match self.worst {
            None => Ok(()),
            Some(5) => Err(CliError::Content(PARTIAL)),
            Some(4) => Err(CliError::Conflict(PARTIAL)),
            Some(_) => Err(CliError::Refused(PARTIAL)),
        }
    }
}

/// Opens the store `pull --all` writes to. Nothing is sent.
///
/// # Errors
///
/// Returns [`CliError::Content`] for a store that fails verification.
pub fn prepare(args: &PullArgs, env: &LocalEnv) -> Result<Store, CliError> {
    local::open_refs(args.store.as_deref(), env).map(|(store, _)| store)
}

async fn list(client: &ProfilesClient) -> Result<Vec<ProfileSummary>, CliError> {
    let mut all = Vec::new();
    let mut after_name: Option<String> = None;
    for _ in 0..MAX_PULL_PAGES {
        let page = client
            .clone()
            .list_profiles(ListProfilesRequest {
                limit: PULL_PAGE,
                after_name: after_name.clone(),
            })
            .await
            .map_err(|s| pull::status_refusal(s.code()))?
            .into_inner()
            .profiles;
        let Some(last) = page.last() else {
            return Ok(all);
        };
        if after_name.as_ref().is_some_and(|prev| last.name <= *prev) {
            return Err(CliError::Content(LIST_REFUSED));
        }
        after_name = Some(last.name.clone());
        all.extend(page);
    }
    Err(CliError::Content(LIST_REFUSED))
}

/// `fleet profile pull --all`: lists every Profile the token can read, then pulls the latest
/// version of each into the local ref of the same name with the single-item pull. A refused
/// listing pulls nothing.
pub(crate) async fn pull_all(
    client: ProfilesClient,
    server_url: &str,
    store: &Store,
    dry_run: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let listed = list(&client).await?;
    let mut failures = Failures::default();
    for (index, summary) in listed.iter().enumerate() {
        let local = match local::parse_ref(&summary.name) {
            Ok(name) if !local::is_reserved(&name) => name,
            _ => {
                let label = format!("#{}", index + 1);
                failures.report(out, &label, &CliError::Content(PULL_NAME))?;
                continue;
            }
        };
        let item = Item {
            server: &summary.name,
            version: None,
            local: &local,
            store,
            pin: None,
            provenance: pull::PROVENANCE,
        };
        if let Err(error) = pull::fetch(client.clone(), server_url, &item, dry_run, out).await {
            failures.report(out, local.as_str(), &error)?;
        }
    }
    failures.finish()
}
