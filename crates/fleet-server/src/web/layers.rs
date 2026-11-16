//! The Platform layer page: every signed-in user reads the newest text and the version list,
//! and an admin edits the text (ADR-0080, ADR-0081).
//!
//! The GET answers any signed-in user and sends a signed-out one to `/login`. It reads
//! `users.is_admin` on the request and shows the edit form and the clear form to an admin
//! only. The POST goes through [`admin_post_gate`], so a non-admin gets 403 and a missing or
//! wrong CSRF token gets 403, with nothing written. The submitted text is stored by
//! [`layers::set_platform`], which enforces the byte cap and re-reads the acting admin under
//! `FOR SHARE`. A text that is empty after trimming, or over the cap, re-renders the page with
//! status 400, the submitted text in the textarea and a fixed inline alert tied to the textarea.
//! Clearing the layer goes through its own form, whose `clear` field must be `1`. The router
//! gives this route its own body limit, [`super::MAX_LAYER_FORM_BYTES`], which admits a
//! cap-sized text after form encoding, and refuses a larger body with 413 before the handler
//! runs; every other route keeps [`super::MAX_BODY_BYTES`]. A browser textarea submits CRLF
//! line ends, so the POST turns each CRLF into LF before the store hashes the text. A stored
//! save redirects to the page with `saved=1`, which shows a status line naming the newest
//! version. Every refusal carries a fixed message and never the submitted text outside the
//! textarea. Every stored string is passed to the view as text, which escapes it.

use std::collections::HashMap;

use topcoat::{
    Result,
    context::Cx,
    router::{
        StatusCode,
        content::Form,
        error::{bad_request, forbidden, see_other},
        page,
    },
    view::{View, view},
};

use super::catalog::{admin_post_gate, internal, pool};
use super::layout::{Nav, shell};
use super::pages::{auth, current, fail, query_flag};
use super::passkeys::SessionInfo;
use crate::layers::{self, LayerError, MAX_LAYER_TEXT_BYTES};

pub(super) const PATH: &str = "/layers/platform";
const SAVED_PATH: &str = "/layers/platform?saved=1";
const HISTORY_LIMIT: u16 = 50;
const ERR_TEXT_MISSING: &str = "the layer text is missing";
const ERR_TEXT_EMPTY: &str = "The layer text is empty.";
pub(super) const ERR_TEXT_TOO_LARGE: &str = "The layer text is too large.";
const ERR_CLEAR_FIELD: &str = "the clear field must be 1";

const VERSIONS: &str = "\
SELECT version, hash, \
to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), \
to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"') \
FROM platform_layer_versions ORDER BY version DESC LIMIT $1";

struct Draft {
    text: String,
    error: &'static str,
}

#[page("/layers/platform")]
async fn platform_layer_page(cx: &Cx) -> Result<impl View> {
    let auth = auth(cx)?;
    let Some(session) = current(cx, auth).await? else {
        return Err(see_other("/login").into());
    };
    let admin = auth.users().is_admin(session.user_id).await.map_err(fail)?;
    render(cx, session, admin, None).await
}

#[page(POST "/layers/platform")]
async fn platform_layer_post(
    cx: &Cx,
    Form(form): Form<HashMap<String, String>>,
) -> Result<impl View> {
    let session = admin_post_gate(cx, &form).await?;
    let pool = pool(cx)?;
    let text = match form.get("clear") {
        Some(flag) if flag == "1" => String::new(),
        Some(_) => return Err(bad_request(ERR_CLEAR_FIELD).into()),
        None => {
            let text = form
                .get("text")
                .ok_or_else(|| bad_request(ERR_TEXT_MISSING))?
                .replace("\r\n", "\n");
            if text.trim().is_empty() {
                let draft = Draft {
                    text,
                    error: ERR_TEXT_EMPTY,
                };
                return render(cx, session, true, Some(draft)).await;
            }
            text
        }
    };
    match layers::set_platform(pool, session.user_id, &text).await {
        Ok(_) => Err(see_other(SAVED_PATH).into()),
        Err(LayerError::TooLarge) => {
            let draft = Draft {
                text,
                error: ERR_TEXT_TOO_LARGE,
            };
            render(cx, session, true, Some(draft)).await
        }
        Err(LayerError::NotAdmin) => Err(forbidden().into()),
        Err(err) => Err(internal(&err)),
    }
}

async fn render(
    cx: &Cx,
    session: SessionInfo,
    admin: bool,
    draft: Option<Draft>,
) -> Result<impl View> {
    let pool = pool(cx)?;
    let latest = layers::latest_platform(pool)
        .await
        .map_err(|err| internal(&err))?;
    let history: Vec<(i32, String, String, String)> = sqlx::query_as(VERSIONS)
        .bind(i64::from(HISTORY_LIMIT))
        .fetch_all(pool)
        .await
        .map_err(|err| internal(&err))?;
    let saved = latest
        .as_ref()
        .filter(|_| draft.is_none() && query_flag(cx, "saved", "1"))
        .map(|layer| {
            if layer.text.is_empty() {
                format!("Cleared the Platform layer (version {}).", layer.version)
            } else {
                format!("Saved Platform layer version {}.", layer.version)
            }
        });
    let csrf = String::from_utf8_lossy(session.csrf.expose()).into_owned();
    let user = session.username.clone();
    let (text, error) = match draft {
        Some(draft) => (draft.text, Some(draft.error)),
        None => (
            latest
                .as_ref()
                .map(|layer| layer.text.clone())
                .unwrap_or_default(),
            None,
        ),
    };
    let max = MAX_LAYER_TEXT_BYTES.to_string();
    Ok(view! { cx =>
        if error.is_some() {
            (StatusCode::BAD_REQUEST)
        }
        shell(title: "fleet platform layer", active: Nav::Layers, user: user.as_str(), csrf: csrf.as_str(), mode: "",
                <header class="mb-3 flex min-w-0 flex-wrap items-center gap-3 border-b border-base-300 pb-2 text-xs">
                    <span class="text-primary">"$"</span>
                    <h1 class="text-sm font-bold">"Platform layer"</h1>
                </header>
                if let Some(line) = saved.as_ref() {
                    <p id="platform-layer-saved" role="status" class="mb-2 border border-base-300 bg-base-200 p-2 text-xs">(line.as_str())</p>
                }
                if let Some(layer) = latest.as_ref() {
                    <dl class="mb-3 grid max-w-xl grid-cols-[6rem_1fr] gap-y-1 text-xs">
                        <dt class="text-base-content/60">"Version"</dt><dd>(layer.version.to_string())</dd>
                        <dt class="text-base-content/60">"Hash"</dt><dd class="break-all">(layer.hash.as_str())</dd>
                    </dl>
                    if layer.text.is_empty() {
                        <p id="platform-layer-empty" class="mb-3 text-xs text-base-content/60">"The Platform layer is empty."</p>
                    } else {
                        <pre class="mb-3 max-w-3xl overflow-x-auto whitespace-pre-wrap wrap-anywhere border border-base-300 p-2 text-xs" id="platform-layer-text">(layer.text.as_str())</pre>
                    }
                }
                if latest.is_none() {
                    <p class="mb-3 text-xs text-base-content/60">"No Platform layer is set."</p>
                }
                if admin {
                    <form class="mb-3 max-w-3xl text-xs" method="post" action=(PATH)>
                        <input type="hidden" name="csrf" value=(csrf.as_str())>
                        <label class="mb-1 block" for="platform-layer-edit">"Edit the Platform layer"</label>
                        if let Some(message) = error {
                            <p id="platform-layer-error" role="alert" class="mb-1 text-error">(message)</p>
                            <textarea class="textarea textarea-sm textarea-error mb-2 w-full font-mono" id="platform-layer-edit" name="text" rows="16" required="" maxlength=(max.as_str()) aria-invalid="true" aria-describedby="platform-layer-error">("\n")(text.as_str())</textarea>
                        } else {
                            <textarea class="textarea textarea-sm mb-2 w-full font-mono" id="platform-layer-edit" name="text" rows="16" required="" maxlength=(max.as_str())>("\n")(text.as_str())</textarea>
                        }
                        <button class="btn btn-primary btn-xs" type="submit">"Save new version"</button>
                    </form>
                    <form class="mb-3 text-xs" method="post" action=(PATH)>
                        <input type="hidden" name="csrf" value=(csrf.as_str())>
                        <input type="hidden" name="clear" value="1">
                        <button class="btn btn-outline btn-xs" type="submit">"Clear the Platform layer"</button>
                    </form>
                }
                if !history.is_empty() {
                    <h2 class="mb-1 text-xs font-bold">"Versions"</h2>
                    <table class="table table-xs max-w-3xl">
                        <thead><tr><th scope="col">"Version"</th><th scope="col">"Hash"</th><th scope="col">"Created"</th></tr></thead>
                        <tbody>
                            for row in history.iter() {
                                <tr>
                                    <td>(row.0.to_string())</td>
                                    <td class="break-all">(row.1.as_str())</td>
                                    <td><time datetime=(row.2.as_str())>(row.3.as_str())</time></td>
                                </tr>
                            }
                        </tbody>
                    </table>
                }
            )
    })
}
