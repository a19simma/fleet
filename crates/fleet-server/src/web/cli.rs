//! The CLI sign-in pages (ADR-0097, ADR-0098): code entry, the confirm page and the decision.
//!
//! A signed-in User opens `/cli`, types the code from the terminal, and is sent to
//! `/cli/confirm/{id}`, where `id` is an opaque handle. A loopback CLI opens the confirm page
//! directly. The decision POST answers with HTML and never a redirect, so the callback link
//! to the loopback port is a plain navigation. Every wrong, expired and used code gets the same
//! answer, and no page repeats a submitted value. A signed-out request is sent to `/login` and
//! no decision crosses the login.

use std::collections::HashMap;

use topcoat::{
    Result,
    context::Cx,
    router::{
        HeaderValue, StatusCode,
        content::Form,
        error::{bad_request, forbidden, see_other},
        header, page, path_param,
        request::uri,
        response::response_headers,
        route,
    },
    view::{View, component, view},
};

use super::layout::bare;
use super::pages::{auth, csrf_matches, current};
use super::passkeys::{AuthError, SessionInfo, WebAuth};
use crate::cred::cli_login::{
    CODE_FAILURE_WINDOW, CliLoginError, Decided, Decision, Description, Handle, SignInCode,
};

/// Path of the code entry page.
const CLI_PATH: &str = "/cli";

/// Prefix of a confirm page path; the handle follows.
const CONFIRM_PREFIX: &str = "/cli/confirm/";

/// Longest `next` value the login page reads, in bytes.
const MAX_NEXT_BYTES: usize = 128;

const LOGIN_FOR_CODE: &str = "/login?next=%2Fcli";
const LOGIN_AFTER_POST: &str = "/login?next=/cli";
const NO_HOST: &str = "No host name sent";
const CALLBACK_PATH: &str = "/callback";
const LOOPBACK_ORIGIN: &str = "http://127.0.0.1";

/// URL path of the embedded script of the loopback success page.
pub(super) const CLI_SCRIPT_PATH: &str = "/static/cli.js";

/// Script that sends the browser to the loopback callback, compiled into the binary.
pub const CLI_JS: &str = include_str!("../../assets/cli.js");

path_param!(id);

/// A `next` value of the login page: `/cli` or `/cli/confirm/` and a handle.
pub(super) struct NextPath(String);

impl NextPath {
    /// Parses the value against the closed grammar. Anything else is `None`.
    pub(super) fn parse(raw: &str) -> Option<Self> {
        if raw.len() > MAX_NEXT_BYTES {
            return None;
        }
        if raw == CLI_PATH {
            return Some(Self(raw.to_owned()));
        }
        let handle = raw.strip_prefix(CONFIRM_PREFIX)?;
        Handle::new(handle).ok()?;
        Some(Self(raw.to_owned()))
    }

    pub(super) fn from_query(cx: &Cx) -> Option<Self> {
        let query = uri(cx).query()?;
        let value = url::form_urlencoded::parse(query.as_bytes())
            .find_map(|(key, value)| (key == "next").then(|| value.into_owned()))?;
        Self::parse(&value)
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

struct Facts {
    username: String,
    ip: String,
    label: String,
    started: String,
    age: String,
    loopback: bool,
    action: String,
}

enum Outcome {
    Code { error: bool },
    TooMany,
    Dead,
    Confirm(Box<Facts>),
    Denied,
    Device,
    Loopback(String),
}

impl Outcome {
    const fn status(&self) -> StatusCode {
        match self {
            Self::Code { error: true } | Self::Dead => StatusCode::BAD_REQUEST,
            Self::TooMany => StatusCode::TOO_MANY_REQUESTS,
            _ => StatusCode::OK,
        }
    }

    const fn title(&self) -> &'static str {
        match self {
            Self::Confirm(_) => "fleet approve CLI sign-in",
            Self::Loopback(_) | Self::Device => "fleet CLI approved",
            _ => "fleet CLI sign-in",
        }
    }

    const fn mode(&self) -> &'static str {
        match self {
            Self::Confirm(_) => "cli-confirm",
            Self::Loopback(_) | Self::Device => "cli-done",
            _ => "cli",
        }
    }

    const fn wide(&self) -> bool {
        matches!(self, Self::Confirm(_))
    }
}

fn csrf_text(session: &SessionInfo) -> String {
    String::from_utf8_lossy(session.csrf.expose()).into_owned()
}

fn utc_text(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let rem = secs.rem_euclid(86_400);
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn age_text(delta_ms: i64) -> String {
    let mins = delta_ms.max(0) / 60_000;
    match mins {
        0 => "just now".to_owned(),
        1..=59 => format!("{mins} min ago"),
        _ => format!("{} h ago", mins / 60),
    }
}

fn facts(session: &SessionInfo, description: Description, now_ms: i64, handle: &str) -> Facts {
    Facts {
        username: session.username.clone(),
        ip: description.client_ip,
        label: description.label,
        started: utc_text(description.started_at_ms),
        age: age_text(now_ms - description.started_at_ms),
        loopback: description.loopback,
        action: format!("{CONFIRM_PREFIX}{handle}"),
    }
}

fn callback_href(port: u16, code: &str, state: &str) -> String {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("code", code)
        .append_pair("state", state)
        .finish();
    format!("{LOOPBACK_ORIGIN}:{port}{CALLBACK_PATH}?{query}")
}

fn db_failure(error: &CliLoginError) -> topcoat::Error {
    tracing::error!(error = %error, "cli sign-in page call failed");
    super::pages::fail(AuthError::Internal)
}

async fn session_or_login(cx: &Cx, auth: &WebAuth, to: &'static str) -> Result<SessionInfo> {
    current(cx, auth)
        .await?
        .ok_or_else(|| topcoat::Error::from(see_other(to)))
}

fn presented<'a>(form: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    form.get(key).map(String::as_str)
}

#[component]
async fn dead_sentence() -> Result<impl View> {
    Ok(view! {
        "That code did not work. Check it against your terminal, or run "
        <code>"fleet auth login"</code>
        " for a new one."
    })
}

#[component]
async fn code_card(csrf: &str, error: bool) -> Result<impl View> {
    Ok(view! {
        <h1 class="mb-3 text-sm font-bold"><span class="text-primary" aria-hidden="true">"$"</span> " Sign in the CLI"</h1>
        <p class="mb-3 text-xs">"Enter the code shown in your terminal."</p>
        if error {
            <p class="notice notice-error mb-3 text-xs" id="code-error" role="alert">dead_sentence()</p>
        }
        <form class="flex flex-col gap-3" method="post" action="/cli" autocomplete="off">
            <input type="hidden" name="csrf" value=(csrf)>
            <fieldset class="fieldset">
                <label class="label" for="code">"Code"</label>
                if error {
                    <input class="input input-md w-full font-mono text-xl tracking-widest uppercase" id="code" name="code" type="text" required="" autocomplete="off" autocapitalize="characters" autocorrect="off" spellcheck="false" inputmode="text" maxlength="16" aria-invalid="true" aria-describedby="code-error code-hint" autofocus="">
                } else {
                    <input class="input input-md w-full font-mono text-xl tracking-widest uppercase" id="code" name="code" type="text" required="" autocomplete="off" autocapitalize="characters" autocorrect="off" spellcheck="false" inputmode="text" maxlength="16" aria-describedby="code-hint" autofocus="">
                }
                <p class="text-xs" id="code-hint">"8 characters, like BCDF-GHJK. Case and dashes do not matter."</p>
            </fieldset>
            <button class="btn btn-primary btn-md" type="submit">"Continue"</button>
        </form>
        <p class="mt-3 text-xs text-base-content/60">"No code? Run " <code>"fleet auth login"</code> " in your terminal."</p>
    })
}

#[component]
async fn confirm_card(facts: &Facts, csrf: &str) -> Result<impl View> {
    Ok(view! {
        <h1 class="mb-3 text-sm font-bold"><span class="text-primary" aria-hidden="true">"$"</span> " Approve CLI sign-in?"</h1>
        <p class="notice notice-warning mb-3 text-xs" role="note">"Approve only if you started " <code>"fleet auth login"</code> " yourself just now."</p>
        <dl class="meta-grid-stack mb-3">
            <dt>"Account"</dt>
            <dd id="fact-account">(facts.username.as_str())</dd>
            <dt>"Requested from"</dt>
            <dd class="data font-mono" id="fact-ip">(facts.ip.as_str())</dd>
            <dt>"CLI host"</dt>
            <dd id="fact-host">
                if facts.label.is_empty() {
                    <span class="text-base-content/60">(NO_HOST)</span>
                } else {
                    <bdi class="font-mono">(facts.label.as_str())</bdi>
                }
                <span class="block text-xs text-base-content/60">"Reported by the CLI. Not verified."</span>
            </dd>
            <dt>"Started"</dt>
            <dd class="data tabular-nums" id="fact-started">(facts.started.as_str()) " (" (facts.age.as_str()) ")"</dd>
            <dt>"Method"</dt>
            <dd id="fact-method">
                if facts.loopback {
                    "Browser on the computer running the CLI"
                } else {
                    "Code typed in this browser"
                }
            </dd>
        </dl>
        <p class="mb-3 text-xs">"Approving gives the CLI a token for your account. Revoke it later on the " <a class="link" href="/tokens">"Tokens"</a> " page."</p>
        <form class="flex flex-col gap-2 sm:flex-row" method="post" action=(facts.action.as_str())>
            <input type="hidden" name="csrf" value=(csrf)>
            <button class="btn btn-primary btn-md w-full sm:w-auto" type="submit" name="decision" value="approve">"Approve"</button>
            <button class="btn btn-outline btn-md w-full sm:w-auto" type="submit" name="decision" value="deny">"Deny"</button>
        </form>
    })
}

#[component]
async fn done_card(outcome: &Outcome) -> Result<impl View> {
    Ok(view! {
        if let Outcome::Loopback(href) = outcome {
            <h1 class="mb-3 text-sm font-bold"><span class="text-primary" aria-hidden="true">"$"</span> " Approved"</h1>
            <p class="notice notice-success mb-3 text-xs">"Returning to the CLI on this computer. If nothing happens, use the button."</p>
            <a id="callback" class="btn btn-primary btn-md" href=(href.as_str())>"Return to the CLI"</a>
            <p id="status" role="status" class="mt-3 text-xs"></p>
            <script src=(CLI_SCRIPT_PATH) defer=""></script>
        } else {
            <h1 class="mb-3 text-sm font-bold"><span class="text-primary" aria-hidden="true">"$"</span> " Approved"</h1>
            <p class="notice notice-success text-xs">"Return to your terminal. The CLI signs in within a few seconds. You can close this tab."</p>
        }
    })
}

#[component]
async fn card(outcome: &Outcome, csrf: &str) -> Result<impl View> {
    let minutes = (CODE_FAILURE_WINDOW.as_secs() / 60).to_string();
    Ok(view! {
        if let Outcome::Code { error } = outcome {
            code_card(csrf: csrf, error: *error)
        } else if let Outcome::Confirm(facts) = outcome {
            confirm_card(facts: facts, csrf: csrf)
        } else if matches!(outcome, Outcome::TooMany) {
            <h1 class="mb-3 text-sm font-bold"><span class="text-primary" aria-hidden="true">"$"</span> " Too many attempts"</h1>
            <p class="notice notice-error mb-3 text-xs" id="too-many">"Too many wrong codes. Wait " (minutes.as_str()) " minutes, then try again."</p>
            <a class="link text-xs" href="/cli">"Back to the CLI sign-in"</a>
        } else if matches!(outcome, Outcome::Denied) {
            <h1 class="mb-3 text-sm font-bold"><span class="text-primary" aria-hidden="true">"$"</span> " Denied"</h1>
            <p class="notice text-xs" id="denied">"No token was issued and the code no longer works. If you did not start this, nothing else is needed. To try again, run " <code>"fleet auth login"</code> "."</p>
        } else if matches!(outcome, Outcome::Dead) {
            <h1 class="mb-3 text-sm font-bold"><span class="text-primary" aria-hidden="true">"$"</span> " Sign-in request ended"</h1>
            <p class="notice notice-error mb-3 text-xs" id="dead" role="alert">dead_sentence()</p>
            <a class="link text-xs" href="/cli">"Enter a code"</a>
        } else {
            done_card(outcome: outcome)
        }
    })
}

#[component]
async fn cli_page(outcome: &Outcome, csrf: &str) -> Result<impl View> {
    Ok(view! {
        bare(title: outcome.title(), mode: outcome.mode(), wide: outcome.wide(), next: "",
            card(outcome: outcome, csrf: csrf)
        )
    })
}

#[page("/cli")]
async fn code_page(cx: &Cx) -> Result<impl View> {
    let auth = auth(cx)?;
    let session = session_or_login(cx, auth, LOGIN_FOR_CODE).await?;
    let csrf = csrf_text(&session);
    let outcome = Outcome::Code { error: false };
    Ok(view! { cx =>
        (outcome.status())
        cli_page(outcome: &outcome, csrf: csrf.as_str())
    })
}

#[page(POST "/cli")]
async fn claim(cx: &Cx, Form(form): Form<HashMap<String, String>>) -> Result<impl View> {
    let auth = auth(cx)?;
    let session = session_or_login(cx, auth, LOGIN_AFTER_POST).await?;
    if !csrf_matches(&session, presented(&form, "csrf")) {
        return Err(forbidden().into());
    }
    let outcome = match SignInCode::parse(presented(&form, "code").unwrap_or("")) {
        Err(_) => Outcome::Code { error: true },
        Ok(code) => match auth.cli_logins().claim_code(session.user_id, &code).await {
            Ok(handle) => {
                let handle = String::from_utf8_lossy(handle.expose()).into_owned();
                return Err(see_other(format!("{CONFIRM_PREFIX}{handle}")).into());
            }
            Err(CliLoginError::Invalid) => Outcome::Code { error: true },
            Err(CliLoginError::TooManyAttempts) => {
                let wait = HeaderValue::from(CODE_FAILURE_WINDOW.as_secs());
                response_headers(cx).append(header::RETRY_AFTER, wait);
                Outcome::TooMany
            }
            Err(other) => return Err(db_failure(&other)),
        },
    };
    let csrf = csrf_text(&session);
    Ok(view! { cx =>
        (outcome.status())
        cli_page(outcome: &outcome, csrf: csrf.as_str())
    })
}

#[page("/cli/confirm/{id}")]
async fn confirm_page(cx: &Cx) -> Result<impl View> {
    let auth = auth(cx)?;
    let raw = path_param::<Id>(cx);
    let session = current(cx, auth).await?;
    let outcome = match (Handle::new(raw), &session) {
        (Err(_), _) => Outcome::Dead,
        (Ok(_), None) => {
            return Err(see_other(format!("/login?next=%2Fcli%2Fconfirm%2F{raw}")).into());
        }
        (Ok(handle), Some(session)) => {
            let logins = auth.cli_logins();
            match logins.describe(session.user_id, &handle).await {
                Ok(Some(description)) => {
                    Outcome::Confirm(Box::new(facts(session, description, logins.now_ms(), raw)))
                }
                Ok(None) => Outcome::Dead,
                Err(other) => return Err(db_failure(&other)),
            }
        }
    };
    let csrf = session.as_ref().map_or_else(String::new, csrf_text);
    Ok(view! { cx =>
        (outcome.status())
        cli_page(outcome: &outcome, csrf: csrf.as_str())
    })
}

#[page(POST "/cli/confirm/{id}")]
async fn decide(cx: &Cx, Form(form): Form<HashMap<String, String>>) -> Result<impl View> {
    let auth = auth(cx)?;
    let session = session_or_login(cx, auth, LOGIN_AFTER_POST).await?;
    if !csrf_matches(&session, presented(&form, "csrf")) {
        return Err(forbidden().into());
    }
    let decision = match presented(&form, "decision") {
        Some("approve") => Decision::Approve,
        Some("deny") => Decision::Deny,
        _ => return Err(bad_request("invalid request").into()),
    };
    let outcome = match Handle::new(path_param::<Id>(cx)) {
        Err(_) => Outcome::Dead,
        Ok(handle) => match auth
            .cli_logins()
            .decide(session.user_id, &handle, decision)
            .await
        {
            Ok(Decided::Denied) => Outcome::Denied,
            Ok(Decided::ApprovedDevice) => Outcome::Device,
            Ok(Decided::ApprovedLoopback {
                auth_code,
                state,
                port,
            }) => {
                let code = String::from_utf8_lossy(auth_code.expose()).into_owned();
                Outcome::Loopback(callback_href(port.get(), &code, &state))
            }
            Err(CliLoginError::Invalid) => Outcome::Dead,
            Err(other) => return Err(db_failure(&other)),
        },
    };
    let csrf = csrf_text(&session);
    Ok(view! { cx =>
        (outcome.status())
        cli_page(outcome: &outcome, csrf: csrf.as_str())
    })
}

#[route(GET "/static/cli.js")]
async fn cli_script() -> Result<([(header::HeaderName, &'static str); 1], &'static str)> {
    Ok(([(header::CONTENT_TYPE, "text/javascript")], CLI_JS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_text_formats_known_instants() {
        assert_eq!(utc_text(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc_text(951_782_400_000), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc_text(1_795_000_000_000), "2026-11-18 11:06:40 UTC");
    }
}
