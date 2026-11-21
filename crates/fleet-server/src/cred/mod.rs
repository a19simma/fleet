//! Credentials, users and capabilities.
//!
//! Sealing of secrets at rest and the credential store (ADR-0040), credential kinds and shapes
//! with GitHub token verification (ADR-0043), the `FleetCredentials` handlers (`api`), the
//! GitHub App lane (ADR-0058: key and JWT in `app_jwt`, mint client in `app_mint`, allowlists
//! in `app_policy`, mint audit rows in `store`), users, API tokens and the setup code
//! (ADR-0042: `users`, `password`, `limiter`), per-user capabilities (`capability`), the
//! `FleetRepos` handlers (`repo_api`, `repo_store`, `repo_limit`), the Claude login registry
//! (ADR-0094: `logins`) and the `admin` subcommand.

pub mod admin;
pub mod api;
pub mod app_jwt;
pub mod app_mint;
pub mod app_policy;
pub mod capability;
pub mod cli_login;
pub mod clock;
pub mod forge_verify;
#[cfg(test)]
mod forge_verify_tests;
pub mod github;
pub mod https;
pub mod limit;
pub mod limiter;
pub mod logins;
pub mod password;
pub mod pinned;
pub mod release;
pub mod repo_api;
pub mod repo_fake;
#[cfg(test)]
mod repo_forgejo_tests;
pub mod repo_limit;
pub mod repo_store;
pub mod repo_verify;
pub mod seal;
pub mod store;
#[cfg(test)]
mod store_app_tests;
pub mod users;

pub use api::CredentialService;
pub use repo_api::RepoService;
pub use seal::{Aad, FileSealer, KeyRingError, SealError, Sealed, Sealer};
pub use users::{NewApiToken, SetupRedemption, UserError, Users};
