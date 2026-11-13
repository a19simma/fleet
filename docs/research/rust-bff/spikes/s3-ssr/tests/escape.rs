//! Script-breakout tests for the embedded props JSON.

use s3_ssr::page::{document, escape_json_for_script};

#[test]
fn escapes_lt_and_line_separators() {
    let out = escape_json_for_script("{\"a\":\"<\u{2028}\u{2029}\"}");
    assert_eq!(out, "{\"a\":\"\\u003c\\u2028\\u2029\"}");
    assert!(!out.contains('<'));
}

#[test]
fn escaped_json_round_trips() {
    let src = serde_json::json!({"a": "</script><img onerror=1>\u{2028}"}).to_string();
    let back: serde_json::Value = serde_json::from_str(&escape_json_for_script(&src)).unwrap();
    assert_eq!(back["a"], "</script><img onerror=1>\u{2028}");
}

#[test]
fn script_close_in_prop_does_not_break_out() {
    let props = serde_json::json!({"title": "</script><img onerror=1>", "items": []}).to_string();
    let html = document("", "", &props, "assets/x.js");
    let start = html.find("id=\"props\">").unwrap() + "id=\"props\">".len();
    let rest = &html[start..];
    let end = rest.find("</script>").unwrap();
    let inside = &rest[..end];
    assert!(inside.contains("\\u003c/script>\\u003cimg onerror=1>"));
    assert!(!html.contains("<img onerror=1>"));
    assert_eq!(html.matches("</script>").count(), 2);
}
