//! The task loop of the managed box login backup.
//!
//! [`BackupWorker`] polls the server for one task at a time. A backup task collects the archive and
//! uploads it; a restore task downloads one and unpacks it. A refusal is reported with a fixed
//! outcome and carries no path or archive byte.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use fleet_core::box_backup::{BOX_BACKUP_CHUNK_BYTES, MAX_BOX_BACKUP_ARCHIVE_BYTES};
use fleet_proto::v1::fleet_box_backup_worker_client::FleetBoxBackupWorkerClient;
use fleet_proto::v1::poll_box_backup_task_reply::Task;
use fleet_proto::v1::{
    BoxBackupOutcome, BoxBackupSkipped, DownloadBoxBackupRequest, PollBoxBackupTaskRequest,
    ReportBoxBackupResultRequest, UploadBoxBackupChunk,
};
use tokio::sync::watch;
use tonic::transport::Channel;
use tonic::{Request, Status};

use super::archive::{BackupError, Place};
use super::exec::{Exec, Restored};
use crate::token::Token;

/// Time between polls while the server has no task.
pub const POLL_PERIOD: Duration = Duration::from_secs(5);

/// Longest wait after failed polls.
pub const POLL_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Longest a task may take from the poll answer to its report: the 120 second task time to live
/// minus a margin. The download, the child and the upload share it.
pub const TASK_DEADLINE: Duration = Duration::from_secs(100);

const CALL_TIMEOUT: Duration = Duration::from_secs(10);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);

/// Whether `url` may carry the archive: `https`, or `http` to a loopback host.
#[must_use]
pub fn secure_url(url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = host.strip_prefix('[').map_or_else(
        || host.rsplit_once(':').map_or(host, |(name, _)| name),
        |v6| v6.split(']').next().unwrap_or_default(),
    );
    host == "localhost" || host == "127.0.0.1" || host == "::1"
}

/// One task the server queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupTask {
    /// Collect and upload the login archive.
    Backup {
        /// Names the task in every later call.
        task_id: String,
    },
    /// Download and unpack the login archive.
    Restore {
        /// Names the task in every later call.
        task_id: String,
        /// Length of the decrypted archive.
        size_bytes: u64,
    },
}

/// The server side of the worker protocol.
pub trait BackupApi: Send + Sync + 'static {
    /// Asks for a task.
    fn poll(&self) -> impl Future<Output = Result<Option<BackupTask>, Status>> + Send;
    /// Uploads the archive of a backup task.
    fn upload(
        &self,
        task_id: &str,
        archive: Vec<u8>,
    ) -> impl Future<Output = Result<(), Status>> + Send;
    /// Downloads the archive of a restore task, at most `limit` bytes.
    fn download(
        &self,
        task_id: &str,
        limit: usize,
    ) -> impl Future<Output = Result<Vec<u8>, Status>> + Send;
    /// Ends a task. `skipped` names the entry classes an `OK` restore left out.
    fn report(
        &self,
        task_id: &str,
        outcome: BoxBackupOutcome,
        skipped: Vec<BoxBackupSkipped>,
    ) -> impl Future<Output = Result<(), Status>> + Send;
}

/// The child side of the worker: what runs as the box user.
pub trait Archiver: Send + Sync + 'static {
    /// Collects the login archive.
    fn collect(&self) -> impl Future<Output = Result<Vec<u8>, BackupError>> + Send;
    /// Unpacks `archive` into the home.
    fn restore(
        &self,
        archive: Vec<u8>,
    ) -> impl Future<Output = Result<Restored, BackupError>> + Send;
}

impl Archiver for Exec {
    async fn collect(&self) -> Result<Vec<u8>, BackupError> {
        Self::collect(self).await.map(|collected| collected.archive)
    }

    async fn restore(&self, archive: Vec<u8>) -> Result<Restored, BackupError> {
        Self::restore(self, archive).await
    }
}

/// The gRPC client of the worker service, over the box token.
#[derive(Clone)]
pub struct GrpcApi {
    channel: Channel,
    token: Token,
}

impl GrpcApi {
    /// An API over `channel` that reads `token` on every call.
    #[must_use]
    pub const fn new(channel: Channel, token: Token) -> Self {
        Self { channel, token }
    }

    fn request<T>(&self, message: T) -> Result<Request<T>, Status> {
        let authorization = self
            .token
            .header()
            .map_err(|_| Status::unauthenticated("token is not usable"))?;
        let mut request = Request::new(message);
        request
            .metadata_mut()
            .insert("authorization", authorization);
        Ok(request)
    }

    fn client(&self) -> FleetBoxBackupWorkerClient<Channel> {
        FleetBoxBackupWorkerClient::new(self.channel.clone())
    }
}

fn timed_out() -> Status {
    Status::deadline_exceeded("timed out")
}

impl BackupApi for GrpcApi {
    async fn poll(&self) -> Result<Option<BackupTask>, Status> {
        let request = self.request(PollBoxBackupTaskRequest {})?;
        let reply = tokio::time::timeout(CALL_TIMEOUT, self.client().poll_box_backup_task(request))
            .await
            .map_err(|_| timed_out())??
            .into_inner();
        Ok(reply.task.map(|task| match task {
            Task::Backup(task) => BackupTask::Backup {
                task_id: task.task_id,
            },
            Task::Restore(task) => BackupTask::Restore {
                task_id: task.task_id,
                size_bytes: task.size_bytes,
            },
        }))
    }

    async fn upload(&self, task_id: &str, archive: Vec<u8>) -> Result<(), Status> {
        let id = task_id.to_owned();
        let chunks: Vec<UploadBoxBackupChunk> = archive
            .chunks(BOX_BACKUP_CHUNK_BYTES)
            .enumerate()
            .map(|(at, data)| UploadBoxBackupChunk {
                task_id: if at == 0 { id.clone() } else { String::new() },
                data: data.to_vec(),
            })
            .collect();
        let request = self.request(tokio_stream::iter(chunks))?;
        tokio::time::timeout(TRANSFER_TIMEOUT, self.client().upload_box_backup(request))
            .await
            .map_err(|_| timed_out())??;
        Ok(())
    }

    async fn download(&self, task_id: &str, limit: usize) -> Result<Vec<u8>, Status> {
        let request = self.request(DownloadBoxBackupRequest {
            task_id: task_id.to_owned(),
        })?;
        let read = async {
            let mut stream = self
                .client()
                .download_box_backup(request)
                .await?
                .into_inner();
            let mut archive = Vec::new();
            while let Some(chunk) = stream.message().await? {
                if chunk.data.len() > BOX_BACKUP_CHUNK_BYTES
                    || archive.len() + chunk.data.len() > limit
                {
                    return Err(Status::resource_exhausted("archive is too large"));
                }
                archive.extend_from_slice(&chunk.data);
            }
            Ok(archive)
        };
        tokio::time::timeout(TRANSFER_TIMEOUT, read)
            .await
            .map_err(|_| timed_out())?
    }

    async fn report(
        &self,
        task_id: &str,
        outcome: BoxBackupOutcome,
        skipped: Vec<BoxBackupSkipped>,
    ) -> Result<(), Status> {
        let request = self.request(ReportBoxBackupResultRequest {
            task_id: task_id.to_owned(),
            outcome: outcome.into(),
            skipped: skipped.into_iter().map(|class| class as i32).collect(),
        })?;
        tokio::time::timeout(
            CALL_TIMEOUT,
            self.client().report_box_backup_result(request),
        )
        .await
        .map_err(|_| timed_out())??;
        Ok(())
    }
}

/// What one poll did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Polled {
    /// The server had no task.
    Idle,
    /// A task ran to its end, whatever the outcome.
    Handled,
    /// The poll failed.
    Failed,
}

/// Polls the server and runs the tasks it hands out.
pub struct BackupWorker<A, X> {
    api: A,
    archiver: Arc<X>,
    period: Duration,
}

impl<A: BackupApi, X: Archiver> BackupWorker<A, X> {
    /// A worker that polls every [`POLL_PERIOD`].
    #[must_use]
    pub fn new(api: A, archiver: X) -> Self {
        Self {
            api,
            archiver: Arc::new(archiver),
            period: POLL_PERIOD,
        }
    }

    /// Replaces the time between polls.
    #[must_use]
    pub const fn with_period(mut self, period: Duration) -> Self {
        self.period = period;
        self
    }

    /// Polls once and runs the task it returns.
    pub async fn poll_once(&self) -> Polled {
        match self.api.poll().await {
            Ok(None) => Polled::Idle,
            Ok(Some(task)) => {
                self.handle(task).await;
                Polled::Handled
            }
            Err(status) => {
                tracing::warn!(code = ?status.code(), "box backup poll failed");
                Polled::Failed
            }
        }
    }

    async fn handle(&self, task: BackupTask) {
        let (BackupTask::Backup { task_id } | BackupTask::Restore { task_id, .. }) = &task;
        let task_id = task_id.clone();
        let run = async {
            match task {
                BackupTask::Backup { task_id } => self.backup(&task_id).await,
                BackupTask::Restore {
                    task_id,
                    size_bytes,
                } => self.restore(&task_id, size_bytes).await,
            }
        };
        if tokio::time::timeout(TASK_DEADLINE, run).await.is_err() {
            tracing::warn!("box backup task passed its deadline");
            self.report(&task_id, BoxBackupOutcome::Failed, Vec::new())
                .await;
        }
    }

    async fn backup(&self, task_id: &str) {
        let outcome = match self.archiver.collect().await {
            Ok(archive) => match self.api.upload(task_id, archive).await {
                Ok(()) => return,
                Err(status) => {
                    tracing::warn!(code = ?status.code(), "box backup upload failed");
                    BoxBackupOutcome::Failed
                }
            },
            Err(err) => outcome_of(err),
        };
        self.report(task_id, outcome, Vec::new()).await;
    }

    async fn restore(&self, task_id: &str, size_bytes: u64) {
        let (outcome, skipped) = self.restore_outcome(task_id, size_bytes).await;
        self.report(task_id, outcome, skipped).await;
    }

    async fn restore_outcome(
        &self,
        task_id: &str,
        size_bytes: u64,
    ) -> (BoxBackupOutcome, Vec<BoxBackupSkipped>) {
        let failed = |outcome| (outcome, Vec::new());
        let too_large =
            usize::try_from(size_bytes).map_or(true, |size| size > MAX_BOX_BACKUP_ARCHIVE_BYTES);
        if too_large {
            return failed(BoxBackupOutcome::TooLarge);
        }
        let archive = match self
            .api
            .download(task_id, MAX_BOX_BACKUP_ARCHIVE_BYTES)
            .await
        {
            Ok(archive) if archive.len() as u64 == size_bytes => archive,
            Ok(_) => return failed(BoxBackupOutcome::Failed),
            Err(status) => {
                tracing::warn!(code = ?status.code(), "box backup download failed");
                return failed(BoxBackupOutcome::Failed);
            }
        };
        match self.archiver.restore(archive).await {
            Ok(Restored { skipped }) => (
                BoxBackupOutcome::Ok,
                skipped.into_iter().map(skipped_class).collect(),
            ),
            Err(err) => failed(outcome_of(err)),
        }
    }

    async fn report(
        &self,
        task_id: &str,
        outcome: BoxBackupOutcome,
        skipped: Vec<BoxBackupSkipped>,
    ) {
        if let Err(status) = self.api.report(task_id, outcome, skipped).await {
            tracing::warn!(code = ?status.code(), "box backup report failed");
        }
    }

    /// Polls until `stop` flips to `true`. After a failed poll the wait doubles up to
    /// [`POLL_BACKOFF_MAX`]; any answer from the server resets it.
    pub async fn run(self, mut stop: watch::Receiver<bool>) {
        let mut delay = self.period;
        while !*stop.borrow() {
            let polled = tokio::select! {
                _ = stop.wait_for(|stop| *stop) => return,
                polled = self.poll_once() => polled,
            };
            delay = match polled {
                Polled::Failed => (delay * 2).min(POLL_BACKOFF_MAX),
                Polled::Idle | Polled::Handled => self.period,
            };
            if polled == Polled::Handled {
                continue;
            }
            tokio::select! {
                _ = stop.wait_for(|stop| *stop) => return,
                () = tokio::time::sleep(delay) => {}
            }
        }
    }
}

const fn skipped_class(place: Place) -> BoxBackupSkipped {
    match place {
        Place::Logins => BoxBackupSkipped::Logins,
        Place::ClaudeDir => BoxBackupSkipped::ClaudeDir,
        Place::ClaudeJson => BoxBackupSkipped::ClaudeJson,
        Place::Other => BoxBackupSkipped::Other,
    }
}

fn outcome_of(err: BackupError) -> BoxBackupOutcome {
    tracing::warn!(reason = %err, "box backup task failed");
    match err {
        BackupError::TooLarge => BoxBackupOutcome::TooLarge,
        _ => BoxBackupOutcome::Failed,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct Calls {
        uploaded: Vec<(String, Vec<u8>)>,
        reported: Vec<(String, BoxBackupOutcome)>,
        restored: Vec<Vec<u8>>,
        skipped: Vec<Vec<BoxBackupSkipped>>,
        downloads: usize,
    }

    struct FakeApi {
        task: Mutex<Option<BackupTask>>,
        archive: Vec<u8>,
        calls: Arc<Mutex<Calls>>,
    }

    fn locked(calls: &Mutex<Calls>) -> std::sync::MutexGuard<'_, Calls> {
        calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    impl BackupApi for FakeApi {
        fn poll(&self) -> impl Future<Output = Result<Option<BackupTask>, Status>> + Send {
            let task = self
                .task
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            std::future::ready(Ok(task))
        }

        fn upload(
            &self,
            task_id: &str,
            archive: Vec<u8>,
        ) -> impl Future<Output = Result<(), Status>> + Send {
            locked(&self.calls)
                .uploaded
                .push((task_id.to_owned(), archive));
            std::future::ready(Ok(()))
        }

        fn download(
            &self,
            _: &str,
            _: usize,
        ) -> impl Future<Output = Result<Vec<u8>, Status>> + Send {
            locked(&self.calls).downloads += 1;
            std::future::ready(Ok(self.archive.clone()))
        }

        fn report(
            &self,
            task_id: &str,
            outcome: BoxBackupOutcome,
            skipped: Vec<BoxBackupSkipped>,
        ) -> impl Future<Output = Result<(), Status>> + Send {
            let mut calls = locked(&self.calls);
            calls.reported.push((task_id.to_owned(), outcome));
            calls.skipped.push(skipped);
            drop(calls);
            std::future::ready(Ok(()))
        }
    }

    struct FakeArchiver {
        collected: Result<Vec<u8>, BackupError>,
        restored: Result<Vec<Place>, BackupError>,
        calls: Arc<Mutex<Calls>>,
    }

    impl Archiver for FakeArchiver {
        fn collect(&self) -> impl Future<Output = Result<Vec<u8>, BackupError>> + Send {
            std::future::ready(self.collected.clone())
        }

        fn restore(
            &self,
            archive: Vec<u8>,
        ) -> impl Future<Output = Result<Restored, BackupError>> + Send {
            locked(&self.calls).restored.push(archive);
            std::future::ready(self.restored.clone().map(|skipped| Restored { skipped }))
        }
    }

    fn rig(
        task: BackupTask,
        collected: Result<Vec<u8>, BackupError>,
        restored: Result<Vec<Place>, BackupError>,
    ) -> (BackupWorker<FakeApi, FakeArchiver>, Arc<Mutex<Calls>>) {
        let calls = Arc::new(Mutex::new(Calls::default()));
        let api = FakeApi {
            task: Mutex::new(Some(task)),
            archive: b"archive".to_vec(),
            calls: Arc::clone(&calls),
        };
        let archiver = FakeArchiver {
            collected,
            restored,
            calls: Arc::clone(&calls),
        };
        (BackupWorker::new(api, archiver), calls)
    }

    fn backup() -> BackupTask {
        BackupTask::Backup {
            task_id: "t1".to_owned(),
        }
    }

    fn restore(size_bytes: u64) -> BackupTask {
        BackupTask::Restore {
            task_id: "t2".to_owned(),
            size_bytes,
        }
    }

    #[tokio::test]
    async fn a_backup_task_uploads_the_collected_archive_and_reports_nothing() {
        let (worker, calls) = rig(backup(), Ok(b"gz".to_vec()), Ok(Vec::new()));
        assert_eq!(worker.poll_once().await, Polled::Handled);
        let calls = calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(calls.uploaded, [("t1".to_owned(), b"gz".to_vec())]);
        assert_eq!(calls.reported.len(), 0);
    }

    #[tokio::test]
    async fn a_collect_over_the_cap_reports_too_large_and_uploads_nothing() {
        let (worker, calls) = rig(backup(), Err(BackupError::TooLarge), Ok(Vec::new()));
        worker.poll_once().await;
        let calls = calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(calls.uploaded.len(), 0);
        assert_eq!(
            calls.reported,
            [("t1".to_owned(), BoxBackupOutcome::TooLarge)]
        );
    }

    #[tokio::test]
    async fn a_restore_task_downloads_unpacks_and_reports_ok() {
        let (worker, calls) = rig(restore(7), Ok(Vec::new()), Ok(Vec::new()));
        worker.poll_once().await;
        let calls = calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(calls.restored, [b"archive".to_vec()]);
        assert_eq!(calls.reported, [("t2".to_owned(), BoxBackupOutcome::Ok)]);
    }

    #[tokio::test]
    async fn a_restore_that_left_entries_out_reports_their_classes() {
        let skipped = vec![Place::ClaudeDir, Place::ClaudeJson];
        let (worker, calls) = rig(restore(7), Ok(Vec::new()), Ok(skipped));
        worker.poll_once().await;
        let calls = locked(&calls);
        assert_eq!(calls.reported, [("t2".to_owned(), BoxBackupOutcome::Ok)]);
        assert_eq!(
            calls.skipped,
            [vec![
                BoxBackupSkipped::ClaudeDir,
                BoxBackupSkipped::ClaudeJson
            ]]
        );
    }

    #[tokio::test]
    async fn a_refused_restore_reports_failed() {
        let (worker, calls) = rig(restore(7), Ok(Vec::new()), Err(BackupError::Traversal));
        worker.poll_once().await;
        let calls = calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            calls.reported,
            [("t2".to_owned(), BoxBackupOutcome::Failed)]
        );
    }

    #[tokio::test]
    async fn a_restore_announcing_more_than_the_cap_is_not_downloaded() {
        let over = MAX_BOX_BACKUP_ARCHIVE_BYTES as u64 + 1;
        let (worker, calls) = rig(restore(over), Ok(Vec::new()), Ok(Vec::new()));
        worker.poll_once().await;
        let calls = calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(calls.downloads, 0);
        assert_eq!(calls.restored.len(), 0);
        assert_eq!(
            calls.reported,
            [("t2".to_owned(), BoxBackupOutcome::TooLarge)]
        );
    }

    struct Hanging;

    impl Archiver for Hanging {
        fn collect(&self) -> impl Future<Output = Result<Vec<u8>, BackupError>> + Send {
            std::future::pending()
        }

        fn restore(
            &self,
            _: Vec<u8>,
        ) -> impl Future<Output = Result<Restored, BackupError>> + Send {
            std::future::pending()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_task_that_passes_the_shared_deadline_is_cut_and_reported_failed() {
        let calls = Arc::new(Mutex::new(Calls::default()));
        let api = FakeApi {
            task: Mutex::new(Some(backup())),
            archive: Vec::new(),
            calls: Arc::clone(&calls),
        };
        let worker = BackupWorker::new(api, Hanging);
        assert_eq!(worker.poll_once().await, Polled::Handled);
        assert_eq!(
            locked(&calls).reported,
            [("t1".to_owned(), BoxBackupOutcome::Failed)]
        );
    }

    #[test]
    fn only_https_or_a_loopback_host_may_carry_the_archive() {
        for ok in [
            "https://fleet.example",
            "http://127.0.0.1:8080",
            "http://localhost/x",
            "http://[::1]:1",
        ] {
            assert!(secure_url(ok), "{ok}");
        }
        for bad in [
            "http://fleet.example",
            "http://127.0.0.1.example",
            "http://localhost@evil.example",
            "ftp://127.0.0.1",
            "",
        ] {
            assert!(!secure_url(bad), "{bad}");
        }
    }
}
