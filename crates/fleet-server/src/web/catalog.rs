//! The `admin_gate` every admin page starts with, and the store and error helpers the admin
//! pages share.
//!
//! [`admin_gate`] reads `users.is_admin` on every request, and [`admin_post_gate`] also checks
//! the session's CSRF token, so every admin POST goes through both.

use std::collections::HashMap;

use sqlx::PgPool;
use tonic::{Code, Status};
use topcoat::{
    Result,
    context::{Cx, app_context},
    router::error::{bad_request, forbidden, not_found, see_other},
};

use super::jobs::ConsoleSlot;
use super::pages::{auth, csrf_matches, current, fail};
use super::passkeys::{AuthError, SessionInfo};

/// Resolves the session and reads `is_admin` from the database on this request.
///
/// No session redirects to `/login`. A signed-in non-admin gets 403. The flag is never
/// cached on the session, so a demoted admin loses access on the next request.
pub(super) async fn admin_gate(cx: &Cx) -> Result<SessionInfo> {
    let auth = auth(cx)?;
    let Some(session) = current(cx, auth).await? else {
        return Err(see_other("/login").into());
    };
    if !auth.users().is_admin(session.user_id).await.map_err(fail)? {
        return Err(forbidden().into());
    }
    Ok(session)
}

/// [`admin_gate`] plus the session's CSRF token from the form, for every admin POST.
pub(super) async fn admin_post_gate(
    cx: &Cx,
    form: &HashMap<String, String>,
) -> Result<SessionInfo> {
    let session = admin_gate(cx).await?;
    if !csrf_matches(&session, form.get("csrf").map(String::as_str)) {
        return Err(forbidden().into());
    }
    Ok(session)
}

pub(super) fn pool(cx: &Cx) -> Result<&PgPool> {
    app_context::<ConsoleSlot>(cx)
        .0
        .as_deref()
        .map(crate::store::Store::pool)
        .ok_or_else(|| not_found().into())
}

pub(super) fn internal(err: &dyn std::fmt::Display) -> topcoat::Error {
    tracing::error!(error = %err, "admin page store call failed");
    fail(AuthError::Internal)
}

pub(super) fn refusal(status: &Status) -> topcoat::Error {
    match status.code() {
        Code::PermissionDenied => forbidden().into(),
        Code::NotFound => not_found().into(),
        Code::InvalidArgument | Code::FailedPrecondition | Code::AlreadyExists => {
            bad_request(status.message().to_owned()).into()
        }
        _ => internal(&status.message()),
    }
}
