//! The F14 pretty transcript view, a port of fleet-ui `buildTranscript`.
//!
//! Turns stored stream-json lines into entries: each `tool_use` pairs with
//! its `tool_result`, and a line that does not parse as a known record stays
//! as a Raw or Meta entry. The caps count bytes where fleet-ui counts UTF-16
//! units, so a cap never lets more text through than fleet-ui does.
//!
//! Every title goes through one sanitiser: it keeps the first line, cut at
//! CR, LF, NEL, U+2028 or U+2029, replaces other control characters with
//! U+FFFD and clips to [`TITLE_BYTES`]. fleet-ui clips only some titles and
//! keeps control characters. Every body and tool output goes through
//! [`clip`] alone, since bodies render in `<pre>` as text.
//!
//! A line holding a lone surrogate escape such as `\ud800` stays a Raw
//! entry, since `serde_json` refuses it. fleet-ui `JSON.parse` accepts it
//! and builds a typed entry.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::{Map, Value};

/// Most entries one transcript view holds.
pub const MAX_TRANSCRIPT_ENTRIES: usize = 2000;
/// Most raw transcript text one view holds, in bytes, newlines included.
pub const MAX_TRANSCRIPT_BYTES: usize = 256 * 1024;
/// Longest entry title, in bytes before the ellipsis.
pub const TITLE_BYTES: usize = 160;
/// Longest entry body or tool output, in bytes before the ellipsis.
pub const BODY_BYTES: usize = 16 * 1024;
/// Longest tool name in a Tool title, in bytes before the ellipsis.
pub const TOOL_NAME_BYTES: usize = 64;
/// Cut text when only part of one line was dropped.
pub const CUT_SOME_TEXT: &str = "Transcript cut: some text not shown.";

const ELLIPSIS: char = '\u{2026}';
const LINE_BREAKS: [char; 5] = ['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'];
const TOOL_SUMMARY_KEYS: [&str; 6] = [
    "command",
    "file_path",
    "path",
    "pattern",
    "url",
    "description",
];

/// What one entry shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) enum Kind {
    System,
    Thinking,
    Assistant,
    User,
    Tool,
    Result,
    Meta,
    Raw,
}

/// How a tool call ended, from its `tool_result`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Outcome {
    Ok,
    Failed,
}

/// Figures of a Result entry, each absent when the line did not carry a number.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResultStats {
    turns: Option<f64>,
    duration_ms: Option<f64>,
    cost_usd: Option<f64>,
}

/// One rendered transcript entry.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Entry {
    id: String,
    kind: Kind,
    title: String,
    body: String,
    muted: bool,
    open: bool,
    result: Option<Outcome>,
    output: Option<String>,
    stats: Option<ResultStats>,
}

/// A bounded view of one job transcript.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Transcript {
    entries: Vec<Entry>,
    raw: String,
    cut: bool,
    cut_text: String,
    failure_id: Option<String>,
}

impl Transcript {
    /// Marks the view cut when the page loop stopped before the end; keeps a more exact text.
    pub(crate) fn page_cut(mut self, cut_text: &str) -> Self {
        if self.cut_text.is_empty() {
            cut_text.clone_into(&mut self.cut_text);
        }
        self.cut = true;
        self
    }
}

fn floor_boundary(s: &str, n: usize) -> usize {
    (0..=n.min(s.len()))
        .rev()
        .find(|&i| s.is_char_boundary(i))
        .unwrap_or_default()
}

/// `s` cut to at most `n` bytes on a char boundary, with an ellipsis when cut.
pub(crate) fn clip(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_owned();
    }
    let mut out = s.get(..floor_boundary(s, n)).unwrap_or_default().to_owned();
    out.push(ELLIPSIS);
    out
}

/// The first line of `s` with control characters replaced, clipped to `n` bytes.
pub(crate) fn title(s: &str, n: usize) -> String {
    let first = s.split(LINE_BREAKS).next().unwrap_or_default();
    let clean: String = first
        .chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect();
    clip(&clean, n)
}

fn text(v: Option<&Value>) -> &str {
    v.and_then(Value::as_str).unwrap_or_default()
}

fn or_default<'a>(s: &'a str, fallback: &'a str) -> &'a str {
    if s.is_empty() { fallback } else { s }
}

fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(Value::as_object)
            .map(|b| text(b.get("text")))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn tool_summary(input: Option<&Value>) -> String {
    let Some(input) = input.and_then(Value::as_object) else {
        return String::new();
    };
    TOOL_SUMMARY_KEYS
        .iter()
        .map(|k| text(input.get(*k)))
        .find(|v| !v.is_empty())
        .map(|v| title(v, TITLE_BYTES))
        .unwrap_or_default()
}

fn result_stats(o: &Map<String, Value>) -> ResultStats {
    ResultStats {
        turns: o.get("num_turns").and_then(Value::as_f64),
        duration_ms: o.get("duration_ms").and_then(Value::as_f64),
        cost_usd: o.get("total_cost_usd").and_then(Value::as_f64),
    }
}

struct Draft {
    kind: Kind,
    title: String,
    body: String,
    muted: bool,
    open: bool,
    stats: Option<ResultStats>,
}

impl Draft {
    fn new(kind: Kind, title: String, body: String, muted: bool) -> Self {
        Self {
            kind,
            title,
            body,
            muted,
            open: false,
            stats: None,
        }
    }
}

#[derive(Default)]
struct Builder {
    entries: Vec<Entry>,
    tools: HashMap<String, usize>,
    dropped: usize,
    over: bool,
}

impl Builder {
    fn push(&mut self, d: Draft) -> Option<usize> {
        if self.entries.len() >= MAX_TRANSCRIPT_ENTRIES || (self.over && d.kind != Kind::Result) {
            self.dropped += 1;
            return None;
        }
        let at = self.entries.len();
        self.entries.push(Entry {
            id: format!("e-{at}"),
            kind: d.kind,
            title: d.title,
            body: d.body,
            muted: d.muted,
            open: d.open,
            result: None,
            output: None,
            stats: d.stats,
        });
        Some(at)
    }

    fn assistant(&mut self, blocks: &[Value]) {
        for block in blocks.iter().filter_map(Value::as_object) {
            match text(block.get("type")) {
                "thinking" => {
                    let t = text(block.get("thinking"));
                    self.push(Draft::new(
                        Kind::Thinking,
                        title(t, TITLE_BYTES),
                        clip(t, BODY_BYTES),
                        true,
                    ));
                }
                "text" => {
                    let t = text(block.get("text"));
                    self.push(Draft::new(
                        Kind::Assistant,
                        title(t, TITLE_BYTES),
                        clip(t, BODY_BYTES),
                        false,
                    ));
                }
                "tool_use" => self.tool_use(block),
                _ => {}
            }
        }
    }

    fn tool_use(&mut self, block: &Map<String, Value>) {
        let name = title(or_default(text(block.get("name")), "tool"), TOOL_NAME_BYTES);
        let summary = tool_summary(block.get("input"));
        let heading = if summary.is_empty() {
            name
        } else {
            format!("{name}: {summary}")
        };
        let input = block.get("input").unwrap_or(&Value::Null);
        let body = serde_json::to_string_pretty(input).unwrap_or_default();
        let at = self.push(Draft::new(
            Kind::Tool,
            heading,
            clip(&body, BODY_BYTES),
            false,
        ));
        let id = text(block.get("id"));
        if let Some(at) = at.filter(|_| !id.is_empty()) {
            self.tools.insert(id.to_owned(), at);
        }
    }

    fn tool_results(&mut self, blocks: &[Value]) {
        for block in blocks.iter().filter_map(Value::as_object) {
            if text(block.get("type")) != "tool_result" {
                continue;
            }
            let Some(entry) = self
                .tools
                .get(text(block.get("tool_use_id")))
                .and_then(|&at| self.entries.get_mut(at))
            else {
                continue;
            };
            let failed = block.get("is_error") == Some(&Value::Bool(true));
            entry.result = Some(if failed { Outcome::Failed } else { Outcome::Ok });
            entry.output = Some(clip(&result_text(block.get("content")), BODY_BYTES));
        }
    }

    fn line(&mut self, line: &str) {
        let parsed = match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(o)) => o,
            Ok(_) => {
                self.push(Draft::new(
                    Kind::Meta,
                    title(line, TITLE_BYTES),
                    clip(line, BODY_BYTES),
                    true,
                ));
                return;
            }
            Err(_) => {
                self.push(Draft::new(
                    Kind::Raw,
                    title(line, TITLE_BYTES),
                    clip(line, BODY_BYTES),
                    true,
                ));
                return;
            }
        };
        let kind = text(parsed.get("type"));
        let content = parsed
            .get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("content"));
        match (kind, content) {
            ("system", _) => {
                let t = or_default(text(parsed.get("subtype")), "system");
                self.push(Draft::new(
                    Kind::System,
                    title(t, TITLE_BYTES),
                    clip(line, BODY_BYTES),
                    true,
                ));
            }
            ("result", _) => {
                let t = or_default(text(parsed.get("subtype")), "result");
                let body = clip(text(parsed.get("result")), BODY_BYTES);
                let mut d = Draft::new(Kind::Result, title(t, TITLE_BYTES), body, false);
                d.open = true;
                d.stats = Some(result_stats(&parsed));
                self.push(d);
            }
            ("assistant", Some(Value::Array(blocks))) => self.assistant(blocks),
            ("user", Some(Value::Array(blocks))) => self.tool_results(blocks),
            ("user", Some(Value::String(s))) => {
                self.push(Draft::new(
                    Kind::User,
                    title(s, TITLE_BYTES),
                    clip(s, BODY_BYTES),
                    false,
                ));
            }
            _ => {
                let t = or_default(kind, "meta");
                self.push(Draft::new(
                    Kind::Meta,
                    title(t, TITLE_BYTES),
                    clip(line, BODY_BYTES),
                    true,
                ));
            }
        }
    }
}

/// Builds the bounded view of `lines`.
///
/// Raw text keeps lines until [`MAX_TRANSCRIPT_BYTES`]; the line that crosses
/// it is cut on a char boundary. After that only Result entries are added,
/// and tool results still attach. At most [`MAX_TRANSCRIPT_ENTRIES`] entries
/// are kept; the cut text counts the entries left out.
pub(crate) fn build(lines: &[String]) -> Transcript {
    let mut b = Builder::default();
    let mut raw = String::new();
    let mut bytes = 0;
    let mut clipped = false;
    for line in lines {
        b.over = bytes >= MAX_TRANSCRIPT_BYTES;
        if !b.over {
            let room = MAX_TRANSCRIPT_BYTES - bytes;
            let kept = line.get(..floor_boundary(line, room)).unwrap_or_default();
            clipped |= kept.len() < line.len();
            if bytes > 0 {
                raw.push('\n');
            }
            raw.push_str(kept);
            bytes += kept.len() + 1;
        }
        b.line(line);
    }
    let noun = if b.dropped == 1 { "entry" } else { "entries" };
    let cut_text = if b.dropped > 0 {
        format!("Transcript cut: at least {} {noun} not shown.", b.dropped)
    } else if clipped {
        CUT_SOME_TEXT.to_owned()
    } else {
        String::new()
    };
    let failure_id = b
        .entries
        .iter()
        .find(|e| e.result == Some(Outcome::Failed))
        .map(|e| e.id.clone());
    Transcript {
        cut: b.dropped > 0 || clipped,
        cut_text,
        failure_id,
        entries: b.entries,
        raw,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn one(line: &str) -> Entry {
        let t = build(&[line.to_owned()]);
        let mut entries = t.entries;
        assert_eq!(entries.len(), 1, "{line:?}");
        entries.swap_remove(0)
    }

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn hostile_lines_render_as_one_safe_entry_each() {
        let long = "x".repeat(BODY_BYTES + 10);
        let cases: [(&str, String, Kind, &str); 14] = [
            ("empty", String::new(), Kind::Raw, ""),
            ("lf", "a\nb".to_owned(), Kind::Raw, "a"),
            ("cr", "a\rb".to_owned(), Kind::Raw, "a"),
            ("crlf", "a\r\nb".to_owned(), Kind::Raw, "a"),
            ("nel", "a\u{85}b".to_owned(), Kind::Raw, "a"),
            ("u2028", "a\u{2028}b".to_owned(), Kind::Raw, "a"),
            ("u2029", "a\u{2029}b".to_owned(), Kind::Raw, "a"),
            (
                "nul and esc",
                "a\u{0}b\u{1b}[31m".to_owned(),
                Kind::Raw,
                "a\u{FFFD}b\u{FFFD}[31m",
            ),
            (
                "replacement char",
                "\u{FFFD}bad".to_owned(),
                Kind::Raw,
                "\u{FFFD}bad",
            ),
            (
                "lone surrogate escape",
                r#"{"type":"user","message":{"content":"\ud800"}}"#.to_owned(),
                Kind::Raw,
                r#"{"type":"user","message":{"content":"\ud800"}}"#,
            ),
            ("json scalar", "42".to_owned(), Kind::Meta, "42"),
            ("json array", "[1]".to_owned(), Kind::Meta, "[1]"),
            (
                "deep nesting",
                format!("{}{}", "[".repeat(200), "]".repeat(200)),
                Kind::Raw,
                "",
            ),
            ("over-long", long.clone(), Kind::Raw, ""),
        ];
        for (name, line, kind, want) in cases {
            let e = one(&line);
            assert_eq!(e.kind, kind, "{name}");
            assert!(
                !e.title
                    .chars()
                    .any(|c| c.is_control() || LINE_BREAKS.contains(&c)),
                "{name}"
            );
            assert!(e.title.len() <= TITLE_BYTES + ELLIPSIS.len_utf8(), "{name}");
            assert!(e.body.len() <= BODY_BYTES + ELLIPSIS.len_utf8(), "{name}");
            if !want.is_empty() {
                assert_eq!(e.title, want, "{name}");
            }
        }
        assert_eq!(one(&long).body.len(), BODY_BYTES + ELLIPSIS.len_utf8());
        assert!(one(&long).title.ends_with(ELLIPSIS));
    }

    #[test]
    fn hostile_text_in_every_title_field_is_sanitised() {
        let evil = "a\r\nb\u{7}";
        let lines = [
            json!({"type": "system", "subtype": evil}),
            json!({"type": "result", "subtype": evil, "result": "r"}),
            json!({"type": evil}),
            json!({"type": "user", "message": {"content": evil}}),
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": evil}]}}),
            json!({"type": "assistant", "message": {"content": [{"type": "thinking", "thinking": evil}]}}),
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": evil, "input": {"command": evil}}]}}),
        ];
        for line in lines {
            let e = one(&line.to_string());
            assert!(e.title.starts_with('a'), "{line}");
            assert!(
                !e.title.contains(['\r', '\n', '\u{7}']),
                "{line}: {:?}",
                e.title
            );
        }
    }

    #[test]
    fn title_clips_on_a_char_boundary_in_bytes() {
        let wide = "é".repeat(TITLE_BYTES);
        let t = title(&wide, TITLE_BYTES);
        assert_eq!(t, format!("{}{ELLIPSIS}", "é".repeat(TITLE_BYTES / 2)));
        let odd = format!("a{wide}");
        assert_eq!(
            title(&odd, TITLE_BYTES).len(),
            TITLE_BYTES - 1 + ELLIPSIS.len_utf8()
        );
        assert_eq!(title("short", TITLE_BYTES), "short");
    }

    #[test]
    fn kinds_follow_fleet_ui() {
        let t = build(&lines(&[
            r#"{"type":"system","subtype":"init"}"#,
            r#"{"type":"system"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hm\nmore"},{"type":"text","text":"hello"},{"type":"other"}]}}"#,
            r#"{"type":"user","message":{"content":"do it"}}"#,
            r#"{"type":"result","subtype":"success","result":"done","num_turns":3,"duration_ms":1500,"total_cost_usd":0.25}"#,
            r#"{"type":"result"}"#,
            r#"{"type":"rate_limit"}"#,
            "{}",
            r#"{"type":"user","message":{"content":42}}"#,
        ]));
        let got: Vec<(Kind, &str, bool, bool)> = t
            .entries
            .iter()
            .map(|e| (e.kind, e.title.as_str(), e.muted, e.open))
            .collect();
        assert_eq!(
            got,
            vec![
                (Kind::System, "init", true, false),
                (Kind::System, "system", true, false),
                (Kind::Thinking, "hm", true, false),
                (Kind::Assistant, "hello", false, false),
                (Kind::User, "do it", false, false),
                (Kind::Result, "success", false, true),
                (Kind::Result, "result", false, true),
                (Kind::Meta, "rate_limit", true, false),
                (Kind::Meta, "meta", true, false),
                (Kind::Meta, "user", true, false),
            ]
        );
        assert_eq!(t.entries[2].body, "hm\nmore");
        assert_eq!(t.entries[5].body, "done");
        assert_eq!(
            t.entries[5].stats,
            Some(ResultStats {
                turns: Some(3.0),
                duration_ms: Some(1500.0),
                cost_usd: Some(0.25)
            })
        );
        assert_eq!(t.entries[6].stats, Some(ResultStats::default()));
        assert_eq!(t.entries[0].stats, None);
        assert_eq!(
            t.entries.iter().map(|e| e.id.as_str()).collect::<Vec<_>>()[..3],
            ["e-0", "e-1", "e-2"]
        );
        assert!(!t.cut);
        assert_eq!(t.failure_id, None);
    }

    #[test]
    fn tool_use_pairs_with_its_result_and_failure_is_found() {
        let t = build(&lines(&[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"description":"d","command":"ls -la\nrm"}},{"type":"tool_use","id":"t2","name":"","input":{"z":1,"a":2}},{"type":"tool_use","name":"Read","input":{"file_path":"/x"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"out1"},{"type":"text","text":"out2"},7]},{"type":"tool_result","tool_use_id":"t2","is_error":true,"content":"bad"},{"type":"tool_result","tool_use_id":"nope","content":"x"},{"type":"other","tool_use_id":"t1"}]}}"#,
        ]));
        assert_eq!(t.entries.len(), 3);
        let [a, b, c] = [&t.entries[0], &t.entries[1], &t.entries[2]];
        assert_eq!(a.title, "Bash: ls -la");
        assert_eq!(a.result, Some(Outcome::Ok));
        assert_eq!(a.output.as_deref(), Some("out1\nout2"));
        assert_eq!(
            a.body,
            "{\n  \"description\": \"d\",\n  \"command\": \"ls -la\\nrm\"\n}"
        );
        assert_eq!(b.title, "tool");
        assert_eq!(b.body, "{\n  \"z\": 1,\n  \"a\": 2\n}");
        assert_eq!(b.result, Some(Outcome::Failed));
        assert_eq!(b.output.as_deref(), Some("bad"));
        assert_eq!(c.title, "Read: /x");
        assert_eq!(c.result, None);
        assert_eq!(t.failure_id.as_deref(), Some("e-1"));
        let none =
            one(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"T"}]}}"#);
        assert_eq!(none.body, "null");
    }

    #[test]
    fn many_entries_over_the_cap_are_counted() {
        let many: Vec<String> = (0..MAX_TRANSCRIPT_ENTRIES + 3)
            .map(|i| i.to_string())
            .collect();
        let t = build(&many);
        assert_eq!(t.entries.len(), MAX_TRANSCRIPT_ENTRIES);
        assert!(t.cut);
        assert_eq!(t.cut_text, "Transcript cut: at least 3 entries not shown.");
        let t = build(&many[..=MAX_TRANSCRIPT_ENTRIES]);
        assert_eq!(t.cut_text, "Transcript cut: at least 1 entry not shown.");
        let t = build(&many[..MAX_TRANSCRIPT_ENTRIES]);
        assert!(!t.cut);
        assert_eq!(t.cut_text, "");
    }

    #[test]
    fn past_the_text_cap_only_results_and_tool_results_apply() {
        let big = "y".repeat(MAX_TRANSCRIPT_BYTES);
        let t = build(&lines(&[
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"B","input":{}}]}}"#,
            &big,
            "after",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":"late"}]}}"#,
            r#"{"type":"result","subtype":"success"}"#,
        ]));
        let kinds: Vec<Kind> = t.entries.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![Kind::Tool, Kind::Raw, Kind::Result]);
        assert_eq!(t.entries[0].output.as_deref(), Some("late"));
        assert_eq!(t.raw.len(), MAX_TRANSCRIPT_BYTES);
        assert!(t.cut);
        assert_eq!(t.cut_text, "Transcript cut: at least 1 entry not shown.");
    }

    #[test]
    fn raw_text_cap_counts_bytes_and_keeps_char_boundaries() {
        let fits = "é".repeat(MAX_TRANSCRIPT_BYTES / 2 - 1);
        let t = build(&[fits.clone(), "z".to_owned()]);
        assert_eq!(t.raw, format!("{fits}\nz"));
        assert!(!t.cut);
        let over = format!("a{}", "é".repeat(MAX_TRANSCRIPT_BYTES / 2));
        let t = build(std::slice::from_ref(&over));
        assert_eq!(t.raw.len(), MAX_TRANSCRIPT_BYTES - 1);
        assert!(over.starts_with(&t.raw));
        assert_eq!(t.cut_text, CUT_SOME_TEXT);
    }

    #[test]
    fn page_cut_keeps_an_exact_text_and_fills_an_empty_one() {
        let whole = build(&lines(&["a"]));
        let cut = whole.page_cut("unknown");
        assert!(cut.cut);
        assert_eq!(cut.cut_text, "unknown");
        let many: Vec<String> = (0..=MAX_TRANSCRIPT_ENTRIES)
            .map(|i| i.to_string())
            .collect();
        let cut = build(&many).page_cut("unknown");
        assert_eq!(cut.cut_text, "Transcript cut: at least 1 entry not shown.");
    }

    #[test]
    fn view_serialises_in_the_contract_shape() {
        let t = build(&lines(&[r#"{"type":"result","num_turns":2}"#]));
        assert_eq!(
            serde_json::to_value(&t).unwrap(),
            json!({
                "entries": [{
                    "id": "e-0", "kind": "Result", "title": "result", "body": "", "muted": false,
                    "open": true, "result": null, "output": null,
                    "stats": {"turns": 2.0, "durationMs": null, "costUsd": null}
                }],
                "raw": r#"{"type":"result","num_turns":2}"#,
                "cut": false,
                "cutText": "",
                "failureId": null
            })
        );
    }
}
