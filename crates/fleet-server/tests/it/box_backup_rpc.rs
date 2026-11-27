//! The managed box login backup RPCs (ADR-0131): a backup, list and restore round trip against a
//! fake fleetd, and the refusals for another user's box, a busy box, an oversize upload, a wrong
//! task id and a missing key config. The tests need a Postgres superuser URL in `DATABASE_URL`.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code asserts by panicking"
)]

use std::time::Duration;

use fleet_proto::v1::fleet_box_backup_worker_server::FleetBoxBackupWorker;
use fleet_proto::v1::fleet_box_backups_server::FleetBoxBackups;
use fleet_proto::v1::poll_box_backup_task_reply::Task as Polled;
use fleet_proto::v1::{
    BoxBackupInfo, BoxBackupOutcome, DownloadBoxBackupRequest, ListBoxBackupsRequest,
    PollBoxBackupTaskRequest, PurgeBoxBackupsRequest, ReportBoxBackupResultRequest,
    RestoreBoxBackupRequest, StartBoxBackupRequest,
};
use fleet_server::auth::{BoxCaller, Caller};
use fleet_server::box_backup::{BackupKey, BoxBackups, Upload};
use fleet_server::service::FleetService;
use fleet_server::store::Store;
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
use sqlx::PgPool;
use tonic::codegen::tokio_stream::StreamExt;
use tonic::{Code, Request};

const PLAIN: &[u8] = b"claude login files, plain tar bytes";

struct Rig {
    svc: FleetService,
    backups: BoxBackups,
}

fn key() -> BackupKey {
    let pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let cert = CertificateParams::new(vec!["fleet-backup".to_owned()])
        .unwrap()
        .self_signed(&pair)
        .unwrap();
    BackupKey::from_pem(cert.pem().as_bytes(), pair.serialize_pem().as_bytes()).unwrap()
}

async fn rig(pool: &PgPool) -> Rig {
    rig_waiting(pool, Duration::from_secs(5)).await
}

async fn rig_waiting(pool: &PgPool, wait: Duration) -> Rig {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let backups = BoxBackups::new(pool.clone(), key()).with_wait(wait);
    let svc = FleetService::new(store).with_box_backups(Some(backups.clone()));
    Rig { svc, backups }
}

async fn user(pool: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(username)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn managed_box(pool: &PgPool, owner: i64, state: &str) -> (i64, String) {
    sqlx::query_as(
        "INSERT INTO managed_box (owner_user_id, name, state) \
         VALUES ($1, 'sbx-' || substr(md5(random()::text), 1, 6), $2) RETURNING id, name",
    )
    .bind(owner)
    .bind(state)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn client<T>(user_id: i64, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.extensions_mut().insert(Caller {
        user_id,
        is_admin: false,
    });
    request
}

fn worker<T>(user_id: i64, box_name: &str, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.extensions_mut().insert(BoxCaller {
        token_id: 1,
        user_id,
        box_name: box_name.to_owned(),
    });
    request
}

async fn poll(rig: &Rig, owner: i64, name: &str) -> Polled {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let reply = rig
                .svc
                .poll_box_backup_task(worker(owner, name, PollBoxBackupTaskRequest {}))
                .await
                .unwrap()
                .into_inner();
            if let Some(task) = reply.task {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

async fn fleetd_uploads(rig: &Rig, owner: i64, name: &str, data: &[u8]) {
    let Polled::Backup(task) = poll(rig, owner, name).await else {
        panic!("expected a backup task");
    };
    let row = rig.backups.store().box_of(owner, name).await.unwrap();
    let mut upload = Upload::new(rig.backups.clone(), owner, row);
    upload.push(&task.task_id, data).unwrap();
    upload.finish().await.unwrap();
}

async fn backup(rig: &Rig, owner: i64, name: &str) -> BoxBackupInfo {
    let start = tokio::spawn({
        let svc = rig.svc.clone();
        let request = client(
            owner,
            StartBoxBackupRequest {
                box_name: name.to_owned(),
            },
        );
        async move { svc.start_box_backup(request).await }
    });
    fleetd_uploads(rig, owner, name, PLAIN).await;
    start.await.unwrap().unwrap().into_inner()
}

type Pending = tokio::task::JoinHandle<Result<tonic::Response<BoxBackupInfo>, tonic::Status>>;

fn start(rig: &Rig, owner: i64, name: &str) -> Pending {
    let svc = rig.svc.clone();
    let request = client(
        owner,
        StartBoxBackupRequest {
            box_name: name.to_owned(),
        },
    );
    tokio::spawn(async move { svc.start_box_backup(request).await })
}

async fn backup_task(rig: &Rig, owner: i64, name: &str) -> String {
    let Polled::Backup(task) = poll(rig, owner, name).await else {
        panic!("expected a backup task");
    };
    task.task_id
}

async fn upload_of(rig: &Rig, owner: i64, name: &str) -> Upload {
    let row = rig.backups.store().box_of(owner, name).await.unwrap();
    Upload::new(rig.backups.clone(), owner, row)
}

async fn ids(rig: &Rig, owner: i64, name: &str) -> Vec<u64> {
    list(rig, owner, name).await.iter().map(|b| b.id).collect()
}

async fn restore(rig: &Rig, owner: i64, name: &str, backup_id: Option<u64>) -> BoxBackupInfo {
    let pending = tokio::spawn({
        let svc = rig.svc.clone();
        let request = client(
            owner,
            RestoreBoxBackupRequest {
                box_name: name.to_owned(),
                backup_id,
            },
        );
        async move { svc.restore_box_backup(request).await }
    });
    let Polled::Restore(task) = poll(rig, owner, name).await else {
        panic!("expected a restore task");
    };
    let mut stream = rig
        .svc
        .download_box_backup(worker(
            owner,
            name,
            DownloadBoxBackupRequest {
                task_id: task.task_id.clone(),
            },
        ))
        .await
        .unwrap()
        .into_inner();
    while let Some(chunk) = stream.next().await {
        chunk.unwrap();
    }
    rig.svc
        .report_box_backup_result(worker(
            owner,
            name,
            ReportBoxBackupResultRequest {
                task_id: task.task_id,
                outcome: BoxBackupOutcome::Ok.into(),
                skipped: Vec::new(),
            },
        ))
        .await
        .unwrap();
    pending.await.unwrap().unwrap().into_inner()
}

async fn list(rig: &Rig, owner: i64, name: &str) -> Vec<BoxBackupInfo> {
    rig.svc
        .list_box_backups(client(
            owner,
            ListBoxBackupsRequest {
                box_name: name.to_owned(),
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .backups
}

async fn stored_blob(pool: &PgPool) -> Vec<u8> {
    sqlx::query_scalar("SELECT blob FROM box_backup ORDER BY id DESC LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_backup_lists_and_restores_through_a_fake_fleetd(pool: PgPool) {
    let rig = rig(&pool).await;
    let alice = user(&pool, "alice").await;
    let (_, name) = managed_box(&pool, alice, "ready").await;

    let info = backup(&rig, alice, &name).await;
    assert_eq!(info.box_name, name);
    assert_eq!(info.size_bytes, stored_blob(&pool).await.len() as u64);
    assert!(
        !stored_blob(&pool)
            .await
            .windows(PLAIN.len())
            .any(|w| w == PLAIN)
    );
    assert_eq!(list(&rig, alice, &name).await, vec![info.clone()]);

    let restore = tokio::spawn({
        let svc = rig.svc.clone();
        let request = client(
            alice,
            RestoreBoxBackupRequest {
                box_name: name.clone(),
                backup_id: None,
            },
        );
        async move { svc.restore_box_backup(request).await }
    });
    let Polled::Restore(task) = poll(&rig, alice, &name).await else {
        panic!("expected a restore task");
    };
    assert_eq!(task.size_bytes, PLAIN.len() as u64);
    let mut stream = rig
        .svc
        .download_box_backup(worker(
            alice,
            &name,
            DownloadBoxBackupRequest {
                task_id: task.task_id.clone(),
            },
        ))
        .await
        .unwrap()
        .into_inner();
    let mut got = Vec::new();
    while let Some(chunk) = stream.next().await {
        got.extend(chunk.unwrap().data);
    }
    assert_eq!(got, PLAIN);
    rig.svc
        .report_box_backup_result(worker(
            alice,
            &name,
            ReportBoxBackupResultRequest {
                task_id: task.task_id,
                outcome: BoxBackupOutcome::Ok.into(),
                skipped: Vec::new(),
            },
        ))
        .await
        .unwrap();
    assert_eq!(restore.await.unwrap().unwrap().into_inner().id, info.id);
}

#[sqlx::test]
async fn another_users_box_is_not_found_on_every_client_rpc(pool: PgPool) {
    let rig = rig(&pool).await;
    let alice = user(&pool, "alice").await;
    let mallory = user(&pool, "mallory").await;
    let (_, name) = managed_box(&pool, alice, "ready").await;
    backup(&rig, alice, &name).await;

    let box_name = name.clone();
    let codes = [
        rig.svc
            .start_box_backup(client(
                mallory,
                StartBoxBackupRequest {
                    box_name: box_name.clone(),
                },
            ))
            .await
            .unwrap_err()
            .code(),
        rig.svc
            .list_box_backups(client(
                mallory,
                ListBoxBackupsRequest {
                    box_name: box_name.clone(),
                },
            ))
            .await
            .unwrap_err()
            .code(),
        rig.svc
            .restore_box_backup(client(
                mallory,
                RestoreBoxBackupRequest {
                    box_name: box_name.clone(),
                    backup_id: None,
                },
            ))
            .await
            .unwrap_err()
            .code(),
        rig.svc
            .purge_box_backups(client(mallory, PurgeBoxBackupsRequest { box_name }))
            .await
            .unwrap_err()
            .code(),
    ];
    assert_eq!(codes, [Code::NotFound; 4]);
    assert_eq!(list(&rig, alice, &name).await.len(), 1);
}

#[sqlx::test]
async fn a_busy_box_refuses_backup_and_restore(pool: PgPool) {
    let rig = rig(&pool).await;
    let alice = user(&pool, "alice").await;
    let (id, name) = managed_box(&pool, alice, "ready").await;
    backup(&rig, alice, &name).await;
    sqlx::query(
        "INSERT INTO shell_session (user_id, managed_box_id, target_kind, client_kind, \
         admin_override) VALUES ($1, $2, 'box', 'fleet-cli', false)",
    )
    .bind(alice)
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();

    let start = rig
        .svc
        .start_box_backup(client(
            alice,
            StartBoxBackupRequest {
                box_name: name.clone(),
            },
        ))
        .await
        .unwrap_err();
    let restore = rig
        .svc
        .restore_box_backup(client(
            alice,
            RestoreBoxBackupRequest {
                box_name: name.clone(),
                backup_id: None,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(start.code(), Code::FailedPrecondition);
    assert_eq!(restore.code(), Code::FailedPrecondition);

    sqlx::query("UPDATE shell_session SET ended_at = now(), end_reason = 'exited'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, box, attempt, \
         user_id) VALUES ('job-1', 'p', 'r', 'main', 'b', false, 'QUEUED', $1, 1, $2)",
    )
    .bind(&name)
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    let start = rig
        .svc
        .start_box_backup(client(alice, StartBoxBackupRequest { box_name: name }))
        .await
        .unwrap_err();
    assert_eq!(start.code(), Code::FailedPrecondition);
}

#[sqlx::test]
async fn a_box_that_is_not_ready_refuses_restore(pool: PgPool) {
    let rig = rig(&pool).await;
    let alice = user(&pool, "alice").await;
    let (_, name) = managed_box(&pool, alice, "ready").await;
    backup(&rig, alice, &name).await;
    sqlx::query("UPDATE managed_box SET state = 'starting'")
        .execute(&pool)
        .await
        .unwrap();
    let err = rig
        .svc
        .restore_box_backup(client(
            alice,
            RestoreBoxBackupRequest {
                box_name: name,
                backup_id: None,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
}

#[sqlx::test]
async fn an_oversize_upload_is_refused_on_received_bytes_and_stores_nothing(pool: PgPool) {
    let rig = rig(&pool).await;
    let alice = user(&pool, "alice").await;
    let (_, name) = managed_box(&pool, alice, "ready").await;
    let start = tokio::spawn({
        let svc = rig.svc.clone();
        let request = client(
            alice,
            StartBoxBackupRequest {
                box_name: name.clone(),
            },
        );
        async move { svc.start_box_backup(request).await }
    });
    let Polled::Backup(task) = poll(&rig, alice, &name).await else {
        panic!("expected a backup task");
    };
    let row = rig.backups.store().box_of(alice, &name).await.unwrap();
    let mut upload = Upload::new(rig.backups.clone(), alice, row).with_cap(8);
    assert!(upload.push(&task.task_id, &[0; 16]).is_err());
    assert_eq!(
        start.await.unwrap().unwrap_err().code(),
        Code::ResourceExhausted
    );
    assert_eq!(list(&rig, alice, &name).await.len(), 0);
}

#[sqlx::test]
async fn a_task_id_of_another_box_is_refused(pool: PgPool) {
    let rig = rig(&pool).await;
    let alice = user(&pool, "alice").await;
    let (_, first) = managed_box(&pool, alice, "ready").await;
    let (_, second) = managed_box(&pool, alice, "ready").await;
    backup(&rig, alice, &first).await;
    let restore = tokio::spawn({
        let svc = rig.svc.clone();
        let request = client(
            alice,
            RestoreBoxBackupRequest {
                box_name: first.clone(),
                backup_id: None,
            },
        );
        async move { svc.restore_box_backup(request).await }
    });
    let Polled::Restore(task) = poll(&rig, alice, &first).await else {
        panic!("expected a restore task");
    };
    let err = rig
        .svc
        .download_box_backup(worker(
            alice,
            &second,
            DownloadBoxBackupRequest {
                task_id: task.task_id.clone(),
            },
        ))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Code::NotFound);
    rig.svc
        .report_box_backup_result(worker(
            alice,
            &first,
            ReportBoxBackupResultRequest {
                task_id: task.task_id,
                outcome: BoxBackupOutcome::Failed.into(),
                skipped: Vec::new(),
            },
        ))
        .await
        .unwrap();
    assert_eq!(restore.await.unwrap().unwrap_err().code(), Code::Aborted);
}

#[sqlx::test]
async fn only_the_newest_three_are_kept_and_purge_works_on_a_deleted_box(pool: PgPool) {
    let rig = rig(&pool).await;
    let alice = user(&pool, "alice").await;
    let (_, name) = managed_box(&pool, alice, "ready").await;
    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(backup(&rig, alice, &name).await.id);
    }
    let kept: Vec<u64> = list(&rig, alice, &name)
        .await
        .iter()
        .map(|b| b.id)
        .collect();
    assert_eq!(kept, ids[1..].iter().rev().copied().collect::<Vec<_>>());

    sqlx::query("UPDATE managed_box SET state = 'gone'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(list(&rig, alice, &name).await.len(), 3);
    let removed = rig
        .svc
        .purge_box_backups(client(
            alice,
            PurgeBoxBackupsRequest {
                box_name: name.clone(),
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .removed;
    assert_eq!(removed, 3);
    assert_eq!(list(&rig, alice, &name).await.len(), 0);
}

#[sqlx::test]
async fn without_key_config_every_rpc_is_failed_precondition(pool: PgPool) {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let svc = FleetService::new(store);
    let alice = user(&pool, "alice").await;
    let (_, name) = managed_box(&pool, alice, "ready").await;
    let codes = [
        svc.start_box_backup(client(
            alice,
            StartBoxBackupRequest {
                box_name: name.clone(),
            },
        ))
        .await
        .unwrap_err()
        .code(),
        svc.list_box_backups(client(
            alice,
            ListBoxBackupsRequest {
                box_name: name.clone(),
            },
        ))
        .await
        .unwrap_err()
        .code(),
        svc.restore_box_backup(client(
            alice,
            RestoreBoxBackupRequest {
                box_name: name.clone(),
                backup_id: None,
            },
        ))
        .await
        .unwrap_err()
        .code(),
        svc.purge_box_backups(client(
            alice,
            PurgeBoxBackupsRequest {
                box_name: name.clone(),
            },
        ))
        .await
        .unwrap_err()
        .code(),
        svc.poll_box_backup_task(worker(alice, &name, PollBoxBackupTaskRequest {}))
            .await
            .unwrap_err()
            .code(),
    ];
    assert_eq!(codes, [Code::FailedPrecondition; 5]);
}

#[sqlx::test]
async fn the_cap_counts_received_bytes_and_allows_exactly_the_cap(pool: PgPool) {
    let rig = rig(&pool).await;
    let alice = user(&pool, "alice").await;
    let (_, name) = managed_box(&pool, alice, "ready").await;

    let pending = start(&rig, alice, &name);
    let task = backup_task(&rig, alice, &name).await;
    let mut upload = upload_of(&rig, alice, &name).await.with_cap(8);
    upload.push(&task, &[1; 8]).unwrap();
    upload.finish().await.unwrap();
    pending.await.unwrap().unwrap();
    assert_eq!(list(&rig, alice, &name).await.len(), 1);

    let pending = start(&rig, alice, &name);
    let task = backup_task(&rig, alice, &name).await;
    let mut upload = upload_of(&rig, alice, &name).await.with_cap(8);
    upload.push(&task, &[1; 8]).unwrap();
    assert!(upload.push("", &[1]).is_err());
    assert_eq!(
        pending.await.unwrap().unwrap_err().code(),
        Code::ResourceExhausted
    );
    assert_eq!(list(&rig, alice, &name).await.len(), 1);
}

#[sqlx::test]
async fn an_empty_chunk_after_the_first_is_refused(pool: PgPool) {
    let rig = rig(&pool).await;
    let alice = user(&pool, "alice").await;
    let (_, name) = managed_box(&pool, alice, "ready").await;
    let pending = start(&rig, alice, &name);
    let task = backup_task(&rig, alice, &name).await;
    let mut upload = upload_of(&rig, alice, &name).await;
    upload.push(&task, &[1; 4]).unwrap();
    assert!(upload.push("", &[]).is_err());
    assert_eq!(
        pending.await.unwrap().unwrap_err().code(),
        Code::InvalidArgument
    );
}

#[sqlx::test]
async fn an_upload_after_the_ttl_stores_nothing_and_prunes_nothing(pool: PgPool) {
    let rig = rig_waiting(&pool, Duration::from_secs(1)).await;
    let alice = user(&pool, "alice").await;
    let (_, name) = managed_box(&pool, alice, "ready").await;
    for _ in 0..3 {
        backup(&rig, alice, &name).await;
    }
    let before = ids(&rig, alice, &name).await;

    let pending = start(&rig, alice, &name);
    let task = backup_task(&rig, alice, &name).await;
    let mut upload = upload_of(&rig, alice, &name).await;
    upload.push(&task, PLAIN).unwrap();
    assert_eq!(
        pending.await.unwrap().unwrap_err().code(),
        Code::DeadlineExceeded
    );
    assert!(upload.finish().await.is_err());
    assert_eq!(ids(&rig, alice, &name).await, before);
}

#[sqlx::test]
async fn a_dropped_upload_can_be_retried(pool: PgPool) {
    let rig = rig(&pool).await;
    let alice = user(&pool, "alice").await;
    let (_, name) = managed_box(&pool, alice, "ready").await;
    let pending = start(&rig, alice, &name);
    let task = backup_task(&rig, alice, &name).await;
    let mut broken = upload_of(&rig, alice, &name).await;
    broken.push(&task, &[9; 4]).unwrap();
    drop(broken);

    let again = backup_task(&rig, alice, &name).await;
    assert_eq!(again, task);
    let mut upload = upload_of(&rig, alice, &name).await;
    upload.push(&again, PLAIN).unwrap();
    upload.finish().await.unwrap();
    pending.await.unwrap().unwrap();
    assert_eq!(list(&rig, alice, &name).await.len(), 1);
}

#[sqlx::test]
async fn purge_is_refused_while_a_task_is_pending(pool: PgPool) {
    let rig = rig(&pool).await;
    let alice = user(&pool, "alice").await;
    let (_, name) = managed_box(&pool, alice, "ready").await;
    backup(&rig, alice, &name).await;
    let pending = start(&rig, alice, &name);
    let task = backup_task(&rig, alice, &name).await;
    let err = rig
        .svc
        .purge_box_backups(client(
            alice,
            PurgeBoxBackupsRequest {
                box_name: name.clone(),
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert_eq!(list(&rig, alice, &name).await.len(), 1);
    let mut upload = upload_of(&rig, alice, &name).await;
    upload.push(&task, PLAIN).unwrap();
    upload.finish().await.unwrap();
    pending.await.unwrap().unwrap();
}

#[sqlx::test]
async fn latest_restores_the_newest_backup_of_any_box_and_names_its_source(pool: PgPool) {
    let rig = rig(&pool).await;
    let alice = user(&pool, "alice").await;
    let (_, first) = managed_box(&pool, alice, "ready").await;
    let (_, second) = managed_box(&pool, alice, "ready").await;
    let (_, fresh) = managed_box(&pool, alice, "ready").await;
    backup(&rig, alice, &first).await;
    let newest = backup(&rig, alice, &second).await;

    let restored = restore(&rig, alice, &fresh, None).await;
    assert_eq!(restored.id, newest.id);
    assert_eq!(restored.box_name, second);
}
