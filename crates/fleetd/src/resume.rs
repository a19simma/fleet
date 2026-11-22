//! Resuming a Job on a fresh pod (ADR-0111).
//!
//! The Job starts from the checkpoint branch. With `resume_session` on and the Claude transcript
//! of the recorded session in the login directory, the agent runs `claude --resume` with the
//! answer. Otherwise it runs fresh with a continue prompt that carries the original task, the
//! question, the answer and the branch. Whether `--resume` finds a transcript written by another
//! pod is unverified; the fallback never depends on it.

use std::path::Path;

use fleet_proto::v1::{Job, ResumeInfo};

/// Longest question or answer, in characters, that goes into a prompt.
pub const MAX_PROMPT_PART_CHARS: usize = 8000;

/// Longest Claude session id the server accepts.
const MAX_SESSION_ID_BYTES: usize = 64;

fn cut(text: &str) -> String {
    text.chars().take(MAX_PROMPT_PART_CHARS).collect()
}

/// Whether `id` is a session id the server accepts in `AckCheckpoint`: ASCII letters, digits
/// and `-`, at most 64 bytes.
#[must_use]
pub fn is_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_SESSION_ID_BYTES
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The session id in one line of Claude `stream-json` output, when the line carries a valid one.
#[must_use]
pub fn session_id_of(line: &[u8]) -> Option<String> {
    const KEY: &[u8] = b"\"session_id\"";
    if !line.windows(KEY.len()).any(|window| window == KEY) {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(line).ok()?;
    let id = value.get("session_id")?.as_str()?;
    is_session_id(id).then(|| id.to_owned())
}

/// The ref the workspace starts `job` from: the checkpoint branch when one was pushed, else the
/// base ref.
#[must_use]
pub fn start_ref(job: &Job) -> &str {
    match &job.resume {
        Some(resume) if !resume.checkpoint_missing && !resume.checkpoint_branch.is_empty() => {
            &resume.checkpoint_branch
        }
        _ => &job.base_ref,
    }
}

/// Whether `config_dir` holds the transcript of `session` under some project folder.
#[must_use]
pub fn transcript_exists(config_dir: &Path, session: &str) -> bool {
    if !is_session_id(session) {
        return false;
    }
    let Ok(projects) = std::fs::read_dir(config_dir.join("projects")) else {
        return false;
    };
    projects
        .flatten()
        .any(|project| project.path().join(format!("{session}.jsonl")).is_file())
}

/// How the agent of a resumed Job starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    /// `claude --resume <session>` with this prompt.
    Resume {
        /// The recorded session id.
        session: String,
        /// The prompt that carries the answer.
        prompt: String,
    },
    /// A fresh agent with this prompt.
    Fresh {
        /// The continue prompt.
        prompt: String,
    },
}

/// Chooses how the agent of `job` starts. `None` when `job` has nothing to resume.
///
/// The session is resumed only when `resume_session` is on, the checkpoint was acked, a session
/// id was recorded and its transcript is in `config_dir`.
#[must_use]
pub fn plan(job: &Job, task: &str, config_dir: &Path, resume_session: bool) -> Option<Start> {
    let resume = job.resume.as_ref()?;
    let session = resume.claude_session_id.as_deref().filter(|id| {
        resume_session && !resume.checkpoint_missing && transcript_exists(config_dir, id)
    });
    Some(session.map_or_else(
        || Start::Fresh {
            prompt: continue_prompt(task, resume, &job.base_ref),
        },
        |session| Start::Resume {
            session: session.to_owned(),
            prompt: answer_prompt(resume),
        },
    ))
}

/// The prompt and the session to resume, from `start`; `task` and no session when `start` is
/// `None`.
#[must_use]
pub fn split<'a>(start: Option<&'a Start>, task: &'a str) -> (&'a str, Option<&'a str>) {
    match start {
        Some(Start::Resume { session, prompt }) => (prompt, Some(session)),
        Some(Start::Fresh { prompt }) => (prompt, None),
        None => (task, None),
    }
}

fn answer_prompt(resume: &ResumeInfo) -> String {
    let answer = cut(resume.answer.as_deref().unwrap_or_default());
    format!("The user answered your question.\n\nAnswer:\n{answer}\n\nContinue the task.")
}

fn continue_prompt(task: &str, resume: &ResumeInfo, base_ref: &str) -> String {
    let question = cut(resume.question.as_deref().unwrap_or_default());
    let answer = cut(resume.answer.as_deref().unwrap_or_default());
    let place = if resume.checkpoint_missing {
        format!("No checkpoint was saved. The work tree starts from `{base_ref}`.")
    } else {
        format!(
            "The work tree is the checkpoint branch `{}` at commit {}: your earlier work is committed there.",
            resume.checkpoint_branch, resume.checkpoint_sha
        )
    };
    format!(
        "You are resuming a task that stopped to ask the user a question. You have no memory of the earlier run.\n\n\
Original task:\n{task}\n\n{place}\n\nYour question:\n{question}\n\nThe user's answer:\n{answer}\n\nContinue the task from there."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(resume: ResumeInfo) -> Job {
        Job {
            base_ref: "main".into(),
            resume: Some(resume),
            ..Job::default()
        }
    }

    fn info() -> ResumeInfo {
        ResumeInfo {
            checkpoint_branch: "fleet-wip/j1".into(),
            checkpoint_sha: "a".repeat(40),
            claude_session_id: Some("sess-1".into()),
            checkpoint_missing: false,
            question: Some("Which db?".into()),
            answer: Some("Postgres".into()),
        }
    }

    #[test]
    fn the_fallback_prompt_carries_the_task_question_answer_and_branch() {
        let job = job(info());
        let Some(Start::Fresh { prompt }) = plan(&job, "build it", Path::new("/nonexistent"), true)
        else {
            panic!("a resume without a transcript must start fresh");
        };
        for part in ["build it", "Which db?", "Postgres", "fleet-wip/j1"] {
            assert!(prompt.contains(part), "{part}");
        }
        assert_eq!(start_ref(&job), "fleet-wip/j1");
    }

    #[test]
    fn a_missing_checkpoint_starts_from_the_base_ref_with_the_answer_in_the_prompt() {
        let mut resume = info();
        resume.checkpoint_missing = true;
        let job = job(resume);
        let Some(Start::Fresh { prompt }) = plan(&job, "build it", Path::new("/nonexistent"), true)
        else {
            panic!("a missing checkpoint must start fresh");
        };
        assert!(prompt.contains("Postgres") && prompt.contains("`main`"));
        assert_eq!(start_ref(&job), "main");
    }

    #[test]
    fn a_session_resumes_only_behind_the_flag_with_its_transcript_present() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("projects").join("-work");
        std::fs::create_dir_all(&project)?;
        std::fs::write(project.join("sess-1.jsonl"), "{}\n")?;
        let job = job(info());
        assert!(matches!(
            plan(&job, "t", dir.path(), true),
            Some(Start::Resume { .. })
        ));
        assert!(matches!(
            plan(&job, "t", dir.path(), false),
            Some(Start::Fresh { .. })
        ));
        Ok(())
    }

    #[test]
    fn a_session_id_is_read_from_a_stream_line_and_a_hostile_one_is_refused() {
        let line = br#"{"type":"system","subtype":"init","session_id":"4f1c-aa"}"#;
        assert_eq!(session_id_of(line).as_deref(), Some("4f1c-aa"));
        let hostile = br#"{"session_id":"../../etc"}"#;
        assert_eq!(session_id_of(hostile), None);
    }
}
