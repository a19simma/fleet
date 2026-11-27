//! The in-memory queue between a client RPC and fleetd (ADR-0131). One task per box. A restart
//! of the server drops every task and the waiting client sees its RPC fail.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use fleet_core::EventId;
use fleet_core::box_backup::MAX_BOX_BACKUPS_IN_FLIGHT;
use fleet_proto::v1::{BoxBackupInfo, BoxBackupOutcome, BoxBackupSkipped};
use tokio::sync::oneshot;

use super::BackupError;

/// What a task asks of the box.
#[derive(Debug, Clone)]
pub enum Task {
    /// Upload a login archive.
    Backup,
    /// Download `plain`, the decrypted archive of `info`, and unpack it.
    Restore {
        /// The decrypted archive.
        plain: Arc<Vec<u8>>,
        /// The backup restored.
        info: BoxBackupInfo,
    },
}

/// A queued task as fleetd sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    /// The task id fleetd quotes on every later call.
    pub task_id: String,
    /// The decrypted archive length of a restore task, `None` for a backup task.
    pub restore_size: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Queued,
    Offered,
    Transferring,
}

type Reply = Result<BoxBackupInfo, BackupError>;

#[derive(Debug)]
struct Entry {
    id: String,
    task: Task,
    phase: Phase,
    done: oneshot::Sender<Reply>,
}

/// A task taken out of the table. Its client hears nothing until [`Claim::reply`].
#[derive(Debug)]
pub struct Claim {
    done: oneshot::Sender<Reply>,
}

impl Claim {
    /// Wakes the client with `reply`.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::BadTask`] when the client gave up in the meantime.
    pub fn reply(self, reply: Reply) -> Result<(), BackupError> {
        self.done.send(reply).map_err(|_| BackupError::BadTask)
    }
}

/// The task table, keyed by `managed_box.id`.
#[derive(Debug, Default)]
pub struct Broker {
    tasks: Mutex<HashMap<i64, Entry>>,
}

impl Broker {
    fn with<R>(&self, f: impl FnOnce(&mut HashMap<i64, Entry>) -> R) -> R {
        let mut tasks: MutexGuard<'_, HashMap<i64, Entry>> = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut tasks)
    }

    /// Queues `task` for the box and returns its id and the receiver of the result.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::TaskPending`] while the box has a task and
    /// [`BackupError::TooManyTransfers`] while the table holds the global limit.
    pub fn enqueue(
        &self,
        box_id: i64,
        task: Task,
    ) -> Result<(String, oneshot::Receiver<Reply>), BackupError> {
        let id = EventId::generate().to_string();
        let (done, rx) = oneshot::channel();
        let entry = Entry {
            id: id.clone(),
            task,
            phase: Phase::Queued,
            done,
        };
        self.with(|tasks| {
            if tasks.len() >= MAX_BOX_BACKUPS_IN_FLIGHT && !tasks.contains_key(&box_id) {
                return Err(BackupError::TooManyTransfers);
            }
            match tasks.entry(box_id) {
                std::collections::hash_map::Entry::Occupied(_) => Err(BackupError::TaskPending),
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(entry);
                    Ok((id, rx))
                }
            }
        })
    }

    /// Whether the box holds a task in any phase.
    pub fn has_task(&self, box_id: i64) -> bool {
        self.with(|tasks| tasks.contains_key(&box_id))
    }

    /// Hands the box its task. A task that was offered and not yet taken up is offered again, so a
    /// lost poll reply strands nothing. A task in transfer is not offered.
    pub fn offer(&self, box_id: i64) -> Option<Offer> {
        self.with(|tasks| {
            let entry = tasks
                .get_mut(&box_id)
                .filter(|e| e.phase != Phase::Transferring)?;
            entry.phase = Phase::Offered;
            Some(Offer {
                task_id: entry.id.clone(),
                restore_size: match &entry.task {
                    Task::Backup => None,
                    Task::Restore { plain, .. } => Some(plain.len() as u64),
                },
            })
        })
    }

    /// Marks an offered backup task as receiving its upload. A repeat call after a dropped upload
    /// works, because [`Broker::release`] puts the task back to offered.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::BadTask`] unless the box holds that id as a backup task that fleetd
    /// has been offered.
    pub fn begin_upload(&self, box_id: i64, task_id: &str) -> Result<(), BackupError> {
        self.with(|tasks| {
            let entry = tasks
                .get_mut(&box_id)
                .filter(|e| e.id == task_id && e.phase != Phase::Queued)
                .filter(|e| matches!(e.task, Task::Backup))
                .ok_or(BackupError::BadTask)?;
            entry.phase = Phase::Transferring;
            Ok(())
        })
    }

    /// Returns the decrypted archive of an offered restore task. A repeat call after a dropped
    /// download works.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::BadTask`] unless the box holds that id as a restore task that fleetd
    /// has been offered.
    pub fn begin_download(&self, box_id: i64, task_id: &str) -> Result<Arc<Vec<u8>>, BackupError> {
        self.with(|tasks| {
            let entry = tasks
                .get_mut(&box_id)
                .filter(|e| e.id == task_id && e.phase != Phase::Queued)
                .ok_or(BackupError::BadTask)?;
            let Task::Restore { plain, .. } = &entry.task else {
                return Err(BackupError::BadTask);
            };
            let plain = Arc::clone(plain);
            entry.phase = Phase::Transferring;
            Ok(plain)
        })
    }

    /// Puts a task whose transfer broke off back to offered, so fleetd can poll and start again.
    /// The client keeps waiting. A task of another id, or one not in transfer, stays as it is.
    pub fn release(&self, box_id: i64, task_id: &str) {
        self.with(|tasks| {
            if let Some(entry) = tasks
                .get_mut(&box_id)
                .filter(|e| e.id == task_id && e.phase == Phase::Transferring)
            {
                entry.phase = Phase::Offered;
            }
        });
    }

    /// Takes a live task out of the table so its result is stored before the client is told.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::BadTask`] when the box holds no task of that id or its client has
    /// gone, which is a timed out or dropped RPC. Nothing may be stored for such a task.
    pub fn claim(&self, box_id: i64, task_id: &str) -> Result<Claim, BackupError> {
        let entry = self.with(|tasks| {
            if tasks.get(&box_id).is_some_and(|e| e.id == task_id) {
                tasks.remove(&box_id)
            } else {
                None
            }
        });
        let entry = entry
            .filter(|e| !e.done.is_closed())
            .ok_or(BackupError::BadTask)?;
        Ok(Claim { done: entry.done })
    }

    /// Ends a task with `reply` and wakes the client.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::BadTask`] when the box holds no task of that id.
    pub fn finish(&self, box_id: i64, task_id: &str, reply: Reply) -> Result<(), BackupError> {
        let entry = self.with(|tasks| {
            if tasks.get(&box_id).is_some_and(|e| e.id == task_id) {
                tasks.remove(&box_id)
            } else {
                None
            }
        });
        let entry = entry.ok_or(BackupError::BadTask)?;
        entry.done.send(reply).map_err(|_| BackupError::BadTask)
    }

    /// Ends a task from fleetd's report.
    ///
    /// # Errors
    ///
    /// Returns [`BackupError::BadTask`] for an unknown task and for an `OK` on a backup task,
    /// which ends on its upload. `skipped` names the entry classes an `OK` restore left out; the
    /// reply to the client carries them.
    pub fn report(
        &self,
        box_id: i64,
        task_id: &str,
        outcome: BoxBackupOutcome,
        skipped: &[BoxBackupSkipped],
    ) -> Result<(), BackupError> {
        let reply = match outcome {
            BoxBackupOutcome::Ok => {
                let info =
                    self.with(
                        |tasks| match tasks.get(&box_id).filter(|e| e.id == task_id) {
                            Some(Entry {
                                task: Task::Restore { info, .. },
                                phase: Phase::Transferring,
                                ..
                            }) => Some(BoxBackupInfo {
                                skipped: skipped.iter().map(|class| *class as i32).collect(),
                                ..info.clone()
                            }),
                            _ => None,
                        },
                    );
                Ok(info.ok_or(BackupError::BadTask)?)
            }
            BoxBackupOutcome::TooLarge => Err(BackupError::TooLarge),
            BoxBackupOutcome::Failed | BoxBackupOutcome::Unspecified => Err(BackupError::Failed),
        };
        self.finish(box_id, task_id, reply)
    }

    /// Drops the task of a client that gave up. A task of another id stays.
    pub fn cancel(&self, box_id: i64, task_id: &str) {
        self.with(|tasks| {
            if tasks.get(&box_id).is_some_and(|e| e.id == task_id) {
                tasks.remove(&box_id);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_offer_is_offered_again_and_a_transfer_is_not() {
        let broker = Broker::default();
        let (id, _rx) = broker.enqueue(1, Task::Backup).unwrap();
        assert_eq!(broker.offer(1).unwrap().task_id, id);
        assert_eq!(broker.offer(1).unwrap().task_id, id);
        broker.begin_upload(1, &id).unwrap();
        assert!(broker.offer(1).is_none());
        broker.release(1, &id);
        assert_eq!(broker.offer(1).unwrap().task_id, id);
    }

    #[test]
    fn an_ok_restore_reply_carries_the_skipped_classes() {
        let broker = Broker::default();
        let task = Task::Restore {
            plain: Arc::new(Vec::new()),
            info: BoxBackupInfo::default(),
        };
        let (id, mut rx) = broker.enqueue(1, task).unwrap();
        broker.offer(1).unwrap();
        broker.begin_download(1, &id).unwrap();
        let skipped = [BoxBackupSkipped::ClaudeDir, BoxBackupSkipped::Other];
        broker
            .report(1, &id, BoxBackupOutcome::Ok, &skipped)
            .unwrap();
        let info = rx.try_recv().unwrap().unwrap();
        assert_eq!(
            info.skipped,
            [
                BoxBackupSkipped::ClaudeDir as i32,
                BoxBackupSkipped::Other as i32
            ]
        );
    }

    #[test]
    fn the_table_holds_at_most_the_global_limit() {
        let broker = Broker::default();
        let mut held = Vec::new();
        for box_id in 0..MAX_BOX_BACKUPS_IN_FLIGHT {
            held.push(broker.enqueue(i64::try_from(box_id).unwrap(), Task::Backup));
        }
        assert!(held.iter().all(Result::is_ok));
        assert_eq!(
            broker.enqueue(99, Task::Backup).unwrap_err(),
            BackupError::TooManyTransfers
        );
    }
}
