//! The Platform layer page: every signed-in user reads the newest text and the version list,
//! and an admin edits the text (ADR-0080, ADR-0081).
//!
//! The GET answers any signed-in user and sends a signed-out one to `/login`. It reads
//! `users.is_admin` on the request and shows the edit form to an admin only. The POST goes
//! through [`admin_post_gate`], so a non-admin gets 403 and a missing or wrong CSRF token gets
//! 403, with nothing written. The submitted text is stored by [`layers::set_platform`], which
//! enforces the byte cap and re-reads the acting admin under `FOR SHARE`, so an over-cap text
//! gets the fixed 400 [`ERR_LAYER_TOO_LARGE`]. The router gives this route its own body limit,
//! [`super::MAX_LAYER_FORM_BYTES`], which admits a cap-sized text after form encoding, and
//! refuses a larger body with 413 before the handler runs; every other route keeps
//! [`super::MAX_BODY_BYTES`]. A
//! browser textarea submits CRLF line ends, so the POST turns each CRLF into LF before the
//! store hashes the text. Every refusal carries a fixed message and never the submitted text.
//! Every stored string is passed to the view as text, which escapes it.

use std::collections::HashMap;

use fleet_proto::ERR_LAYER_TOO_LARGE;
use topcoat::{
    Result,
    context::Cx,
    router::{
        content::Form,
        error::{SeeOther, bad_request, forbidden, see_other},
        page, route,
    },
    view::{View, view},
};

use super::catalog::{admin_post_gate, internal, pool};
use super::layout::{Nav, shell};
use super::pages::{auth, current, fail};
use crate::layers::{self, LayerError};

pub(super) const PATH: &str = "/layers/platform";
const HISTORY_LIMIT: u16 = 50;
const ERR_TEXT_MISSING: &str = "the layer text is missing";

#[page("/layers/platform")]
async fn platform_layer_page(cx: &Cx) -> Result<impl View> {
    let auth = auth(cx)?;
    let Some(session) = current(cx, auth).await? else {
        return Err(see_other("/login").into());
    };
    let admin = auth.users().is_admin(session.user_id).await.map_err(fail)?;
    let pool = pool(cx)?;
    let latest = layers::latest_platform(pool)
        .await
        .map_err(|err| internal(&err))?;
    let history = layers::list_platform(pool, HISTORY_LIMIT)
        .await
        .map_err(|err| internal(&err))?;
    let csrf = String::from_utf8_lossy(session.csrf.expose()).into_owned();
    let current_text = latest
        .as_ref()
        .map(|layer| layer.text.clone())
        .unwrap_or_default();
    Ok(view! {
        shell(title: "fleet platform layer", active: Nav::Layers, user: session.username.as_str(), csrf: csrf.as_str(), mode: "",
                <header class="mb-3 flex min-w-0 flex-wrap items-center gap-3 border-b border-base-300 pb-2 text-xs">
                    <span class="text-primary">"$"</span>
                    <h1 class="text-sm font-bold">"Platform layer"</h1>
                </header>
                if let Some(layer) = latest.as_ref() {
                    <dl class="mb-3 grid max-w-xl grid-cols-[6rem_1fr] gap-y-1 text-xs">
                        <dt class="text-base-content/60">"Version"</dt><dd>(layer.version.to_string())</dd>
                        <dt class="text-base-content/60">"Hash"</dt><dd class="break-all">(layer.hash.as_str())</dd>
                    </dl>
                    <pre class="mb-3 max-w-3xl overflow-x-auto whitespace-pre-wrap border border-base-300 p-2 text-xs" id="platform-layer-text">(layer.text.as_str())</pre>
                }
                if latest.is_none() {
                    <p class="mb-3 text-xs text-base-content/60">"No Platform layer is set."</p>
                }
                if admin {
                    <form class="mb-3 max-w-3xl text-xs" method="post" action=(PATH)>
                        <input type="hidden" name="csrf" value=(csrf.as_str())>
                        <label class="mb-1 block" for="platform-layer-edit">"Edit the Platform layer"</label>
                        <textarea class="textarea textarea-sm mb-2 w-full font-mono" id="platform-layer-edit" name="text" rows="16">("\n")(current_text.as_str())</textarea>
                        <button class="btn btn-primary btn-xs" type="submit">"Save new version"</button>
                    </form>
                }
                if !history.is_empty() {
                    <h2 class="mb-1 text-xs font-bold">"Versions"</h2>
                    <table class="table table-xs max-w-3xl">
                        <thead><tr><th>"Version"</th><th>"Hash"</th><th>"Created"</th></tr></thead>
                        <tbody>
                            for row in history.iter() {
                                <tr>
                                    <td>(row.version.to_string())</td>
                                    <td class="break-all">(row.hash.as_str())</td>
                                    <td>(row.created_at.as_str())</td>
                                </tr>
                            }
                        </tbody>
                    </table>
                }
            )
    })
}

#[route(POST "/layers/platform")]
async fn platform_layer_post(
    cx: &Cx,
    Form(form): Form<HashMap<String, String>>,
) -> Result<SeeOther> {
    let session = admin_post_gate(cx, &form).await?;
    let pool = pool(cx)?;
    let text = form
        .get("text")
        .ok_or_else(|| bad_request(ERR_TEXT_MISSING))?
        .replace("\r\n", "\n");
    match layers::set_platform(pool, session.user_id, &text).await {
        Ok(_) => Ok(see_other(PATH)),
        Err(LayerError::TooLarge) => Err(bad_request(ERR_LAYER_TOO_LARGE).into()),
        Err(LayerError::NotAdmin) => Err(forbidden().into()),
        Err(err) => Err(internal(&err)),
    }
}
