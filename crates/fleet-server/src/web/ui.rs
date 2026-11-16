//! Small HTML components shared by the pages: status badge, empty state, notice, one-time
//! secret block, time cell and number cell.
//!
//! Each component returns finished markup. Every text and attribute argument is cleaned
//! through [`fleet_core::text`] (ADR 0063) and then escaped with Topcoat's own escaper, so a
//! hostile value cannot add markup, break out of an attribute or smuggle a control character.
//! Class names are literals the stylesheet owns.

#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "no page calls these yet; the page tasks remove this"
    )
)]

use std::fmt::Write as _;

use fleet_core::Redactor;
use fleet_core::text::{Cap, is_hostile, sanitise_text};
use topcoat::view::{Formatter, HtmlContext};

use super::status::Status;

const TEXT_CHARS: usize = 1000;
const EMPTY: &str = "\u{2014}";

/// How a [`notice`] speaks to assistive technology.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoticeKind {
    Status,
    Success,
    Alert,
}

fn escape(raw: &str, context: HtmlContext) -> String {
    let mut out = String::new();
    context.writer(&mut Formatter::new(&mut out)).write_str(raw);
    out
}

fn clean(text: &str) -> String {
    let clean = sanitise_text(&Redactor::default(), text, Cap::Chars(TEXT_CHARS));
    if clean.cut {
        format!("{}...", clean.text)
    } else {
        clean.text
    }
}

fn text(raw: &str) -> String {
    escape(&clean(raw), HtmlContext::Text)
}

fn attr(raw: &str) -> String {
    escape(&clean(raw), HtmlContext::AttributeValue)
}

fn local_path(href: &str) -> bool {
    href.starts_with('/')
        && !href.starts_with("//")
        && !href.contains('\\')
        && !href.chars().any(|c| is_hostile(c) || c.is_whitespace())
}

/// A status as glyph plus word. The glyph is hidden from assistive technology.
pub(super) fn status_badge(status: Status) -> String {
    format!(
        "<span class=\"{}\"><span aria-hidden=\"true\">{}</span> <span>{}</span></span>",
        status.class(),
        status.glyph(),
        status.label(),
    )
}

/// A panel for a list with no rows. The action is dropped unless `href` is a local path.
pub(super) fn empty_state(title: &str, hint: &str, action: Option<(&str, &str)>) -> String {
    let link = action
        .filter(|(_, href)| local_path(href))
        .map(|(label, href)| {
            format!(
                "<a class=\"btn btn-primary\" href=\"{}\">{}</a>",
                attr(href),
                text(label)
            )
        })
        .unwrap_or_default();
    format!(
        "<div class=\"empty-state\"><h2>{}</h2><p>{}</p>{link}</div>",
        text(title),
        text(hint),
    )
}

/// A message with the live-region role its kind needs.
pub(super) fn notice(kind: NoticeKind, message: &str) -> String {
    let (role, class) = match kind {
        NoticeKind::Status => ("status", "notice-status"),
        NoticeKind::Success => ("status", "notice-success"),
        NoticeKind::Alert => ("alert", "notice-alert"),
    };
    format!(
        "<div class=\"notice {class}\" role=\"{role}\">{}</div>",
        text(message)
    )
}

/// A value shown once. The caller renders it only in a POST response.
///
/// The value is escaped and stripped of hostile characters but never cut or redacted.
pub(super) fn secret_block(value: &str) -> String {
    let stripped: String = value.chars().filter(|c| !is_hostile(*c)).collect();
    format!(
        "<div class=\"secret-block\"><pre class=\"font-mono\">{}</pre><p>This value is shown once.</p></div>",
        escape(&stripped, HtmlContext::Text),
    )
}

/// A tab strip of local links. The tab whose label equals `active` gets `aria-current="page"`.
///
/// Only the first tab with that label is marked. A tab whose `href` is not a local path is
/// dropped.
pub(super) fn tabs(active: &str, items: &[(&str, &str)]) -> String {
    let mut marked = false;
    let mut links = String::new();
    for (label, href) in items.iter().filter(|(_, href)| local_path(href)) {
        let current = !marked && *label == active;
        marked |= current;
        let aria = if current {
            " aria-current=\"page\""
        } else {
            ""
        };
        let _ = write!(
            links,
            "<a href=\"{}\"{aria}>{}</a>",
            attr(href),
            text(label)
        );
    }
    format!("<nav class=\"tab-strip\" aria-label=\"Sections\">{links}</nav>")
}

/// A timestamp: `datetime` and `title` carry the ISO value, the body the relative text.
/// An absent or blank value renders an em dash.
pub(super) fn time_cell(iso: Option<&str>, relative: &str) -> String {
    let iso = iso.map(clean).unwrap_or_default();
    let iso = iso.trim();
    if iso.is_empty() {
        return EMPTY.to_owned();
    }
    let body = if relative.trim().is_empty() {
        iso
    } else {
        relative
    };
    format!(
        "<time datetime=\"{0}\" title=\"{0}\">{1}</time>",
        escape(iso, HtmlContext::AttributeValue),
        text(body),
    )
}

/// A right-aligned numeric cell.
pub(super) fn num_cell(value: &str) -> String {
    format!("<td class=\"num\">{}</td>", text(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTILE: &str = "<script>alert(1)</script>\"'&\r\r\n\u{85}\u{2028}x";

    fn assert_inert(html: &str) {
        assert!(!html.contains("<script"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(html.contains("&amp;"), "{html}");
        for bad in ['\r', '\n', '\u{85}', '\u{2028}'] {
            assert!(!html.contains(bad), "{bad:?} in {html}");
        }
    }

    #[test]
    fn badge_hides_the_glyph_and_keeps_the_word() {
        for status in Status::ALL {
            let html = status_badge(status);
            assert!(html.contains(status.class()), "{html}");
            assert!(html.contains(status.label()), "{html}");
            assert!(
                html.contains(&format!("aria-hidden=\"true\">{}<", status.glyph())),
                "{html}"
            );
            assert!(!html.contains("aria-hidden=\"true\">Needs"), "{html}");
        }
    }

    #[test]
    fn empty_state_has_one_action_and_escapes_text() {
        let html = empty_state(HOSTILE, HOSTILE, Some((HOSTILE, "/jobs/new")));
        assert_inert(&html);
        assert!(html.contains("class=\"empty-state\""), "{html}");
        assert_eq!(html.matches("<a ").count(), 1, "{html}");
        assert!(html.contains("href=\"/jobs/new\""), "{html}");
        assert!(!html.contains("<table"), "{html}");
    }

    #[test]
    fn empty_state_without_action_has_no_link() {
        let html = empty_state("No jobs", "Submit one.", None);
        assert!(!html.contains("<a "), "{html}");
        assert!(
            html.contains("No jobs") && html.contains("Submit one."),
            "{html}"
        );
    }

    #[test]
    fn empty_state_drops_a_href_that_is_not_a_local_path() {
        for href in [
            "javascript:alert(1)",
            "//evil.example/x",
            "https://evil.example",
            "/a\\b",
            "/a b",
            "/a\u{2028}b",
            "/a\u{202e}b",
            "/a\u{200b}b",
            "",
            "\" onclick=\"x",
        ] {
            let html = empty_state("t", "h", Some(("go", href)));
            assert!(!html.contains("<a "), "{href:?} gave {html}");
        }
    }

    #[test]
    fn empty_state_href_cannot_break_the_attribute() {
        let html = empty_state("t", "h", Some(("go", "/x?a=\"&b=1")));
        assert!(html.contains("href=\"/x?a=&quot;&amp;b=1\""), "{html}");
    }

    #[test]
    fn notice_sets_the_role_per_kind_and_escapes_text() {
        let table = [
            (NoticeKind::Status, "role=\"status\"", "notice-status"),
            (NoticeKind::Success, "role=\"status\"", "notice-success"),
            (NoticeKind::Alert, "role=\"alert\"", "notice-alert"),
        ];
        for (kind, role, class) in table {
            let html = notice(kind, HOSTILE);
            assert_inert(&html);
            assert!(html.contains(role), "{html}");
            assert!(html.contains(class), "{html}");
            assert!(html.contains("class=\"notice "), "{html}");
        }
        assert!(!notice(NoticeKind::Success, "ok").contains("role=\"alert\""));
        assert!(!notice(NoticeKind::Alert, "no").contains("role=\"status\""));
    }

    #[test]
    fn secret_block_shows_the_value_and_the_once_line() {
        let html = secret_block("abc_DEF-123");
        assert!(html.contains("class=\"secret-block\""), "{html}");
        assert!(html.contains("abc_DEF-123"), "{html}");
        assert!(html.contains("This value is shown once."), "{html}");
    }

    #[test]
    fn secret_block_escapes_and_is_not_cut() {
        let html = secret_block(HOSTILE);
        assert_inert(&html);
        let long = "a".repeat(5000);
        assert!(secret_block(&long).contains(&long));
    }

    #[test]
    fn time_cell_carries_datetime_and_title() {
        let html = time_cell(Some("2026-11-12T10:00:00Z"), "2 hours ago");
        assert!(html.starts_with("<time "), "{html}");
        assert!(html.contains("datetime=\"2026-11-12T10:00:00Z\""), "{html}");
        assert!(html.contains("title=\"2026-11-12T10:00:00Z\""), "{html}");
        assert!(html.contains(">2 hours ago</time>"), "{html}");
    }

    #[test]
    fn empty_time_is_an_em_dash() {
        for iso in [None, Some(""), Some("  "), Some("\u{2028}")] {
            let html = time_cell(iso, "never");
            assert_eq!(html, "\u{2014}", "{iso:?}");
            assert!(!html.contains("N/A") && !html.contains("never"));
        }
    }

    #[test]
    fn time_cell_trims_the_value_and_falls_back_to_it_for_a_blank_relative_text() {
        let html = time_cell(Some(" 2026-11-12 "), "  ");
        assert_eq!(
            html,
            "<time datetime=\"2026-11-12\" title=\"2026-11-12\">2026-11-12</time>"
        );
        let html = time_cell(Some("2026-11-12"), "");
        assert!(html.ends_with(">2026-11-12</time>"), "{html}");
    }

    #[test]
    fn time_cell_escapes_both_arguments() {
        let html = time_cell(Some("a&\"'\r\r\n\u{85}\u{2028}x"), HOSTILE);
        assert_inert(&html);
        assert!(html.contains("datetime=\"a&amp;&quot;'x\""), "{html}");
        let html = time_cell(Some("x\" onclick=\"y"), "r");
        assert!(!html.contains("\" onclick"), "{html}");
    }

    #[test]
    fn tabs_mark_one_active_tab_and_escape_labels() {
        let items = [(HOSTILE, "/a"), ("Two", "/b?x=\"&y=1"), ("Two", "/c")];
        let html = tabs("Two", &items);
        assert_inert(&html);
        assert!(html.starts_with("<nav class=\"tab-strip\""), "{html}");
        assert_eq!(html.matches("aria-current=\"page\"").count(), 1, "{html}");
        assert!(
            html.contains("<a href=\"/b?x=&quot;&amp;y=1\" aria-current=\"page\">Two</a>"),
            "{html}"
        );
        assert!(html.contains("<a href=\"/c\">Two</a>"), "{html}");
        assert_eq!(html.matches("<a ").count(), 3, "{html}");
    }

    #[test]
    fn tabs_with_no_matching_label_mark_none() {
        let html = tabs("Missing", &[("One", "/a")]);
        assert!(!html.contains("aria-current"), "{html}");
        assert!(html.contains("<a href=\"/a\">One</a>"), "{html}");
    }

    #[test]
    fn tabs_drop_a_href_that_is_not_a_local_path() {
        for href in ["javascript:alert(1)", "//evil.example", "", "/a b", "/a\\b"] {
            let html = tabs("One", &[("One", href), ("Two", "/ok")]);
            assert_eq!(html.matches("<a ").count(), 1, "{href:?} gave {html}");
            assert!(!html.contains("aria-current"), "{html}");
        }
    }

    #[test]
    fn num_cell_is_right_aligned_and_escapes() {
        assert_eq!(num_cell("42"), "<td class=\"num\">42</td>");
        assert_inert(&num_cell(HOSTILE));
    }
}
