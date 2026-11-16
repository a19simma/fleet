//! HTML page assembly and script-safe JSON escaping.

use std::path::Path;

/// Escape JSON text for embedding inside a `<script type="application/json">` element.
///
/// Replaces `<`, U+2028 and U+2029 with `\u` escapes, which stay valid JSON.
pub fn escape_json_for_script(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for ch in json.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out
}

/// Read the client entry file name from the Vite manifest.
pub fn client_entry(dist: &Path) -> Result<String, String> {
    let path = dist.join("client/.vite/manifest.json");
    let raw = std::fs::read_to_string(&path).map_err(|e| format!("read manifest: {e}"))?;
    let manifest: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("parse manifest: {e}"))?;
    manifest
        .as_object()
        .and_then(|m| m.values().find(|v| v["isEntry"] == true))
        .and_then(|v| v["file"].as_str())
        .map(str::to_owned)
        .ok_or_else(|| "no entry in manifest".to_owned())
}

/// Assemble the full document.
///
/// `ssr_props` are the props the server rendered with; `client_props` are the JSON
/// embedded for the browser.
pub fn document(head: &str, body: &str, client_props_json: &str, entry: &str) -> String {
    let props = escape_json_for_script(client_props_json);
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>s3-ssr</title>{head}\
         <script type=\"module\" crossorigin src=\"/{entry}\"></script></head>\
         <body><div id=\"app\">{body}</div>\
         <script type=\"application/json\" id=\"props\">{props}</script></body></html>"
    )
}
