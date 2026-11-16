//! `push --all` and `pull --all`: run the single-item push or pull once per Profile, print one
//! fixed line per failed item and go on.
//!
//! A failed item prints `failed <label>: <fixed message>`. The label is a validated local ref
//! name, or `#<position>` for a listed server name that is not one, so no server text reaches
//! the output. The command then fails with [`PARTIAL`] under the highest exit code of its items.
//!
//! `pull --all` refreshes only refs with pull provenance, which no local verb edits in place.
//! It skips every other ref of a listed name and prints `skipped <name>: local` or `batch`.

use std::io::Write;

use fleet_proto::MAX_PULL_PROFILES;
use fleet_proto::v1::{ListProfilesRequest, ProfileSummary};

use super::batch;
use super::pull::{self, Item, PullArgs};
use crate::CliError;
use crate::profile::ProfilesClient;
use crate::profile::local::{self, LocalEnv};
use crate::profile_store::{RefEntry, Store};

/// The command error after `--all` reported at least one failed item.
pub const PARTIAL: &str = "one or more profiles failed: see the lines above";
/// Exit 5: the server profile list repeats a page or passes [`MAX_PULL_PAGES`].
pub const LIST_REFUSED: &str =
    "refused: the server profile list repeats a page or exceeds the page limit";
/// Exit 5: a `ListProfiles` page holds more Profiles than asked for.
pub const PAGE_OVERSIZED: &str = "refused: a server profile list page is longer than asked for";
/// Exit 5: the server lists more than [`MAX_PULL_PROFILES`] Profiles.
pub const TOO_MANY_PROFILES: &str = "refused: the server lists more profiles than one pull reads";
/// Exit 5: a listed server name is not a valid or free local profile name.
pub const PULL_NAME: &str = "refused: the server profile name is not a valid local profile name";
/// Most `ListProfiles` pages `pull --all` follows.
pub const MAX_PULL_PAGES: usize = 5_000;
/// Profiles asked for per `ListProfiles` call; equal to [`fleet_proto::PULL_PAGE`].
const PULL_PAGE: u32 = 200;

/// The bounds one `pull --all` listing runs under.
#[derive(Debug, Clone, Copy)]
struct Caps {
    page: u32,
    max_pages: usize,
    max_profiles: usize,
}

const CAPS: Caps = Caps {
    page: PULL_PAGE,
    max_pages: MAX_PULL_PAGES,
    max_profiles: MAX_PULL_PROFILES,
};

/// One `ListProfiles` call.
trait Pages: Sync {
    fn page(
        &self,
        request: ListProfilesRequest,
    ) -> impl Future<Output = Result<Vec<ProfileSummary>, CliError>> + Send;
}

impl Pages for ProfilesClient {
    fn page(
        &self,
        request: ListProfilesRequest,
    ) -> impl Future<Output = Result<Vec<ProfileSummary>, CliError>> + Send {
        let mut client = self.clone();
        async move {
            client
                .list_profiles(request)
                .await
                .map(|reply| reply.into_inner().profiles)
                .map_err(|s| pull::status_refusal(s.code()))
        }
    }
}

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
            Some(2) => Err(CliError::Usage(PARTIAL.into())),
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

async fn list(pages: &impl Pages, caps: Caps) -> Result<Vec<ProfileSummary>, CliError> {
    let mut all = Vec::new();
    let mut after_name: Option<String> = None;
    for _ in 0..caps.max_pages {
        let page = pages
            .page(ListProfilesRequest {
                limit: caps.page,
                after_name: after_name.clone(),
            })
            .await?;
        if page.len() > caps.page as usize {
            return Err(CliError::Content(PAGE_OVERSIZED));
        }
        let Some(last) = page.last() else {
            return Ok(all);
        };
        if after_name.as_ref().is_some_and(|prev| last.name <= *prev) {
            return Err(CliError::Content(LIST_REFUSED));
        }
        if all.len() + page.len() > caps.max_profiles {
            return Err(CliError::Content(TOO_MANY_PROFILES));
        }
        after_name = Some(last.name.clone());
        all.extend(page);
    }
    Err(CliError::Content(LIST_REFUSED))
}

fn skip_reason(entry: &RefEntry) -> Option<&'static str> {
    if entry.provenance == pull::PROVENANCE {
        None
    } else if entry.provenance.starts_with(batch::PROVENANCE_PREFIX) {
        Some("batch")
    } else {
        Some("local")
    }
}

/// `fleet profile pull --all`: lists every Profile the token can read, then pulls the latest
/// version of each into the local ref of the same name with the single-item pull. A ref with
/// pull provenance moves to the verified server version; any other ref of that name is skipped
/// and fetched not at all. A refused listing pulls nothing.
pub(crate) async fn pull_all(
    client: ProfilesClient,
    server_url: &str,
    store: &Store,
    dry_run: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let listed = list(&client, CAPS).await?;
    let refs = store.read_refs().map_err(local::store_error)?;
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
        if let Some(reason) = refs.get(&local).and_then(skip_reason) {
            writeln!(out, "skipped {}: {reason}", local.as_str())?;
            continue;
        }
        let item = Item {
            server: &summary.name,
            version: None,
            local: &local,
            store,
            pin: None,
            provenance: pull::PROVENANCE,
            refresh: true,
        };
        if let Err(error) = pull::fetch(client.clone(), server_url, &item, dry_run, out).await {
            failures.report(out, local.as_str(), &error)?;
        }
    }
    failures.finish()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    struct Fake {
        pages: Vec<Vec<&'static str>>,
        asked: Mutex<Vec<ListProfilesRequest>>,
    }

    impl Fake {
        fn new(pages: Vec<Vec<&'static str>>) -> Self {
            Self {
                pages,
                asked: Mutex::default(),
            }
        }

        fn calls(&self) -> usize {
            self.asked.lock().map(|a| a.len()).unwrap_or_default()
        }
    }

    impl Pages for Fake {
        fn page(
            &self,
            request: ListProfilesRequest,
        ) -> impl Future<Output = Result<Vec<ProfileSummary>, CliError>> + Send {
            let index = self.asked.lock().map_or(0, |mut asked| {
                asked.push(request);
                asked.len() - 1
            });
            let page = self.pages.get(index).cloned().unwrap_or_default();
            std::future::ready(Ok(page
                .into_iter()
                .map(|name| ProfileSummary {
                    name: name.to_owned(),
                    latest_version: 1,
                    ..ProfileSummary::default()
                })
                .collect()))
        }
    }

    const SHRUNK: Caps = Caps {
        page: 2,
        max_pages: 10,
        max_profiles: 3,
    };

    fn names(listed: &[ProfileSummary]) -> Vec<&str> {
        listed.iter().map(|p| p.name.as_str()).collect()
    }

    #[tokio::test]
    async fn a_page_one_over_the_shrunk_page_cap_is_refused() {
        let fake = Fake::new(vec![vec!["a", "b", "c"]]);
        let result = list(&fake, SHRUNK).await;
        assert_eq!(
            result.err().map(|e| (e.exit_code(), e.to_string())),
            Some((5, PAGE_OVERSIZED.to_owned()))
        );
        assert_eq!(fake.calls(), 1);
    }

    #[tokio::test]
    async fn control_a_page_at_the_shrunk_page_cap_is_listed() -> Result<(), CliError> {
        let fake = Fake::new(vec![vec!["a", "b"]]);
        let listed = list(&fake, SHRUNK).await?;
        assert_eq!(names(&listed), ["a", "b"]);
        let limits: Vec<u32> = fake
            .asked
            .lock()
            .map(|a| a.iter().map(|r| r.limit).collect())
            .unwrap_or_default();
        assert_eq!(limits, [2, 2]);
        Ok(())
    }

    #[tokio::test]
    async fn one_profile_over_the_shrunk_profile_cap_stops_the_listing() {
        let fake = Fake::new(vec![vec!["a", "b"], vec!["c", "d"], vec!["e"]]);
        let result = list(&fake, SHRUNK).await;
        assert_eq!(
            result.err().map(|e| (e.exit_code(), e.to_string())),
            Some((5, TOO_MANY_PROFILES.to_owned()))
        );
        assert_eq!(fake.calls(), 2);
    }

    #[tokio::test]
    async fn control_a_list_at_the_shrunk_profile_cap_is_listed() -> Result<(), CliError> {
        let fake = Fake::new(vec![vec!["a", "b"], vec!["c"]]);
        let listed = list(&fake, SHRUNK).await?;
        assert_eq!(names(&listed), ["a", "b", "c"]);
        assert_eq!(fake.calls(), 3);
        Ok(())
    }

    #[test]
    fn the_shipped_caps_are_the_shared_constants() {
        assert_eq!(CAPS.page, fleet_proto::PULL_PAGE);
        assert_eq!(CAPS.max_profiles, MAX_PULL_PROFILES);
    }

    #[test]
    fn finish_keeps_the_worst_code_of_2_and_1() -> Result<(), CliError> {
        let mut failures = Failures::default();
        let mut out = Vec::new();
        failures.report(&mut out, "a", &CliError::Usage("x".into()))?;
        failures.report(&mut out, "b", &CliError::Refused("y"))?;
        let error = failures.finish().err();
        assert_eq!(error.as_ref().map(CliError::exit_code), Some(2));
        assert_eq!(error.map(|e| e.to_string()), Some(PARTIAL.to_owned()));
        Ok(())
    }

    #[test]
    fn one_item_failing_with_exit_2_ends_as_a_usage_partial() -> Result<(), CliError> {
        let mut failures = Failures::default();
        let mut out = Vec::new();
        failures.report(&mut out, "a", &CliError::Usage("x".into()))?;
        let error = failures.finish().err();
        assert!(matches!(&error, Some(CliError::Usage(text)) if text == PARTIAL));
        assert_eq!(error.as_ref().map(CliError::exit_code), Some(2));
        Ok(())
    }
}
