//! Domain types shared by fleetd, the server and the CLI.
//!
//! This crate performs no IO. Callers supply the clock, entropy and identity.

pub mod ask;
pub mod box_backup;
pub mod box_facts;
pub mod box_log;
mod box_name;
pub mod box_token;
pub mod capability;
pub mod catalog;
pub mod credential;
mod ct;
pub mod derived;
mod envelope;
pub mod environment;
mod error;
pub mod forge;
pub mod graph;
pub mod host;
mod id;
pub mod image_meta;
pub mod layer;
pub mod limit;
pub mod login;
pub mod model_allowlist;
mod normalize;
/// Profile content, its hash, and the local-write path guard in [`profile::local_path`].
pub mod profile;
mod redact;
pub mod repo;
pub mod shell;
pub mod stamp;
pub mod text;
pub mod timing;
pub mod tools;
pub mod transcript;
mod validate;

pub use box_name::{
    BAD_CUSTOM_NAME_TEXT, BOX_CAP_TEXT, BOX_NAME_REQUIRED_PREFIX, BoxName, MAX_BOXES_PER_USER,
    MAX_CUSTOM_NAME_BYTES, NAME_TAKEN_TEXT, box_name_required_text,
};
pub use credential::GITHUB_INSTALLATION_TOKEN_PREFIX;
pub use ct::constant_time_eq;
pub use derived::{DerivedCredential, DerivedCredentialError};
pub use envelope::{Envelope, Identity, Priority, SCHEMA_VERSION, Source, kind};
pub use error::Error;
pub use id::EventId;
pub use layer::{
    BoxLayer, BoxLayerMode, Composed, LayerError, LayerHash, MAX_INSTRUCTION_BYTES,
    MAX_LAYER_TEXT_BYTES, PlatformLayerText, compose,
};
pub use limit::{
    LimitReason, LimitSource, LimitStatus, MAX_CREDENTIAL_REQUEUES, MAX_EXHAUSTED_WAIT,
    MAX_LIMIT_OBSERVATIONS, MAX_RESET_AHEAD, MAX_UTILIZATION_BP, Window,
};
pub use login::{
    DEFAULT_OAUTH_LOGIN_JOBS, DEFAULT_TOKEN_LOGIN_JOBS, FanoutMode, LOGIN_TOKEN_READY, LoginName,
    LoginNameError, MAX_LOGIN_JOBS, MAX_LOGIN_NAME_BYTES, MAX_LOGIN_SYNC_NAMES,
    MAX_LOGINS_PER_USER,
};
pub use normalize::{HookAllowlist, normalize_hook};
pub use profile::{
    Attribution, ContextFile, EnvFlag, ItemId, MAX_PROMPT_TEXT_BYTES, MAX_SELECTION, OwnerId,
    OwnerIdError, PROFILE_HASH_DOMAIN, PROFILE_HASH_DOMAIN_V2, PROFILE_HASH_DOMAIN_V3,
    PROFILE_HASH_DOMAIN_V4, PlatformLayer, Profile, ProfileError, ProfileHash, PromptText,
    PromptTextError, Selection, SelectionError, Settings, SettingsPermissions, Skill, Subagent,
    SubagentError, Visibility, VisibilityError,
};
pub use redact::{
    API_TOKEN_PREFIX, BOX_TOKEN_HEX_LEN, BOX_TOKEN_PREFIX, INSTALLATION_TOKEN_MIN_BODY,
    MIN_SECRET_LEN, PLACEHOLDER, Redactor, SHAPE_MIN_BODY,
};
pub use shell::{DERIVED_CREDENTIAL_MAX, SHELL_FRAME_MAX, SHELL_HARD_LIMIT, SHELL_IDLE_LIMIT};
pub use validate::{
    ENV_FLAG_ALLOWLIST, MAX_BUDGET_CENTS, MAX_COMPONENT_BYTES, MAX_ENTRIES, MAX_FILE_BYTES,
    MAX_MODEL_BYTES, MAX_PATH_BYTES, MAX_RULE_BYTES, MAX_RULES, MAX_SKILL_NAME_LEN, MAX_TOOLS,
    MAX_TOTAL_BYTES, MAX_TURNS, ProfileInvalid,
};
