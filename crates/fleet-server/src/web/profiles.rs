//! The profile pages: the signed-in user's own and shared profiles, one profile read-only,
//! and the owner's share and unshare buttons.
//!
//! A profile is addressed by `profile.id`. A private profile of another user answers 404
//! exactly like an absent id. A POST names only the profile id and the session's CSRF
//! token: the owner is always the session user, and a non-owner of a shared profile gets
//! 403 with nothing written. Every stored string is passed to the view as text, which
//! escapes it.
//!
//! The detail page lists the profile's inline subagents (ADR-0078), name and body, for the
//! owner and for readers of a shared profile. The web console edits one profile field: the
//! owner's Platform layer toggle (ADR-0080), shown beside a warning and saved as a new version
//! through [`profiles::set_platform_layer_owned`]. The form carries the version the page showed
//! in a hidden field, and a toggle posted after another save answers 409 with a fixed message
//! and writes nothing. There is no selection editor and no prompt editor.

use std::collections::HashMap;

use fleet_core::{PlatformLayer, Profile};
use sqlx::{PgPool, Row as _};
use topcoat::router::StatusCode;
use topcoat::router::response::{IntoResponse as _, Response};
use topcoat::{
    Result,
    context::{Cx, app_context},
    router::{
        content::Form,
        error::{SeeOther, bad_request, forbidden, not_found, see_other},
        page, path_param, route,
    },
    view::{View, view},
};

use super::jobs::ConsoleSlot;
use super::layout::{Nav, shell};
use super::pages::{auth, csrf_matches, current, fail, query_flag, signed_in};
use super::passkeys::AuthError;
use crate::profiles::{self, ProfileFault};
use crate::store::StoreError;

const LIST_LIMIT: i64 = 200;
const LIST: &str = "SELECT p.id, p.name, u.username, p.owner_user_id = $1 AS mine, \
     p.visibility = 'shared' AS shared, \
     p.latest_version AS latest \
     FROM profile p JOIN users u ON u.id = p.owner_user_id \
     WHERE p.owner_user_id = $1 OR p.visibility = 'shared' \
     ORDER BY mine DESC, p.name, p.id LIMIT $2";
const DETAIL: &str = "SELECT p.id, p.name, u.username, p.owner_user_id = $1 AS mine, \
     p.visibility = 'shared' AS shared, v.version AS latest, b.content \
     FROM profile p JOIN users u ON u.id = p.owner_user_id \
     LEFT JOIN profile_version v ON v.profile_id = p.id AND v.version = p.latest_version \
     LEFT JOIN profile_blob b ON b.hash = v.hash \
     WHERE p.id = $2 AND (p.owner_user_id = $1 OR p.visibility = 'shared')";

path_param!(profile_id);

/// The form field that turns the Platform layer off, on the profile page and the submit form.
pub(super) const PLATFORM_OFF_FIELD: &str = "platform_off";

const ERR_PLATFORM_FIELD: &str = "the platform layer field is invalid";
const ERR_NOT_EDITABLE: &str = "this profile cannot be edited here";
const ERR_VERSION_FIELD: &str = "the profile version field is invalid";
const VERSION_FIELD: &str = "version";

/// Reads the Platform opt-out checkbox of `form`.
///
/// A missing field keeps the layer on. Only the checkbox value `1` turns it off. Any other
/// value returns `None`, and the caller refuses the post without echoing it.
pub(super) fn platform_off_field(form: &HashMap<String, String>) -> Option<bool> {
    match form.get(PLATFORM_OFF_FIELD).map(String::as_str) {
        None => Some(false),
        Some("1") => Some(true),
        Some(_) => None,
    }
}

struct Entry {
    id: i64,
    name: String,
    owner: String,
    mine: bool,
    shared: bool,
    latest: String,
    content: String,
}

fn entry(row: &sqlx::postgres::PgRow, with_content: bool) -> Result<Entry, sqlx::Error> {
    let latest: Option<i32> = row.try_get("latest")?;
    let content = if with_content {
        row.try_get::<Option<Vec<u8>>, _>("content")?
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    } else {
        String::new()
    };
    Ok(Entry {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        owner: row.try_get("username")?,
        mine: row.try_get("mine")?,
        shared: row.try_get("shared")?,
        latest: latest.map_or_else(String::new, |v| v.to_string()),
        content,
    })
}

struct Agent {
    name: String,
    body: String,
}

fn platform_is_off(content: &str) -> bool {
    Profile::from_json(content.as_bytes()).is_ok_and(|profile| !profile.platform_layer.is_on())
}

fn subagents(content: &str) -> Vec<Agent> {
    Profile::from_json(content.as_bytes())
        .map(|profile| {
            profile
                .subagents
                .iter()
                .map(|agent| Agent {
                    name: agent.name().to_owned(),
                    body: agent.body().to_owned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn pool(cx: &Cx) -> Result<&PgPool> {
    app_context::<ConsoleSlot>(cx)
        .0
        .as_deref()
        .map(crate::store::Store::pool)
        .ok_or_else(|| not_found().into())
}

fn internal(err: &dyn std::fmt::Display) -> topcoat::Error {
    tracing::error!(error = %err, "profile page store call failed");
    fail(AuthError::Internal)
}

fn visibility_word(shared: bool) -> &'static str {
    if shared { "shared" } else { "private" }
}

fn badge_class(shared: bool) -> &'static str {
    if shared {
        "badge badge-sm badge-info"
    } else {
        "badge badge-sm badge-ghost"
    }
}

async fn load(pool: &PgPool, user_id: i64, id: i64) -> Result<Entry> {
    let row = sqlx::query(DETAIL)
        .bind(user_id)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|err| internal(&err))?
        .ok_or_else(|| topcoat::Error::from(not_found()))?;
    entry(&row, true).map_err(|err| internal(&err))
}

#[page("/profiles")]
async fn profiles_page(cx: &Cx) -> Result<impl View> {
    let auth = auth(cx)?;
    let pool = pool(cx)?;
    let Some(session) = current(cx, auth).await? else {
        return Err(see_other("/login").into());
    };
    let rows = sqlx::query(LIST)
        .bind(session.user_id)
        .bind(LIST_LIMIT)
        .fetch_all(pool)
        .await
        .map_err(|err| internal(&err))?;
    let entries = rows
        .iter()
        .map(|row| entry(row, false))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| internal(&err))?;
    let csrf = String::from_utf8_lossy(session.csrf.expose()).into_owned();
    Ok(view! {
        shell(title: "fleet profiles", active: Nav::Profiles, user: session.username.as_str(), csrf: csrf.as_str(), mode: "",
                <header class="mb-3 flex min-w-0 flex-wrap items-center gap-3 border-b border-base-300 pb-2 text-xs">
                    <span class="text-primary">"$"</span>
                    <h1 class="text-sm font-bold">"Profiles"</h1>
                </header>
                <div class="overflow-x-auto">
                    <table class="table table-zebra table-xs">
                        <thead>
                            <tr>
                                <th>"Name"</th>
                                <th>"Owner"</th>
                                <th>"Visibility"</th>
                                <th>"Version"</th>
                                <th>"Access"</th>
                            </tr>
                        </thead>
                        <tbody>
                            for entry in entries {
                                <tr>
                                    <td><a class="link link-primary" href=(format!("/profiles/{}", entry.id))>(entry.name.as_str())</a></td>
                                    <td>(entry.owner.as_str())</td>
                                    <td><span class=(badge_class(entry.shared))>(visibility_word(entry.shared))</span></td>
                                    <td>(entry.latest.as_str())</td>
                                    <td>
                                        if entry.mine {
                                            "owner"
                                        } else {
                                            "read-only"
                                        }
                                    </td>
                                </tr>
                            }
                        </tbody>
                    </table>
                </div>
            )
    })
}

#[page("/profiles/{profile_id}")]
async fn profile_page(cx: &Cx) -> Result<impl View> {
    let auth = auth(cx)?;
    let pool = pool(cx)?;
    let Some(session) = current(cx, auth).await? else {
        return Err(see_other("/login").into());
    };
    let id = path_param::<ProfileId>(cx)
        .parse::<i64>()
        .map_err(|_| topcoat::Error::from(not_found()))?;
    let found = load(pool, session.user_id, id).await?;
    let csrf = String::from_utf8_lossy(session.csrf.expose()).into_owned();
    let agents = subagents(&found.content);
    let platform_off = platform_is_off(&found.content);
    let platform_action = format!("/profiles/{}/platform", found.id);
    let share_action = format!("/profiles/{}/share", found.id);
    let unshare_action = format!("/profiles/{}/unshare", found.id);
    let saved = query_flag(cx, "saved", "platform");
    Ok(view! {
        shell(title: "fleet profile", active: Nav::Profiles, user: session.username.as_str(), csrf: csrf.as_str(), mode: "",
                <header class="mb-3 flex min-w-0 flex-wrap items-center gap-3 border-b border-base-300 pb-2 text-xs">
                    <span class="text-primary">"$"</span>
                    <h1 class="text-sm font-bold">(found.name.as_str())</h1>
                    <a class="link link-hover ml-auto" href="/profiles">"Profiles"</a>
                </header>
                if saved {
                    <p id="profile-saved" role="status" class="mb-2 border border-base-300 bg-base-200 p-2 text-xs">"Saved the Platform layer setting."</p>
                }
                <dl class="mb-3 grid max-w-xl grid-cols-[6rem_1fr] gap-y-1 border border-base-300 p-2 text-xs">
                    <dt class="text-base-content/60">"Owner"</dt><dd class="break-all">(found.owner.as_str())</dd>
                    <dt class="text-base-content/60">"Visibility"</dt>
                    <dd>(visibility_word(found.shared))</dd>
                    <dt class="text-base-content/60">"Version"</dt><dd>(found.latest.as_str())</dd>
                </dl>
                if found.mine {
                    if found.shared {
                        <form method="post" action=(unshare_action.as_str()) class="mb-3">
                            <input type="hidden" name="csrf" value=(csrf.as_str())>
                            <button id="unshare" class="btn btn-outline btn-xs" type="submit">"Unshare"</button>
                        </form>
                    } else {
                        <form method="post" action=(share_action.as_str()) class="mb-3">
                            <input type="hidden" name="csrf" value=(csrf.as_str())>
                            <button id="share" class="btn btn-primary btn-xs" type="submit">"Share"</button>
                        </form>
                    }
                    <form method="post" action=(platform_action.as_str()) class="mb-3 max-w-xl text-xs">
                        <input type="hidden" name="csrf" value=(csrf.as_str())>
                        <input type="hidden" name=(VERSION_FIELD) value=(found.latest.as_str())>
                        <label class="label flex items-center gap-2" for="platform-off">
                            if platform_off {
                                <input class="checkbox checkbox-sm" id="platform-off" type="checkbox" name=(PLATFORM_OFF_FIELD) value="1" checked="" aria-describedby="platform-warning">
                            } else {
                                <input class="checkbox checkbox-sm" id="platform-off" type="checkbox" name=(PLATFORM_OFF_FIELD) value="1" aria-describedby="platform-warning">
                            }
                            "Turn the Platform layer off for jobs of this profile"
                        </label>
                        <p id="platform-warning" class="text-warning">"Not recommended: with the Platform layer off, jobs of this profile miss the instructions the admin sets for every job."</p>
                        <button id="platform-save" class="btn btn-outline btn-xs mt-1" type="submit">"Save"</button>
                    </form>
                } else {
                    <p id="read-only" class="mb-3 text-xs text-base-content/60">"Read-only: shared by its owner."</p>
                }
                if !agents.is_empty() {
                    <section id="subagents" class="mb-3 max-w-xl text-xs">
                        <h2 class="mb-1 font-bold uppercase text-base-content/60">"Subagents"</h2>
                        for agent in agents {
                            <details id=(format!("subagent-{}", agent.name)) class="mb-1 border border-base-300 p-2">
                                <summary class="cursor-pointer font-bold">(agent.name.as_str())</summary>
                                <pre class="mt-1 overflow-auto whitespace-pre-wrap wrap-anywhere bg-base-200 p-2">(agent.body.as_str())</pre>
                            </details>
                        }
                    </section>
                }
                <h2 class="mb-1 text-xs font-bold uppercase text-base-content/60">"Content"</h2>
                <pre id="content" class="overflow-auto whitespace-pre-wrap wrap-anywhere border border-base-300 bg-base-200 p-2 text-xs">(found.content.as_str())</pre>
            )
    })
}

async fn change(cx: &Cx, form: &HashMap<String, String>, share: bool) -> Result<SeeOther> {
    let auth = auth(cx)?;
    let pool = pool(cx)?;
    let session = signed_in(cx, auth).await?;
    if !csrf_matches(&session, form.get("csrf").map(String::as_str)) {
        return Err(forbidden().into());
    }
    let id = path_param::<ProfileId>(cx)
        .parse::<i64>()
        .map_err(|_| topcoat::Error::from(not_found()))?;
    let found = load(pool, session.user_id, id).await?;
    if !found.mine {
        return Err(forbidden().into());
    }
    let owner = Some(session.user_id);
    let done = if share {
        profiles::share_owned(pool, owner, &found.name).await
    } else {
        profiles::unshare_owned(pool, owner, &found.name).await
    };
    match done {
        Ok(_) => Ok(see_other(format!("/profiles/{}", found.id))),
        Err(StoreError::NotFound) => Err(not_found().into()),
        Err(StoreError::InvalidProfile(ProfileFault::NotOwner)) => Err(forbidden().into()),
        Err(err) => Err(internal(&err)),
    }
}

#[route(POST "/profiles/{profile_id}/platform")]
async fn platform_post(cx: &Cx, Form(form): Form<HashMap<String, String>>) -> Result<Response> {
    let auth = auth(cx)?;
    let pool = pool(cx)?;
    let session = signed_in(cx, auth).await?;
    if !csrf_matches(&session, form.get("csrf").map(String::as_str)) {
        return Err(forbidden().into());
    }
    let off = platform_off_field(&form)
        .ok_or_else(|| topcoat::Error::from(bad_request(ERR_PLATFORM_FIELD)))?;
    let expected = form
        .get(VERSION_FIELD)
        .filter(|text| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|text| text.parse::<u32>().ok())
        .ok_or_else(|| topcoat::Error::from(bad_request(ERR_VERSION_FIELD)))?;
    let id = path_param::<ProfileId>(cx)
        .parse::<i64>()
        .map_err(|_| topcoat::Error::from(not_found()))?;
    let layer = if off {
        PlatformLayer::Off
    } else {
        PlatformLayer::On
    };
    let store = app_context::<ConsoleSlot>(cx).0.as_deref();
    let allowlist = store.and_then(crate::store::Store::model_allowlist);
    match profiles::set_platform_layer_owned(
        pool,
        Some(session.user_id),
        allowlist,
        id,
        expected,
        layer,
    )
    .await
    {
        Ok(_) => see_other(format!("/profiles/{id}?saved=platform")).into_response(cx),
        Err(StoreError::InvalidProfile(ProfileFault::StaleVersion)) => {
            (StatusCode::CONFLICT, profiles::ERR_PROFILE_STALE_VERSION).into_response(cx)
        }
        Err(StoreError::NotFound) => Err(not_found().into()),
        Err(
            StoreError::InvalidProfile(ProfileFault::NotOwner)
            | StoreError::ToolsNotGranted
            | StoreError::ModelDenied(_),
        ) => Err(forbidden().into()),
        Err(StoreError::InvalidProfile(_)) => Err(bad_request(ERR_NOT_EDITABLE).into()),
        Err(err) => Err(internal(&err)),
    }
}

#[route(POST "/profiles/{profile_id}/share")]
async fn share_post(cx: &Cx, Form(form): Form<HashMap<String, String>>) -> Result<SeeOther> {
    change(cx, &form, true).await
}

#[route(POST "/profiles/{profile_id}/unshare")]
async fn unshare_post(cx: &Cx, Form(form): Form<HashMap<String, String>>) -> Result<SeeOther> {
    change(cx, &form, false).await
}
