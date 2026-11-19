//! The credentials page: list, put, delete and verify through [`CredentialService`].
//!
//! Every route needs a session, and every POST also the session's CSRF token. The value is
//! write-only: it goes from the form into the service and no response carries it back.
//! Outcomes travel as fixed notice codes in the query string, so a redirect never echoes
//! user input.
//!
//! A credential belongs to a host (ADR-0068). The list shows one row per stored credential with
//! its host, the put form picks the host from the registered ones, and a delete names the host
//! of its row. The service owns the host rules, so a hostile or mismatched host comes back as
//! the same fixed notice the CLI prints.
//!
//! Agent kinds render as Pools above the forge table (ADR-0086, `docs/design/credential-pools.md`):
//! one section per kind with each member's limit state, an Enable form for a disabled member
//! and a Remove link to a confirm page. The form parses the priority as ASCII digits and leaves
//! label and priority bounds to the service, and a redirect after an agent-kind action lands on
//! that kind's section.

use std::collections::HashMap;
use std::sync::Arc;

use fleet_core::credential::{CredentialKind, GITHUB_HOST};
use fleet_proto::CredentialNotice;
use fleet_proto::v1::{
    DeleteCredentialRequest, EnableCredentialRequest, PutCredentialRequest, VerifyCredentialRequest,
};
use sqlx::PgPool;
use tonic::Status;
use topcoat::{
    Result,
    context::{Cx, app_context},
    router::{
        content::Form,
        error::{SeeOther, not_found, see_other},
        page,
        request::uri,
        route,
    },
    view::{View, component, view},
};

use super::layout::{Nav, shell};
use super::pages::{auth, csrf_matches, current, fail, signed_in};
use super::passkeys::AuthError;
use super::pools::{Section, kind_name, pool_section, sections};
use crate::cred::CredentialService;
use crate::cred::api::{ERR_INVALID_LABEL, ERR_INVALID_PRIORITY, MAX_PRIORITY};
use crate::cred::store::ERR_POOL_FULL;
use crate::hosts::HostStore;

const STATIC_SECRET: &str = "static_secret";

const EXTRAS: &str = "\
SELECT c.id, \
to_char(c.expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"'), \
to_char(max(u.used_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"') \
FROM credentials c LEFT JOIN credential_use u ON u.credential_id = c.id \
WHERE c.user_id = $1 GROUP BY c.id";

pub(super) struct CredentialSlot(pub Option<Arc<Backend>>);

pub(super) struct Backend {
    pub service: CredentialService,
    pub pool: PgPool,
}

fn credentials(cx: &Cx) -> Result<&Backend> {
    app_context::<CredentialSlot>(cx)
        .0
        .as_deref()
        .ok_or_else(|| not_found().into())
}

/// Outcomes of the pool forms that `CredentialNotice` does not name, as `(code, text)`.
const POOL_NOTICES: [(&str, &str); 4] = [
    (
        ENABLED,
        "Credential enabled. It is picked again from the next job.",
    ),
    (
        POOL_FULL,
        "This pool already holds 8 credentials. Remove one first.",
    ),
    (LABEL_INVALID, LABEL_RULE),
    (
        PRIORITY_INVALID,
        "Priority is a whole number from 0 to 32767.",
    ),
];
/// The label grammar the service enforces, shown as the `label_invalid` notice and the form help.
const LABEL_RULE: &str =
    "Labels are 1 to 64 printable ASCII characters, with no space at either end.";
const ENABLED: &str = "enabled";
const POOL_FULL: &str = "pool_full";
const LABEL_INVALID: &str = "label_invalid";
const PRIORITY_INVALID: &str = "priority_invalid";

fn notice_text(code: &str) -> Option<&'static str> {
    CredentialNotice::from_code(code)
        .map(CredentialNotice::text)
        .or_else(|| {
            POOL_NOTICES
                .iter()
                .find(|(known, _)| *known == code)
                .map(|(_, text)| *text)
        })
}

/// The DESIGN.md notice class of an outcome code: success for a completed action, else error.
fn notice_class(code: &str) -> &'static str {
    match code {
        "saved" | "deleted" | "verified" | ENABLED => "notice notice-success text-small",
        _ => "notice notice-error text-small",
    }
}

fn notice_code(cx: &Cx) -> Option<&str> {
    uri(cx)
        .query()?
        .split('&')
        .find_map(|pair| pair.strip_prefix("notice="))
}

fn notice_for(status: &Status) -> &'static str {
    match status.message() {
        ERR_POOL_FULL => POOL_FULL,
        ERR_INVALID_LABEL => LABEL_INVALID,
        ERR_INVALID_PRIORITY => PRIORITY_INVALID,
        _ => CredentialNotice::for_status(status).code(),
    }
}

fn back(code: &str) -> SeeOther {
    see_other(format!("/credentials?notice={code}"))
}

fn back_to(code: &str, kind: Option<CredentialKind>) -> SeeOther {
    kind.filter(|kind| kind.is_agent()).map_or_else(
        || back(code),
        |kind| {
            see_other(format!(
                "/credentials?notice={code}#pool-{}",
                kind.wire_name()
            ))
        },
    )
}

fn posted_kind(form: &HashMap<String, String>) -> Option<CredentialKind> {
    CredentialKind::from_wire_name(form.get("kind")?)
}

/// A form priority: empty is none, else ASCII digits that fit a `u32`.
fn form_priority(raw: Option<&str>) -> Result<Option<u32>, ()> {
    match raw.unwrap_or_default() {
        "" => Ok(None),
        text if text.bytes().all(|b| b.is_ascii_digit()) => {
            text.parse::<u32>().map(Some).map_err(|_| ())
        }
        _ => Err(()),
    }
}

struct Row {
    kind: &'static str,
    host: String,
    id: Option<i64>,
    fingerprint: String,
    login: String,
    expires: String,
    last_used: String,
}

async fn rows(web: &Backend, user_id: i64) -> Result<Vec<Row>> {
    let listed = web
        .service
        .list(user_id)
        .await
        .map_err(|_| fail(AuthError::Internal))?
        .credentials;
    let extras: Vec<(i64, Option<String>, Option<String>)> = sqlx::query_as(EXTRAS)
        .bind(user_id)
        .fetch_all(&web.pool)
        .await
        .map_err(|_| fail(AuthError::Internal))?;
    let mut out = Vec::new();
    for kind in CredentialKind::ALL
        .into_iter()
        .filter(|kind| !kind.is_agent())
    {
        let mut found: Vec<_> = listed
            .iter()
            .filter(|c| c.kind == kind.wire_name())
            .collect();
        found.sort_by(|a, b| a.host.cmp(&b.host));
        if found.is_empty() {
            out.push(Row {
                kind: kind.wire_name(),
                host: String::new(),
                id: None,
                fingerprint: String::new(),
                login: String::new(),
                expires: String::new(),
                last_used: String::new(),
            });
        }
        for c in found {
            let id = i64::try_from(c.id).ok();
            let extra = extras.iter().find(|(row, ..)| Some(*row) == id);
            out.push(Row {
                kind: kind.wire_name(),
                host: c.host.clone(),
                id,
                fingerprint: c.fingerprint.clone(),
                login: c.login.clone().unwrap_or_default(),
                expires: extra
                    .and_then(|(_, expires, _)| expires.clone())
                    .unwrap_or_default(),
                last_used: extra
                    .and_then(|(.., used)| used.clone())
                    .unwrap_or_default(),
            });
        }
    }
    Ok(out)
}

async fn host_names(web: &Backend) -> Result<Vec<String>> {
    Ok(HostStore::new(web.pool.clone())
        .list()
        .await
        .map_err(|_| fail(AuthError::Internal))?
        .into_iter()
        .map(|row| row.host)
        .collect())
}

/// The put form: kind, label, priority, host and value. A full Pool's kind stays selectable,
/// marked full, so an existing label can be replaced; the store refuses a ninth member. The host select lists every registered host except `github.com`, which the
/// empty-valued default option already stands for, and the service decides which kind fits
/// which host. Agent kinds ignore the host and forge kinds the label.
#[component]
async fn put_form(csrf: &str, hosts: &[String], full: &[CredentialKind]) -> Result<impl View> {
    let max_priority = MAX_PRIORITY.to_string();
    let label_help = format!(
        "{LABEL_RULE} Saving an existing label replaces that credential's value. A removed label can be reused. Forge kinds ignore the label."
    );
    Ok(view! {
                <form class="put-form mt-1 flex flex-wrap items-end gap-3" method="post" action="/credentials/put" autocomplete="off">
                    <input type="hidden" name="csrf" value=(csrf)>
                    <fieldset class="fieldset">
                        <label class="label" for="credential-kind">"Kind"</label>
                        <select class="select select-sm" id="credential-kind" name="kind">
                            for kind in CredentialKind::ALL {
                                if full.contains(&kind) {
                                    <option value=(kind.wire_name())>(format!("{} (full)", kind_name(kind)))</option>
                                } else {
                                    <option value=(kind.wire_name())>(kind_name(kind))</option>
                                }
                            }
                        </select>
                    </fieldset>
                    <fieldset class="fieldset">
                        <label class="label" for="credential-label">"Label"</label>
                        <input class="input input-sm" id="credential-label" type="text" name="label" maxlength="64" autocomplete="off" aria-describedby="credential-label-help">
                        <span class="text-meta" id="credential-label-help">(label_help.as_str())</span>
                    </fieldset>
                    <fieldset class="fieldset">
                        <label class="label" for="credential-priority">"Priority"</label>
                        <input class="input input-sm" id="credential-priority" type="number" name="priority" min="0" max=(max_priority.as_str()) step="1" placeholder="100" aria-describedby="credential-priority-help">
                        <span class="text-meta" id="credential-priority-help">"Lower is picked first. Empty keeps the current priority, or 100 for a new label."</span>
                    </fieldset>
                    <fieldset class="fieldset">
                        <label class="label" for="credential-host">"Host"</label>
                        <select class="select select-sm" id="credential-host" name="host" aria-describedby="credential-host-help">
                            <option value="">"default (github.com)"</option>
                            for host in hosts.iter().filter(|host| host.as_str() != GITHUB_HOST) {
                                <option value=(host.as_str())>(host.as_str())</option>
                            }
                        </select>
                        <span class="text-meta" id="credential-host-help">"Forge kinds only."</span>
                    </fieldset>
                    <fieldset class="fieldset">
                        <label class="label" for="credential-value">"Value"</label>
                        <input class="input input-sm" id="credential-value" type="password" name="value" autocomplete="off" required="">
                    </fieldset>
                    <button class="btn btn-sm btn-primary" type="submit">"Save"</button>
                </form>
    })
}

async fn pool_sections(web: &Backend, user_id: i64) -> Result<Vec<Section>> {
    let reply = web
        .service
        .pools(user_id)
        .await
        .map_err(|_| fail(AuthError::Internal))?;
    Ok(sections(&reply))
}

#[page("/credentials")]
async fn credentials_page(cx: &Cx) -> Result<impl View> {
    let auth = auth(cx)?;
    let web = credentials(cx)?;
    let Some(session) = current(cx, auth).await? else {
        return Err(see_other("/login").into());
    };
    let rows = rows(web, session.user_id).await?;
    let pools = pool_sections(web, session.user_id).await?;
    let full: Vec<CredentialKind> = pools.iter().filter(|s| s.full()).map(|s| s.kind).collect();
    let hosts = host_names(web).await?;
    let notice = notice_code(cx).and_then(|code| Some((notice_class(code), notice_text(code)?)));
    let csrf = String::from_utf8_lossy(session.csrf.expose()).into_owned();
    Ok(view! {
        shell(title: "fleet credentials", active: Nav::Credentials, user: session.username.as_str(), csrf: csrf.as_str(), mode: "",
                <header class="mb-3 flex min-w-0 flex-wrap items-center gap-3 border-b border-base-300 pb-2 text-xs">
                    <span class="text-primary">"$"</span>
                    <h1 class="text-sm font-bold">"Credentials"</h1>
                    <a class="link link-hover ml-auto" href="/account">"Account"</a>
                </header>
                if let Some((class, text)) = notice {
                    <p id="notice" role="status" class=(format!("{class} mb-2"))>(text)</p>
                }
                <div class="content-list">
                for section in &pools {
                    pool_section(section: section, csrf: csrf.as_str(), outcome: notice)
                }
                <h2 class="mb-1 mt-6 text-sm font-bold">"Forge credentials"</h2>
                <div class="overflow-x-auto">
                <table class="table table-xs">
                    <thead>
                        <tr>
                            <th>"Kind"</th>
                            <th>"Host"</th>
                            <th>"Status"</th>
                            <th>"Login"</th>
                            <th>"Fingerprint"</th>
                            <th>"Expires"</th>
                            <th>"Last used"</th>
                            <th class="text-right">"Actions"</th>
                        </tr>
                    </thead>
                    <tbody>
                        for row in rows {
                            <tr data-kind=(row.kind) data-host=(row.host.as_str())>
                                <td>(row.kind)</td>
                                <td>(row.host.as_str())</td>
                                if let Some(id) = row.id {
                                    <td><span class="badge badge-sm badge-success">"stored"</span></td>
                                    <td>(row.login)</td>
                                    <td>(row.fingerprint)</td>
                                    <td>(if row.expires.is_empty() { "none".to_owned() } else { row.expires })</td>
                                    <td>(if row.last_used.is_empty() { "never".to_owned() } else { row.last_used })</td>
                                    <td class="text-right">
                                        <form class="inline" method="post" action="/credentials/delete">
                                            <input type="hidden" name="csrf" value=(csrf.as_str())>
                                            <input type="hidden" name="id" value=(id.to_string())>
                                            <input type="hidden" name="host" value=(row.host.as_str())>
                                            <button class="btn btn-xs btn-outline btn-error" type="submit">"Delete"</button>
                                        </form>
                                        if row.kind == CredentialKind::GithubPat.wire_name() || row.kind == CredentialKind::GithubApp.wire_name() {
                                            <form class="inline" method="post" action="/credentials/verify">
                                                <input type="hidden" name="csrf" value=(csrf.as_str())>
                                                <input type="hidden" name="id" value=(id.to_string())>
                                                <button class="btn btn-xs btn-outline" type="submit">"Verify"</button>
                                            </form>
                                        }
                                    </td>
                                } else {
                                    <td><span class="badge badge-sm badge-ghost">"not set"</span></td>
                                    <td></td>
                                    <td></td>
                                    <td></td>
                                    <td></td>
                                    <td></td>
                                }
                            </tr>
                        }
                    </tbody>
                </table>
                </div>
                <h2 class="mb-1 mt-6 text-sm font-bold">"Add a credential"</h2>
                put_form(csrf: csrf.as_str(), hosts: hosts.as_slice(), full: full.as_slice())
                </div>
            )
    })
}

async fn gate<'a>(cx: &'a Cx, form: &HashMap<String, String>) -> Result<(i64, &'a Backend)> {
    let auth = auth(cx)?;
    let web = credentials(cx)?;
    let session = signed_in(cx, auth).await?;
    if !csrf_matches(&session, form.get("csrf").map(String::as_str)) {
        return Err(topcoat::router::error::forbidden().into());
    }
    Ok((session.user_id, web))
}

fn row_id(form: &HashMap<String, String>) -> Option<u64> {
    form.get("id")?.parse().ok()
}

#[route(POST "/credentials/put")]
async fn put(cx: &Cx, Form(mut form): Form<HashMap<String, String>>) -> Result<SeeOther> {
    let (user_id, web) = gate(cx, &form).await?;
    let kind = posted_kind(&form);
    let agent = kind.is_some_and(CredentialKind::is_agent);
    let (label, priority) = if agent {
        let label = form.remove("label").filter(|label| !label.is_empty());
        let Ok(priority) = form_priority(form.get("priority").map(String::as_str)) else {
            return Ok(back_to(PRIORITY_INVALID, kind));
        };
        (label, priority)
    } else {
        (None, None)
    };
    let request = PutCredentialRequest {
        kind: form.remove("kind").unwrap_or_default(),
        shape: STATIC_SECRET.to_owned(),
        value: form.remove("value").unwrap_or_default(),
        expires_at_ms: None,
        host: if agent {
            String::new()
        } else {
            form.remove("host").unwrap_or_default()
        },
        label,
        priority,
    };
    match web.service.put(user_id, request).await {
        Ok(_) => Ok(back_to("saved", kind)),
        Err(status) => Ok(back_to(notice_for(&status), kind)),
    }
}

#[route(POST "/credentials/enable")]
async fn enable(cx: &Cx, Form(form): Form<HashMap<String, String>>) -> Result<SeeOther> {
    let (user_id, web) = gate(cx, &form).await?;
    let Some(id) = row_id(&form) else {
        return Ok(back("not_found"));
    };
    match web
        .service
        .enable(user_id, &EnableCredentialRequest { id })
        .await
    {
        Ok(reply) => {
            let kind = reply
                .member
                .and_then(|member| member.credential)
                .and_then(|info| CredentialKind::from_wire_name(&info.kind));
            Ok(back_to(ENABLED, kind))
        }
        Err(status) => Ok(back_to(notice_for(&status), posted_kind(&form))),
    }
}

fn missing() -> topcoat::Error {
    not_found().into()
}

fn query_id(cx: &Cx) -> Option<u64> {
    let query = uri(cx).query()?;
    let (_, raw) = url::form_urlencoded::parse(query.as_bytes()).find(|(key, _)| key == "id")?;
    raw.parse().ok()
}

#[page("/credentials/remove")]
async fn remove_page(cx: &Cx) -> Result<impl View> {
    let auth = auth(cx)?;
    let web = credentials(cx)?;
    let Some(session) = current(cx, auth).await? else {
        return Err(see_other("/login").into());
    };
    let id = query_id(cx).ok_or_else(missing)?;
    let pools = pool_sections(web, session.user_id).await?;
    let (section, member) = pools
        .iter()
        .find_map(|s| s.members.iter().find(|m| m.id == id).map(|m| (s, m)))
        .ok_or_else(missing)?;
    let kind = section.kind;
    let last = section.last_usable(id);
    let title = format!("Remove {}?", member.label);
    let label = member.label.clone();
    let fingerprint = member.fingerprint.clone();
    let priority = member.priority.to_string();
    let cancel = format!("/credentials#pool-{}", kind.wire_name());
    let csrf = String::from_utf8_lossy(session.csrf.expose()).into_owned();
    Ok(view! {
        shell(title: "fleet credentials", active: Nav::Credentials, user: session.username.as_str(), csrf: csrf.as_str(), mode: "",
                <div class="content-form">
                <header class="mb-3 flex min-w-0 flex-wrap items-center gap-3 border-b border-base-300 pb-2 text-xs">
                    <h1 class="text-sm font-bold">(title.as_str())</h1>
                </header>
                <dl class="meta-grid">
                    <dt>"Kind"</dt>
                    <dd>(kind_name(kind))</dd>
                    <dt>"Label"</dt>
                    <dd>(label)</dd>
                    <dt>"Fingerprint"</dt>
                    <dd class="data font-mono break-all">(fingerprint)</dd>
                    <dt>"Priority"</dt>
                    <dd class="tnum">(priority)</dd>
                </dl>
                <p class="mt-4 text-small">"Jobs stop using this credential. A running job keeps it until it ends. This cannot be undone."</p>
                if last {
                    <p class="notice notice-warning mt-3 text-small">"This is the last usable credential of this kind. Jobs of this kind will fail until you add another."</p>
                }
                <form class="mt-4 flex items-center gap-3" method="post" action="/credentials/delete">
                    <input type="hidden" name="csrf" value=(csrf.as_str())>
                    <input type="hidden" name="id" value=(id.to_string())>
                    <input type="hidden" name="host" value="">
                    <input type="hidden" name="kind" value=(kind.wire_name())>
                    <button class="btn btn-sm btn-error" type="submit">"Remove credential"</button>
                    <a class="link" href=(cancel.as_str())>"Cancel"</a>
                </form>
                </div>
            )
    })
}

#[route(POST "/credentials/delete")]
async fn delete(cx: &Cx, Form(mut form): Form<HashMap<String, String>>) -> Result<SeeOther> {
    let (user_id, web) = gate(cx, &form).await?;
    let kind = posted_kind(&form);
    let Some(id) = row_id(&form) else {
        return Ok(back_to("not_found", kind));
    };
    match web
        .service
        .delete(
            user_id,
            &DeleteCredentialRequest {
                id,
                host: form.remove("host").unwrap_or_default(),
            },
        )
        .await
    {
        Ok(_) => Ok(back_to("deleted", kind)),
        Err(status) => Ok(back_to(notice_for(&status), kind)),
    }
}

#[route(POST "/credentials/verify")]
async fn verify(cx: &Cx, Form(form): Form<HashMap<String, String>>) -> Result<SeeOther> {
    let (user_id, web) = gate(cx, &form).await?;
    let Some(id) = row_id(&form) else {
        return Ok(back("not_found"));
    };
    match web
        .service
        .verify(user_id, &VerifyCredentialRequest { id })
        .await
    {
        Ok(reply) if reply.valid => Ok(back("verified")),
        Ok(_) => Ok(back("invalid_token")),
        Err(status) => Ok(back(notice_for(&status))),
    }
}

#[cfg(test)]
mod notice_tests {
    use super::*;
    use fleet_core::pool::MAX_POOL_SIZE;
    use topcoat::view::ViewExt;

    async fn host_select(hosts: &[&str]) -> String {
        let hosts: Vec<String> = hosts.iter().map(|h| (*h).to_owned()).collect();
        let cx = Cx::default();
        let handle = view! { cx => put_form(csrf: "tok", hosts: hosts.as_slice(), full: &[]) }
            .single()
            .await
            .expect("view");
        let html = handle.render(&cx);
        let start = html.find("id=\"credential-host\"").expect("host select");
        let select = &html[start
            ..html[start..]
                .find("</select>")
                .map(|e| start + e)
                .expect("end")];
        select.to_owned()
    }

    fn values(select: &str) -> Vec<&str> {
        select
            .split("<option value=\"")
            .skip(1)
            .map(|o| o.split('"').next().unwrap_or_default())
            .collect()
    }

    #[tokio::test]
    async fn the_host_select_lists_github_com_once_and_keeps_custom_hosts() {
        let select = host_select(&["github.com", "git.example.test"]).await;
        assert_eq!(select.matches("github.com").count(), 1);
        assert_eq!(values(&select), ["", "git.example.test"]);
    }

    #[tokio::test]
    async fn the_label_help_states_the_label_invalid_rule() {
        let cx = Cx::default();
        let handle = view! { cx => put_form(csrf: "tok", hosts: &[], full: &[]) }
            .single()
            .await
            .expect("view");
        let html = handle.render(&cx);
        let start = html.find("id=\"credential-label-help\">").expect("help");
        let help = &html[start
            ..html[start..]
                .find("</span>")
                .map_or(html.len(), |e| start + e)];
        assert!(
            help.contains(notice_text(LABEL_INVALID).unwrap_or("missing")),
            "{help}"
        );
    }

    #[tokio::test]
    async fn the_default_option_posts_an_empty_host() {
        let select = host_select(&[]).await;
        assert_eq!(select.matches("github.com").count(), 1);
        assert_eq!(values(&select), [""]);
    }

    #[test]
    fn pool_notice_codes_are_new_and_their_text_matches_the_server_bounds() {
        for (code, _) in POOL_NOTICES {
            assert_eq!(CredentialNotice::from_code(code), None, "{code}");
            assert!(notice_text(code).is_some(), "{code}");
        }
        assert!(
            notice_text(POOL_FULL)
                .unwrap_or_default()
                .contains(&format!(" {MAX_POOL_SIZE} "))
        );
        assert!(
            notice_text(PRIORITY_INVALID)
                .unwrap_or_default()
                .contains(&format!(" {MAX_PRIORITY}."))
        );
        assert!(
            notice_text(LABEL_INVALID)
                .unwrap_or_default()
                .contains(&format!(" {} ", fleet_core::pool::MAX_LABEL_BYTES))
        );
    }

    #[test]
    fn store_refusals_map_to_the_pool_notices() {
        assert_eq!(
            notice_for(&Status::resource_exhausted(ERR_POOL_FULL)),
            POOL_FULL
        );
        assert_eq!(
            notice_for(&Status::invalid_argument(ERR_INVALID_LABEL)),
            LABEL_INVALID
        );
        assert_eq!(
            notice_for(&Status::invalid_argument(ERR_INVALID_PRIORITY)),
            PRIORITY_INVALID
        );
        assert_eq!(notice_for(&Status::invalid_argument("other")), "invalid");
    }

    #[test]
    fn a_form_priority_takes_ascii_digits_only() {
        assert_eq!(form_priority(None), Ok(None));
        assert_eq!(form_priority(Some("")), Ok(None));
        assert_eq!(form_priority(Some("0")), Ok(Some(0)));
        assert_eq!(
            form_priority(Some(&MAX_PRIORITY.to_string())),
            Ok(Some(MAX_PRIORITY))
        );
        assert_eq!(
            form_priority(Some(&(MAX_PRIORITY + 1).to_string())),
            Ok(Some(MAX_PRIORITY + 1))
        );
        for bad in ["+1", "-1", " 1", "1e2", "99999999999"] {
            assert_eq!(form_priority(Some(bad)), Err(()), "{bad}");
        }
    }

    #[test]
    fn a_missing_job_repo_maps_to_no_job_and_other_preconditions_to_no_verifier() {
        let no_job = Status::failed_precondition(fleet_proto::PRECONDITION_NO_VERIFY_REPO);
        assert_eq!(notice_for(&no_job), "no_job");
        let other = Status::failed_precondition("this credential kind cannot be verified");
        assert_eq!(notice_for(&other), "no_verifier");
    }
}
