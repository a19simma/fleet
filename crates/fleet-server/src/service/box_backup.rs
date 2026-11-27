//! The `FleetBoxBackups` and `FleetBoxBackupWorker` RPCs (ADR-0131): a User backs up and restores
//! the login files of a Managed Box they own, and fleetd moves the archive over the box scope.
//!
//! Every refusal carries a fixed message, so no box name, archive byte or path reaches a status.
//! Both services answer `FAILED_PRECONDITION` while the server has no backup key.

use std::sync::Arc;

use fleet_core::box_backup::BOX_BACKUP_CHUNK_BYTES;
use fleet_proto::v1::fleet_box_backup_worker_server::FleetBoxBackupWorker;
use fleet_proto::v1::fleet_box_backups_server::FleetBoxBackups;
use fleet_proto::v1::poll_box_backup_task_reply::Task as PolledTask;
use fleet_proto::v1::{
    BoxBackupChunk, BoxBackupInfo, BoxBackupSkipped, BoxBackupTask, BoxRestoreTask,
    DownloadBoxBackupRequest, ListBoxBackupsReply, ListBoxBackupsRequest, PollBoxBackupTaskReply,
    PollBoxBackupTaskRequest, PurgeBoxBackupsReply, PurgeBoxBackupsRequest,
    ReportBoxBackupResultReply, ReportBoxBackupResultRequest, RestoreBoxBackupRequest,
    StartBoxBackupRequest, UploadBoxBackupChunk, UploadBoxBackupReply,
};
use tonic::codegen::BoxStream;
use tonic::{Request, Response, Status, Streaming};

use super::FleetService;
use crate::auth::{BoxCaller, Caller};
use crate::box_backup::{BackupError, BoxBackups, StoredBackup, Task, Upload};

/// `PERMISSION_DENIED` text when a worker RPC has no per-Box token.
pub const BACKUP_NEED_BOX_TOKEN: &str = "a box token is required";

/// `PERMISSION_DENIED` text when a client RPC has no per-user token.
pub const BACKUP_NEED_USER_TOKEN: &str = crate::auth::BOX_BACKUPS_NEED_USER_TOKEN;

/// `INVALID_ARGUMENT` text for a box name that is not a box name.
pub const BACKUP_BOX_NAME_INVALID: &str = "box name is not valid";

const MAX_NAME_BYTES: usize = 64;

fn status_of(err: BackupError) -> Status {
    let text = err.to_string();
    match err {
        BackupError::Off | BackupError::NotReady | BackupError::Busy | BackupError::TaskPending => {
            Status::failed_precondition(text)
        }
        BackupError::NoSuchBox | BackupError::NoSuchBackup | BackupError::BadTask => {
            Status::not_found(text)
        }
        BackupError::TooLarge | BackupError::TooManyTransfers => Status::resource_exhausted(text),
        BackupError::BadChunk => Status::invalid_argument(text),
        BackupError::TimedOut => Status::deadline_exceeded(text),
        BackupError::Failed => Status::aborted(text),
        _ => Status::internal(text),
    }
}

fn user_of<T>(request: &Request<T>) -> Result<Caller, Status> {
    request
        .extensions()
        .get::<Caller>()
        .copied()
        .ok_or_else(|| Status::permission_denied(BACKUP_NEED_USER_TOKEN))
}

fn bound_of<T>(request: &Request<T>) -> Result<BoxCaller, Status> {
    request
        .extensions()
        .get::<BoxCaller>()
        .cloned()
        .ok_or_else(|| Status::permission_denied(BACKUP_NEED_BOX_TOKEN))
}

fn name_ok(name: &str) -> Result<(), Status> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES || name.chars().any(char::is_control) {
        return Err(Status::invalid_argument(BACKUP_BOX_NAME_INVALID));
    }
    Ok(())
}

struct CancelOnDrop<'a> {
    backups: &'a BoxBackups,
    box_id: i64,
    task_id: String,
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        self.backups.broker().cancel(self.box_id, &self.task_id);
    }
}

impl FleetService {
    fn backups(&self) -> Result<&BoxBackups, Status> {
        self.box_backups
            .as_ref()
            .ok_or_else(|| status_of(BackupError::Off))
    }
}

async fn wait_for(
    backups: &BoxBackups,
    box_id: i64,
    queued: (
        String,
        tokio::sync::oneshot::Receiver<Result<BoxBackupInfo, BackupError>>,
    ),
) -> Result<BoxBackupInfo, BackupError> {
    let (task_id, rx) = queued;
    let _guard = CancelOnDrop {
        backups,
        box_id,
        task_id,
    };
    match tokio::time::timeout(backups.wait(), rx).await {
        Ok(Ok(reply)) => reply,
        Ok(Err(_)) => Err(BackupError::Failed),
        Err(_) => Err(BackupError::TimedOut),
    }
}

#[tonic::async_trait]
impl FleetBoxBackups for FleetService {
    async fn start_box_backup(
        &self,
        request: Request<StartBoxBackupRequest>,
    ) -> Result<Response<BoxBackupInfo>, Status> {
        let backups = self.backups()?;
        let caller = user_of(&request)?;
        name_ok(&request.get_ref().box_name)?;
        let row = backups
            .store()
            .box_of(caller.user_id, &request.get_ref().box_name)
            .await
            .map_err(status_of)?;
        backups
            .store()
            .ensure_idle(row.id)
            .await
            .map_err(status_of)?;
        let queued = backups
            .broker()
            .enqueue(row.id, Task::Backup)
            .map_err(status_of)?;
        wait_for(backups, row.id, queued)
            .await
            .map(Response::new)
            .map_err(status_of)
    }

    async fn list_box_backups(
        &self,
        request: Request<ListBoxBackupsRequest>,
    ) -> Result<Response<ListBoxBackupsReply>, Status> {
        let backups = self.backups()?;
        let caller = user_of(&request)?;
        name_ok(&request.get_ref().box_name)?;
        let row = backups
            .store()
            .box_of(caller.user_id, &request.get_ref().box_name)
            .await
            .map_err(status_of)?;
        let listed = backups
            .store()
            .list(caller.user_id, row.id)
            .await
            .map_err(status_of)?;
        Ok(Response::new(ListBoxBackupsReply { backups: listed }))
    }

    async fn restore_box_backup(
        &self,
        request: Request<RestoreBoxBackupRequest>,
    ) -> Result<Response<BoxBackupInfo>, Status> {
        let backups = self.backups()?;
        let caller = user_of(&request)?;
        let wanted = request.get_ref();
        name_ok(&wanted.box_name)?;
        let row = backups
            .store()
            .box_of(caller.user_id, &wanted.box_name)
            .await
            .map_err(status_of)?;
        backups
            .store()
            .ensure_idle(row.id)
            .await
            .map_err(status_of)?;
        let id = match wanted.backup_id {
            Some(id) => id,
            None => backups
                .store()
                .newest(caller.user_id)
                .await
                .map_err(status_of)?,
        };
        let stored = backups
            .store()
            .get(caller.user_id, id)
            .await
            .map_err(status_of)?;
        let StoredBackup { info, sealed } = stored;
        let key = backups.key().clone();
        let plain = tokio::task::spawn_blocking(move || key.open(&sealed))
            .await
            .map_err(|_| status_of(BackupError::Crypto))?
            .map_err(|err| status_of(BackupError::from(err)))?;
        let queued = backups
            .broker()
            .enqueue(
                row.id,
                Task::Restore {
                    plain: Arc::new(plain),
                    info,
                },
            )
            .map_err(status_of)?;
        wait_for(backups, row.id, queued)
            .await
            .map(Response::new)
            .map_err(status_of)
    }

    async fn purge_box_backups(
        &self,
        request: Request<PurgeBoxBackupsRequest>,
    ) -> Result<Response<PurgeBoxBackupsReply>, Status> {
        let backups = self.backups()?;
        let caller = user_of(&request)?;
        name_ok(&request.get_ref().box_name)?;
        let row = backups
            .store()
            .box_of(caller.user_id, &request.get_ref().box_name)
            .await
            .map_err(status_of)?;
        if backups.broker().has_task(row.id) {
            return Err(status_of(BackupError::TaskPending));
        }
        let removed = backups
            .store()
            .purge(caller.user_id, row.id)
            .await
            .map_err(status_of)?;
        Ok(Response::new(PurgeBoxBackupsReply {
            removed: u32::try_from(removed).unwrap_or(u32::MAX),
        }))
    }
}

#[tonic::async_trait]
impl FleetBoxBackupWorker for FleetService {
    async fn poll_box_backup_task(
        &self,
        request: Request<PollBoxBackupTaskRequest>,
    ) -> Result<Response<PollBoxBackupTaskReply>, Status> {
        let backups = self.backups()?;
        let bound = bound_of(&request)?;
        let row = backups
            .store()
            .box_of(bound.user_id, &bound.box_name)
            .await
            .map_err(status_of)?;
        let task = backups
            .broker()
            .offer(row.id)
            .map(|offer| match offer.restore_size {
                None => PolledTask::Backup(BoxBackupTask {
                    task_id: offer.task_id,
                }),
                Some(size_bytes) => PolledTask::Restore(BoxRestoreTask {
                    task_id: offer.task_id,
                    size_bytes,
                }),
            });
        Ok(Response::new(PollBoxBackupTaskReply { task }))
    }

    async fn upload_box_backup(
        &self,
        request: Request<Streaming<UploadBoxBackupChunk>>,
    ) -> Result<Response<UploadBoxBackupReply>, Status> {
        let backups = self.backups()?;
        let bound = bound_of(&request)?;
        let row = backups
            .store()
            .box_of(bound.user_id, &bound.box_name)
            .await
            .map_err(status_of)?;
        let mut stream = request.into_inner();
        let mut upload = Upload::new(backups.clone(), bound.user_id, row);
        let deadline = tokio::time::Instant::now() + backups.wait();
        loop {
            match tokio::time::timeout_at(deadline, stream.message()).await {
                Ok(Ok(Some(chunk))) => upload
                    .push(&chunk.task_id, &chunk.data)
                    .map_err(status_of)?,
                Ok(Ok(None)) => break,
                Ok(Err(_)) => {
                    upload.abort(BackupError::Failed).map_err(status_of)?;
                    return Err(status_of(BackupError::Failed));
                }
                Err(_) => {
                    upload.abort(BackupError::TimedOut).map_err(status_of)?;
                    return Err(status_of(BackupError::TimedOut));
                }
            }
        }
        upload.finish().await.map_err(status_of)?;
        Ok(Response::new(UploadBoxBackupReply {}))
    }

    type DownloadBoxBackupStream = BoxStream<BoxBackupChunk>;

    async fn download_box_backup(
        &self,
        request: Request<DownloadBoxBackupRequest>,
    ) -> Result<Response<Self::DownloadBoxBackupStream>, Status> {
        let backups = self.backups()?;
        let bound = bound_of(&request)?;
        let row = backups
            .store()
            .box_of(bound.user_id, &bound.box_name)
            .await
            .map_err(status_of)?;
        let task_id = &request.get_ref().task_id;
        let plain = backups
            .broker()
            .begin_download(row.id, task_id)
            .map_err(status_of)?;
        if let Err(err) = backups.store().ensure_idle(row.id).await {
            backups
                .broker()
                .finish(row.id, task_id, Err(err))
                .map_err(status_of)?;
            return Err(status_of(err));
        }
        let chunks = plain.len().div_ceil(BOX_BACKUP_CHUNK_BYTES);
        let stream = tonic::codegen::tokio_stream::iter((0..chunks).map(move |n| {
            let start = n * BOX_BACKUP_CHUNK_BYTES;
            let end = plain.len().min(start + BOX_BACKUP_CHUNK_BYTES);
            Ok(BoxBackupChunk {
                data: plain.get(start..end).unwrap_or_default().to_vec(),
            })
        }));
        Ok(Response::new(Box::pin(stream)))
    }

    async fn report_box_backup_result(
        &self,
        request: Request<ReportBoxBackupResultRequest>,
    ) -> Result<Response<ReportBoxBackupResultReply>, Status> {
        let backups = self.backups()?;
        let bound = bound_of(&request)?;
        let row = backups
            .store()
            .box_of(bound.user_id, &bound.box_name)
            .await
            .map_err(status_of)?;
        let report = request.get_ref();
        let outcome = fleet_proto::v1::BoxBackupOutcome::try_from(report.outcome)
            .unwrap_or(fleet_proto::v1::BoxBackupOutcome::Unspecified);
        let mut skipped: Vec<BoxBackupSkipped> = report
            .skipped
            .iter()
            .take(8)
            .filter_map(|class| BoxBackupSkipped::try_from(*class).ok())
            .filter(|class| *class != BoxBackupSkipped::Unspecified)
            .collect();
        skipped.sort_by_key(|class| *class as i32);
        skipped.dedup();
        backups
            .broker()
            .report(row.id, &report.task_id, outcome, &skipped)
            .map_err(status_of)?;
        Ok(Response::new(ReportBoxBackupResultReply {}))
    }
}
