//! The timing view: field order, row mapping and command rows as both renderers read them.

use fleet_core::timing::{CommandInput, FIELDS, Summary, TimingView};

fn command(text: &str, exit: Option<i32>, truncated: bool) -> CommandInput {
    CommandInput {
        command: text.to_owned(),
        duration_ms: 5,
        start_ms: 1,
        exit,
        truncated,
    }
}

#[test]
fn the_fields_keep_their_order_and_keys_are_unique() {
    let pairs: Vec<(&str, &str)> = FIELDS.iter().map(|f| (f.key, f.label)).collect();
    assert_eq!(
        pairs,
        [
            ("api_wait", "API wait"),
            ("tool", "Tools"),
            ("shell", "Shell"),
            ("idle", "Idle"),
            ("overhead", "Overhead"),
            ("total", "Total"),
            ("commands", "Commands"),
        ]
    );
}

#[test]
fn the_view_maps_each_part_to_its_field_and_carries_command_rows() {
    let summary = Summary {
        api_wait_ms: 10,
        tool_ms: 20,
        shell_ms: 30,
        idle_ms: 40,
        overhead_ms: 50,
    };
    let view = TimingView::new(
        &summary,
        &[
            command("cargo test", None, true),
            command("ls", Some(0), false),
        ],
    );
    let rows: Vec<(&str, u64)> = view.rows.iter().map(|r| (r.key, r.ms)).collect();
    assert_eq!(
        rows,
        [
            ("api_wait", 10),
            ("tool", 20),
            ("shell", 30),
            ("idle", 40),
            ("overhead", 50),
        ]
    );
    assert_eq!(view.total_ms, 150);
    assert_eq!(view.total_label(), "150ms");
    assert_eq!(view.commands.len(), 2);
    assert_eq!(view.commands[0].command, "cargo test");
    assert_eq!(view.commands[0].exit, None);
    assert!(view.commands[0].truncated);
    assert_eq!(view.commands[1].exit, Some(0));
    assert!(!view.commands[1].truncated);
    assert_eq!(
        (view.commands[1].duration_ms, view.commands[1].start_ms),
        (5, 1)
    );
    assert_eq!(view.commands_omitted, 0);
}
