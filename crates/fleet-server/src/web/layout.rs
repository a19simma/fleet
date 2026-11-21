//! The shared page frame: one place that emits the document skeleton.
//!
//! [`shell`] frames the signed-in pages with the sidebar. [`bare`] frames the public pages
//! and the error pages with a centred card. The shell renders one sign-out form outside the
//! navigation, and both sign-out buttons submit it through their `form` attribute. Both put `data-mode` and `data-csrf` on `<main id="app">`, where
//! `passkey.js` reads them. Every class is a literal string so Tailwind finds it.

use topcoat::{
    Result,
    view::{Child, View, component, view},
};

use super::pages::STYLE_PATH;

/// The sidebar entry a page marks as current. [`Nav::Admin`] has no entry, so an admin page
/// marks none.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Nav {
    Jobs,
    Profiles,
    Tokens,
    BoxTokens,
    Credentials,
    Environments,
    Remotes,
    Repos,
    Work,
    Pitfalls,
    Layers,
    Account,
    Admin,
}

/// A sidebar group: its label and its entries as variant, path and link text.
type Group = (&'static str, &'static [(Nav, &'static str, &'static str)]);

const RUN: Group = (
    "Run",
    &[
        (Nav::Jobs, "/jobs", "Jobs"),
        (Nav::Work, "/work", "Work"),
        (Nav::Pitfalls, "/pitfalls", "Pitfalls"),
    ],
);

const SETUP: Group = (
    "Setup",
    &[
        (Nav::Profiles, "/profiles", "Profiles"),
        (Nav::Environments, "/environments", "Environments"),
        (Nav::Repos, "/repos", "Repositories"),
        (Nav::Remotes, "/remotes", "Remotes"),
        (Nav::Credentials, "/credentials", "Credentials"),
        (Nav::Layers, "/layers/platform", "Platform layer"),
    ],
);

const ACCESS: Group = (
    "Access",
    &[
        (Nav::Tokens, "/tokens", "Tokens"),
        (Nav::BoxTokens, "/box-tokens", "Box tokens"),
    ],
);

const GROUPS: [Group; 3] = [RUN, SETUP, ACCESS];

/// The grouped links, shared by the sidebar and the mobile menu.
#[component]
async fn nav_groups(active: Nav) -> Result<impl View> {
    Ok(view! {
        for group in GROUPS {
            <div class="sidebar-group">
                <span class="sidebar-group-label">(group.0)</span>
                for item in group.1 {
                    if item.0 == active {
                        <a class="sidebar-link" href=(item.1) aria-current="page">(item.2)</a>
                    } else {
                        <a class="sidebar-link" href=(item.1)>(item.2)</a>
                    }
                }
            </div>
        }
    })
}

/// The footer block: the account link, the user name and a sign-out button for the shell's form.
#[component]
async fn nav_footer(active: Nav, user: &str) -> Result<impl View> {
    Ok(view! {
        <div class="sidebar-footer">
            if active == Nav::Account {
                <a class="sidebar-link" href="/account" aria-current="page">"Account"</a>
            } else {
                <a class="sidebar-link" href="/account">"Account"</a>
            }
            <span class="truncate px-3">(user)</span>
            <button class="btn btn-outline btn-xs w-full" type="submit" form="logout">"Sign out"</button>
        </div>
    })
}

/// The page title and one optional primary action as a label and a path.
#[component]
pub(super) async fn page_header(title: &str, action: Option<(&str, &str)>) -> Result<impl View> {
    Ok(view! {
        <header class="mb-4 flex min-w-0 flex-wrap items-center justify-between gap-3">
            <h1 class="page-title min-w-0">(title)</h1>
            if let Some((label, href)) = action {
                <a class="btn btn-primary btn-sm" href=(href)>(label)</a>
            }
        </header>
    })
}

#[component]
pub(super) async fn shell(
    title: &str,
    active: Nav,
    user: &str,
    csrf: &str,
    mode: &str,
    child: Child<'_>,
) -> Result<impl View> {
    Ok(view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8">
                <meta name="viewport" content="width=device-width, initial-scale=1">
                <title>(title)</title>
                <link rel="stylesheet" href=(STYLE_PATH)>
            </head>
            <body class="bg-base-100 text-base-content">
                <a class="sr-only focus:not-sr-only focus:absolute focus:z-10 focus:bg-base-300 focus:p-2" href="#app">"Skip to content"</a>
                <form id="logout" method="post" action="/logout">
                    <input type="hidden" name="csrf" value=(csrf)>
                </form>
                <div class="flex min-h-screen flex-col lg:flex-row">
                    <nav class="sidebar shrink-0 lg:sticky lg:top-0 lg:h-screen lg:overflow-y-auto" aria-label="Main">
                        <span class="px-3 font-bold">"fleet"</span>
                        nav_groups(active: active)
                        nav_footer(active: active, user: user)
                    </nav>
                    <details class="mobile-menu">
                        <summary>"fleet"</summary>
                        <nav class="mobile-menu-body" aria-label="Main mobile">
                            nav_groups(active: active)
                            nav_footer(active: active, user: user)
                        </nav>
                    </details>
                    <main id="app" tabindex="-1" class="min-w-0 flex-1 p-4" data-mode=(mode) data-csrf=(csrf)>
                        (child)
                    </main>
                </div>
            </body>
        </html>
    })
}

#[component]
pub(super) async fn bare(
    title: &str,
    mode: &str,
    wide: bool,
    next: &str,
    child: Child<'_>,
) -> Result<impl View> {
    let card = if wide {
        "w-full max-w-md border border-base-300 bg-base-200 p-4"
    } else {
        "w-full max-w-sm border border-base-300 bg-base-200 p-4"
    };
    Ok(view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8">
                <meta name="viewport" content="width=device-width, initial-scale=1">
                <title>(title)</title>
                <link rel="stylesheet" href=(STYLE_PATH)>
            </head>
            <body class="bg-base-100 text-base-content">
                <a class="sr-only focus:not-sr-only focus:absolute focus:z-10 focus:bg-base-300 focus:p-2" href="#app">"Skip to content"</a>
                <main id="app" tabindex="-1" class="flex min-h-screen items-center justify-center p-4" data-mode=(mode) data-next=(next)>
                    <div class=(card)>
                        (child)
                    </div>
                </main>
            </body>
        </html>
    })
}
