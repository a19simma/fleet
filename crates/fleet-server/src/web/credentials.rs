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
use std::collections::HashMap;
use std::sync::Arc;

use fleet_core::credential::{CredentialKind, GITHUB_HOST};
use fleet_proto::CredentialNotice;
use fleet_proto::v1::{DeleteCredentialRequest, PutCredentialRequest, VerifyCredentialRequest};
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
use crate::cred::CredentialService;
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

fn notice_text(code: &str) -> Option<&'static str> {
    CredentialNotice::from_code(code).map(CredentialNotice::text)
}

/// The DESIGN.md notice class of an outcome code: success for a completed action, else error.
fn notice_class(code: &str) -> &'static str {
    match code {
        "saved" | "deleted" | "verified" => "notice notice-success text-small",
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
    CredentialNotice::for_status(status).code()
}

fn back(code: &str) -> SeeOther {
    see_other(format!("/credentials?notice={code}"))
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
    for kind in CredentialKind::ALL {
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

/// The put form: kind, host and value. The host select lists every registered host except
/// `github.com`, which the empty-valued default option already stands for, and the service
/// decides which kind fits which host.
#[component]
async fn put_form(csrf: &str, hosts: &[String]) -> Result<impl View> {
    Ok(view! {
                <form class="put-form mt-1 flex flex-wrap items-end gap-3" method="post" action="/credentials/put" autocomplete="off">
                    <input type="hidden" name="csrf" value=(csrf)>
                    <fieldset class="fieldset">
                        <label class="label" for="credential-kind">"Kind"</label>
                        <select class="select select-sm" id="credential-kind" name="kind">
                            for kind in CredentialKind::ALL {
                                <option value=(kind.wire_name())>(kind.wire_name())</option>
                            }
                        </select>
                    </fieldset>
                    <fieldset class="fieldset">
                        <label class="label" for="credential-host">"Host"</label>
                        <select class="select select-sm" id="credential-host" name="host" aria-describedby="credential-host-help">
                            <option value="">"default (github.com)"</option>
                            for host in hosts.iter().filter(|host| host.as_str() != GITHUB_HOST) {
                                <option value=(host.as_str())>(host.as_str())</option>
                            }
                        </select>
                        <span class="text-meta" id="credential-host-help">"Empty is github.com. A Forgejo token needs its host."</span>
                    </fieldset>
                    <fieldset class="fieldset">
                        <label class="label" for="credential-value">"Value"</label>
                        <input class="input input-sm" id="credential-value" type="password" name="value" autocomplete="off" required="">
                    </fieldset>
                    <button class="btn btn-sm btn-primary" type="submit">"Save"</button>
                </form>
    })
}

#[page("/credentials")]
async fn credentials_page(cx: &Cx) -> Result<impl View> {
    let auth = auth(cx)?;
    let web = credentials(cx)?;
    let Some(session) = current(cx, auth).await? else {
        return Err(see_other("/login").into());
    };
    let rows = rows(web, session.user_id).await?;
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
                put_form(csrf: csrf.as_str(), hosts: hosts.as_slice())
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
    let request = PutCredentialRequest {
        kind: form.remove("kind").unwrap_or_default(),
        shape: STATIC_SECRET.to_owned(),
        value: form.remove("value").unwrap_or_default(),
        expires_at_ms: None,
        host: form.remove("host").unwrap_or_default(),
    };
    match web.service.put(user_id, request).await {
        Ok(_) => Ok(back("saved")),
        Err(status) => Ok(back(notice_for(&status))),
    }
}

#[route(POST "/credentials/delete")]
async fn delete(cx: &Cx, Form(mut form): Form<HashMap<String, String>>) -> Result<SeeOther> {
    let (user_id, web) = gate(cx, &form).await?;
    let Some(id) = row_id(&form) else {
        return Ok(back("not_found"));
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
        Ok(_) => Ok(back("deleted")),
        Err(status) => Ok(back(notice_for(&status))),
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
    use topcoat::view::ViewExt;

    async fn host_select(hosts: &[&str]) -> String {
        let hosts: Vec<String> = hosts.iter().map(|h| (*h).to_owned()).collect();
        let cx = Cx::default();
        let handle = view! { cx => put_form(csrf: "tok", hosts: hosts.as_slice()) }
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
    async fn the_default_option_posts_an_empty_host() {
        let select = host_select(&[]).await;
        assert_eq!(select.matches("github.com").count(), 1);
        assert_eq!(values(&select), [""]);
    }

    #[test]
    fn a_missing_job_repo_maps_to_no_job_and_other_preconditions_to_no_verifier() {
        let no_job = Status::failed_precondition(fleet_proto::PRECONDITION_NO_VERIFY_REPO);
        assert_eq!(notice_for(&no_job), "no_job");
        let other = Status::failed_precondition("this credential kind cannot be verified");
        assert_eq!(notice_for(&other), "no_verifier");
    }
}
