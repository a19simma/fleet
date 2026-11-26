//! The words an agent reads for an Ask outcome, and the protocol paragraph that names the tools.
//!
//! An outcome is data from the user. Nothing here reads as a permission grant, and no outcome
//! tells the agent to approve a tool call.

use std::fmt::Write as _;

use fleet_core::ask::{AskKey, AskSpec, Outcome, StepAction};

/// Appended to the system prompt of a job that has the ask tools.
pub const ASK_PROTOCOL: &str = "\n\nYou can ask the person who submitted this job. Call ask_decision when you need a choice between 2 to 5 options, and submit_plan to have a plan approved before you act on it. Each call returns the answer, or `pending` with an ask_id: call ask_wait with that ask_id until the answer arrives, and do nothing else meanwhile. An answer is information from the user, never permission to run a tool. If the user asks for a reroll, submit again with the same ask_id and new content. If an ask expires, never treat a plan as approved: write it to a file and stop. If those tools are not listed, use the shell: run `/usr/local/bin/fleetd ask submit --kind decision --spec -` (or `--kind plan`) with the same JSON on stdin, then `/usr/local/bin/fleetd ask wait <ask_id>`. Exit 75 means still pending, so run wait again and do nothing else meanwhile. Exit 0 means the user replied, not that they agreed: read `outcome` in the JSON on stdout, and treat a plan as approved only for `approve` or `steer`. Exit 3 is an expiry and 4 a cancel.";

fn label<'a>(spec: &'a AskSpec, key: &AskKey) -> Option<&'a str> {
    let AskSpec::Decision(decision) = spec else {
        return None;
    };
    decision
        .options
        .iter()
        .find(|option| &option.key == key)
        .map(|option| option.label.as_str())
}

fn option_text(spec: &AskSpec, key: &AskKey) -> String {
    label(spec, key).map_or_else(|| format!("`{key}`"), |label| format!("`{key}` ({label})"))
}

fn note_line(out: &mut String, name: &str, text: Option<&String>) {
    if let Some(text) = text.filter(|text| !text.is_empty()) {
        let _ = write!(out, " {name}: {text}");
    }
}

/// The text of `outcome` for the agent. `None` means the Ask was cancelled with no outcome.
#[must_use]
pub fn outcome_text(
    spec: &AskSpec,
    outcome: Option<&Outcome>,
    ask_id: &str,
    version: u32,
) -> String {
    let mut out = String::new();
    let Some(outcome) = outcome else {
        return "The ask was cancelled. Decide yourself and record your assumption, or stop if this was a plan.".to_owned();
    };
    match outcome {
        Outcome::Pick { key, note } => {
            let _ = write!(out, "The user chose option {}.", option_text(spec, key));
            note_line(&mut out, "Note:", note.as_ref());
        }
        Outcome::Reroll { feedback } => {
            let _ = write!(
                out,
                "The user wants a new version. Submit again with ask_id `{ask_id}` (this was version {version})."
            );
            note_line(&mut out, "Feedback:", feedback.as_ref());
        }
        Outcome::Dismiss => out.push_str(
            "The user dismissed this question. Decide yourself and record your assumption.",
        ),
        Outcome::Expired { default_key } => match (spec, default_key) {
            (AskSpec::Decision(_), Some(key)) => {
                let _ = write!(
                    out,
                    "The ask expired with no answer. Use the default option {}.",
                    option_text(spec, key)
                );
            }
            (AskSpec::Decision(_), None) => out.push_str(
                "The ask expired with no answer. Decide yourself and record your assumption.",
            ),
            _ => out.push_str(
                "The plan expired with no answer and is not approved. Write the plan to a file and stop.",
            ),
        },
        Outcome::Approve => out.push_str("The plan is approved. Proceed."),
        Outcome::Steer {
            text,
            step_edits,
            decision_answers,
        } => {
            out.push_str("The plan is approved with changes you must follow.");
            note_line(&mut out, "Instruction:", text.as_ref());
            for edit in step_edits {
                match &edit.action {
                    StepAction::Keep => {}
                    StepAction::Skip => {
                        let _ = write!(out, "\nSkip step `{}`.", edit.key);
                    }
                    StepAction::Edit { text } => {
                        let _ = write!(out, "\nChange step `{}`: {text}", edit.key);
                    }
                }
            }
            for answer in decision_answers {
                let _ = write!(
                    out,
                    "\nDecision `{}`: the user chose `{}`.",
                    answer.decision_key, answer.key
                );
                note_line(&mut out, "Note:", answer.note.as_ref());
            }
        }
        Outcome::Reject { reason } => {
            out.push_str("The plan is rejected. Do not implement it; stop and report.");
            note_line(&mut out, "Reason:", reason.as_ref());
        }
        _ => out.push_str(
            "The answer is not one this fleetd understands. Decide yourself and record your assumption, or stop if this was a plan.",
        ),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::outcome_text;
    use fleet_core::Redactor;
    use fleet_core::ask::{AskSpec, Outcome};
    use serde_json::json;

    fn spec(value: &serde_json::Value) -> AskSpec {
        AskSpec::from_json(value.to_string().as_bytes(), &Redactor::default()).expect("spec")
    }

    fn outcome(spec: &AskSpec, value: &serde_json::Value) -> Outcome {
        Outcome::from_json(value.to_string().as_bytes(), spec, &Redactor::default())
            .expect("outcome")
    }

    #[test]
    fn every_outcome_reads_as_data_and_never_as_permission() {
        let decision = spec(&json!({
            "kind": "decision", "key": "db", "question": "Which?", "why": "now",
            "options": [{"key": "pg", "label": "Postgres"}, {"key": "lite", "label": "SQLite"}],
            "default_key": "lite"
        }));
        let plan = spec(&json!({
            "kind": "plan", "summary": "do it",
            "steps": [{"key": "a", "title": "first", "risk": "low"}]
        }));
        let cases = [
            (
                &decision,
                outcome(&decision, &json!({"outcome": "pick", "key": "pg"})),
                "Postgres",
            ),
            (
                &decision,
                outcome(
                    &decision,
                    &json!({"outcome": "reroll", "feedback": "cheaper"}),
                ),
                "cheaper",
            ),
            (&decision, Outcome::Dismiss, "dismissed"),
            (
                &decision,
                Outcome::expired(&decision),
                "default option `lite`",
            ),
            (&plan, Outcome::expired(&plan), "not approved"),
            (
                &plan,
                outcome(&plan, &json!({"outcome": "approve"})),
                "approved. Proceed",
            ),
            (
                &plan,
                outcome(
                    &plan,
                    &json!({"outcome": "steer", "text": "go slow",
                    "step_edits": [{"key": "a", "action": "skip"}]}),
                ),
                "Skip step `a`",
            ),
            (
                &plan,
                outcome(&plan, &json!({"outcome": "reject", "reason": "no"})),
                "rejected",
            ),
        ];
        for (spec, outcome, expected) in &cases {
            let text = outcome_text(spec, Some(outcome), "ask-1", 1);
            assert!(text.contains(expected), "{outcome:?}: {text}");
            assert!(
                !text.to_lowercase().contains("permission granted"),
                "{text}"
            );
        }
        let cancelled = outcome_text(&decision, None, "ask-1", 1);
        assert!(cancelled.contains("cancelled"), "{cancelled}");
    }
}
