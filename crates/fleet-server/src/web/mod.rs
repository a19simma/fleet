//! The browser UI: Topcoat pages served on the gRPC port.
//!
//! ADR 0041 picks Topcoat and dispatch by content type and path. [`serve`] owns the accept
//! loop so HTTP/1 clients get a header-read timeout. [`Dispatch`] sends gRPC calls to the
//! authenticated tonic routes and every other request to the Topcoat router, behind
//! [`CatchPanic`], then stamps the security headers. [`WebAuth`] holds passkey login and
//! sessions (ADR 0042). The work tracker pages live in `work` (ADR 0064) and the retro, pitfall
//! and suggested-edit pages in `review` (ADR 0065, ADR 0066). The environment pages live in `env`
//! and the job submit form in `submit` (ADR 0067). The Platform layer page lives in `layers`
//! (ADR 0080, ADR 0081).

mod box_tokens;
mod capabilities;
mod catalog;
mod cli;
mod clientip;
mod credentials;
mod dispatch;
mod env;
mod hosts;
mod jobs;
mod layers;
mod layout;
mod pages;
mod panic;
mod passkeys;
mod pools;
mod profiles;
mod repos;
mod review;
mod serve;
mod status;
mod submit;
mod timing;
mod tokens;
mod ui;
mod work;

pub use cli::CLI_JS;
pub use clientip::{MAX_FORWARDED_BYTES, MAX_TRUSTED_HOPS, UNKNOWN, client_ip};
pub use dispatch::{Dispatch, GRPC_PREFIX, harden};
pub use jobs::MAX_RENDER_BYTES;
pub use pages::{
    EXTRA_ORIGIN_SCOPES, ExtraOriginScope, HOME_MARKER, LAYER_FORM_FIELDS_BYTES, MAX_BODY_BYTES,
    MAX_LAYER_FORM_BYTES, PASSKEY_JS, SCRIPT_PATH, STYLE_CSS, STYLE_PATH, Web,
};
pub use panic::CatchPanic;
pub use passkeys::{
    AuthError, NewSession, SESSION_COOKIE, SESSION_IDLE_SECS, SESSION_TTL_SECS, SessionInfo,
    WebAuth,
};
pub use serve::{HEADER_READ_TIMEOUT, serve};
