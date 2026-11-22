//! The checkpoint a Job takes when it enters `WAITING_USER` (ADR-0111).
//!
//! The Ask question is already submitted when the gate opens, so the checkpoint runs after it:
//! commit the leftovers, push the WIP branch, then ack the push with `AckCheckpoint`. The ack
//! follows a successful push and nothing else. A checkpoint that fails ends in
//! [`Outcome::Failed`], the pod stays and the status line is [`FAILED_LINE`].

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fleet_proto::v1::{AckCheckpointRequest, Job};

use crate::runner::{AgentRunner, Reporter};

/// The fixed status line of a checkpoint that failed.
pub const FAILED_LINE: &str = "checkpoint failed, box stays up";

/// Longest one push or one ack attempt may take.
pub const ATTEMPT_BOUND: Duration = Duration::from_secs(120);

/// Retries after the first attempt of a step.
pub const RETRIES: u32 = 3;

/// Wait before the first retry, doubled for each later one.
pub const BACKOFF: Duration = Duration::from_secs(2);

/// The prefix of the checkpoint branch of a Job.
pub const BRANCH_PREFIX: &str = "fleet-wip/";

/// How long and how often a checkpoint step is tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// Longest time for one attempt.
    pub bound: Duration,
    /// Retries after the first attempt.
    pub retries: u32,
    /// Wait before the first retry, doubled for each later one.
    pub backoff: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            bound: ATTEMPT_BOUND,
            retries: RETRIES,
            backoff: BACKOFF,
        }
    }
}

/// A pushed checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pushed {
    /// The remote branch.
    pub branch: String,
    /// The commit the branch points at.
    pub sha: String,
}

/// How a checkpoint ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The branch is pushed and the server acked it.
    Acked,
    /// The push or the ack failed for good. Nothing was acked unless the push succeeded.
    Failed,
}

/// The two steps of a checkpoint. A test supplies a fake.
pub trait Steps: Send + Sync {
    /// Commits the leftovers and pushes the checkpoint branch.
    fn push(&self) -> impl Future<Output = Result<Pushed, ()>> + Send;

    /// Acks `pushed` with the server.
    fn ack(&self, pushed: &Pushed) -> impl Future<Output = Result<(), ()>> + Send;
}

async fn attempt<T, F, Fut>(policy: Policy, mut step: F) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ()>>,
{
    let mut wait = policy.backoff;
    for round in 0..=policy.retries {
        if let Ok(Ok(done)) = tokio::time::timeout(policy.bound, step()).await {
            return Some(done);
        }
        if round < policy.retries {
            tokio::time::sleep(wait).await;
            wait = wait.saturating_mul(2);
        }
    }
    None
}

/// Runs a checkpoint: push with retries, then ack with retries. The ack is never sent for a
/// push that did not succeed.
pub async fn run(steps: &impl Steps, policy: Policy) -> Outcome {
    let Some(pushed) = attempt(policy, || steps.push()).await else {
        return Outcome::Failed;
    };
    match attempt(policy, || steps.ack(&pushed)).await {
        Some(()) => Outcome::Acked,
        None => Outcome::Failed,
    }
}

struct Live<'a, R> {
    runner: &'a AgentRunner<R>,
    job: &'a Job,
    cwd: &'a Path,
    box_name: &'a str,
    session: Option<&'a str>,
}

impl<R: Reporter> Steps for Live<'_, R> {
    async fn push(&self) -> Result<Pushed, ()> {
        let branch = format!("{BRANCH_PREFIX}{}", self.job.job_id);
        let sha = self
            .runner
            .push_checkpoint(self.job, self.cwd, &branch)
            .await
            .map_err(|failure| {
                tracing::warn!(error = failure.error, "checkpoint push failed");
            })?;
        Ok(Pushed { branch, sha })
    }

    async fn ack(&self, pushed: &Pushed) -> Result<(), ()> {
        let request = AckCheckpointRequest {
            job_id: self.job.job_id.clone(),
            attempt: self.job.attempt,
            r#box: self.box_name.to_owned(),
            branch: pushed.branch.clone(),
            sha: pushed.sha.clone(),
            claude_session_id: self.session.map(str::to_owned),
        };
        self.runner
            .reporter()
            .ack_checkpoint(request)
            .await
            .map(|_| ())
            .map_err(|status| {
                tracing::warn!(code = ?status.code(), "checkpoint ack failed");
            })
    }
}

impl<R: Reporter> AgentRunner<R> {
    /// Takes the checkpoint of `job` in `cwd`, as box `box_name`, with the Claude session id
    /// `session` when the agent printed one.
    pub(crate) async fn checkpoint(
        &self,
        job: &Job,
        cwd: PathBuf,
        box_name: String,
        session: Option<String>,
        policy: Policy,
    ) -> Outcome {
        let live = Live {
            runner: self,
            job,
            cwd: &cwd,
            box_name: &box_name,
            session: session.as_deref(),
        };
        run(&live, policy).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    struct Fake {
        pushes: AtomicU32,
        acks: Mutex<Vec<Pushed>>,
        push_ok_from: u32,
    }

    impl Fake {
        fn new(push_ok_from: u32) -> Self {
            Self {
                pushes: AtomicU32::new(0),
                acks: Mutex::new(Vec::new()),
                push_ok_from,
            }
        }
    }

    impl Steps for Fake {
        fn push(&self) -> impl Future<Output = Result<Pushed, ()>> + Send {
            let round = self.pushes.fetch_add(1, Ordering::SeqCst) + 1;
            std::future::ready(if round >= self.push_ok_from {
                Ok(Pushed {
                    branch: "fleet-wip/j1".to_owned(),
                    sha: "a".repeat(40),
                })
            } else {
                Err(())
            })
        }

        fn ack(&self, pushed: &Pushed) -> impl Future<Output = Result<(), ()>> + Send {
            self.acks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(pushed.clone());
            std::future::ready(Ok(()))
        }
    }

    fn fast() -> Policy {
        Policy {
            bound: Duration::from_secs(5),
            retries: RETRIES,
            backoff: Duration::from_millis(1),
        }
    }

    #[tokio::test]
    async fn a_push_that_succeeds_on_a_retry_is_acked_once() {
        let steps = Fake::new(3);
        assert_eq!(run(&steps, fast()).await, Outcome::Acked);
        assert_eq!(steps.pushes.load(Ordering::SeqCst), 3);
        assert_eq!(steps.acks.lock().map_or(9, |acks| acks.len()), 1);
    }

    #[tokio::test]
    async fn a_push_that_never_succeeds_never_acks() {
        let steps = Fake::new(u32::MAX);
        assert_eq!(run(&steps, fast()).await, Outcome::Failed);
        assert_eq!(steps.pushes.load(Ordering::SeqCst), RETRIES + 1);
        assert_eq!(steps.acks.lock().map_or(9, |acks| acks.len()), 0);
    }
}
