//! The `FleetManagedBoxes` admin RPCs (ADR-0088): create, delete and list Managed Boxes.
//!
//! Each handler takes the acting admin from the authenticated caller, then re-reads `is_admin`
//! under `FOR SHARE` on the actor row and holds that lock until the action and its
//! `admin_audit` row commit. The target user is a `uint64 user_id` as in `GrantCapability`; it
//! becomes an [`OwnerId`] once, at the edge. Every refusal carries a fixed message: no client
//! value reaches a status. While the server runs without boxes, every RPC answers
//! `FAILED_PRECONDITION` with [`BOXES_OFF`] after the admin check.

use std::fmt;
use std::sync::Arc;

use fleet_proto::v1::fleet_managed_boxes_server::FleetManagedBoxes;
use fleet_proto::v1::{
    CreateManagedBoxRequest, DeleteManagedBoxRequest, ListManagedBoxesReply,
    ListManagedBoxesRequest, ManagedBoxInfo,
};
use sqlx::{PgPool, Postgres, Transaction};
use tonic::{Request, Response, Status};

use super::{FleetService, admin_of};
use crate::boxes::{BoxControl, BoxManagerError, OwnerId, PlatformError};
use crate::cred::capability::lock_admin;
use crate::managed_box::ManagedBox;

/// `FAILED_PRECONDITION` text while the server runs without `FLEET_BOXES_IMAGE`.
pub const BOXES_OFF: &str = "managed boxes are off";

/// `INVALID_ARGUMENT` text for a user id or box id outside the positive `i64` range.
pub const INVALID_ID: &str = "invalid id";

/// `RESOURCE_EXHAUSTED` text when every box slot is taken.
pub const NO_FREE_SLOT: &str = "no free managed box slot";

/// `ABORTED` text when another create, delete or reconcile holds the box lock.
pub const BOXES_BUSY: &str = "another managed box operation is running, retry";

/// `ALREADY_EXISTS` text when the user already has the most live boxes allowed (ADR-0119).
pub const OWNER_HAS_BOX: &str = fleet_core::BOX_CAP_TEXT;

/// `NOT_FOUND` text for an unknown user.
pub const NO_SUCH_USER: &str = "no such user";

/// `NOT_FOUND` text for an unknown box.
pub const NO_SUCH_BOX: &str = "no such managed box";

/// `UNAVAILABLE` text when the cluster call failed.
pub const PLATFORM_FAILED: &str = "managed box platform call failed";

/// `INTERNAL` text for a database failure.
pub const STORE_FAILED: &str = "managed box store error";

const AUDIT: &str = "\
INSERT INTO admin_audit (action, user_id, username, operator) VALUES ($1, $2, $3, $4)";
const USERNAME: &str = "SELECT username FROM users WHERE id = $1";

/// The admin RPC backend: the box control handle and the pool for the actor lock and audit.
#[derive(Clone)]
pub(super) struct BoxAdmin {
    pool: PgPool,
    control: Arc<dyn BoxControl>,
}

impl fmt::Debug for BoxAdmin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoxAdmin").finish_non_exhaustive()
    }
}

impl BoxAdmin {
    pub(super) fn new(pool: PgPool, control: Arc<dyn BoxControl>) -> Self {
        Self { pool, control }
    }

    async fn locked(&self, actor: i64) -> Result<Transaction<'static, Postgres>, Status> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|_| Status::internal(STORE_FAILED))?;
        lock_admin(&mut tx, actor)
            .await
            .map_err(|err| Status::from(&err))?;
        Ok(tx)
    }

    async fn audit(
        tx: &mut Transaction<'static, Postgres>,
        action: &str,
        row: &ManagedBox,
        actor: i64,
    ) -> Result<(), Status> {
        let failed = |_: sqlx::Error| Status::internal(STORE_FAILED);
        let username: String = sqlx::query_scalar(USERNAME)
            .bind(row.owner_user_id)
            .fetch_one(&mut **tx)
            .await
            .map_err(failed)?;
        sqlx::query(AUDIT)
            .bind(action)
            .bind(row.owner_user_id)
            .bind(username)
            .bind(format!("user:{actor}"))
            .execute(&mut **tx)
            .await
            .map_err(failed)?;
        Ok(())
    }

    async fn audit_and_commit(
        mut tx: Transaction<'static, Postgres>,
        action: &str,
        row: &ManagedBox,
        actor: i64,
    ) -> Result<(), Status> {
        Self::audit(&mut tx, action, row, actor).await?;
        tx.commit()
            .await
            .map_err(|_| Status::internal(STORE_FAILED))
    }

    async fn create(&self, actor: i64, user_id: u64) -> Result<ManagedBoxInfo, Status> {
        let owner = id_of(user_id)
            .and_then(|id| OwnerId::new(id).map_err(|_| Status::invalid_argument(INVALID_ID)))?;
        let tx = self.locked(actor).await?;
        let row = self
            .control
            .create_for_user(owner, None)
            .await
            .map_err(|err| status_of(&err))?;
        if let Err(status) = Self::audit_and_commit(tx, "box_create", &row, actor).await {
            tracing::error!(
                box_id = row.id,
                "box created without an audit row, deleting it"
            );
            if self.control.delete_box(row.id).await.is_err() {
                tracing::error!(box_id = row.id, "box left behind after a failed audit");
            }
            return Err(status);
        }
        info_of(&row)
    }

    async fn delete(&self, actor: i64, box_id: u64) -> Result<ManagedBoxInfo, Status> {
        let id = id_of(box_id)?;
        let tx = self.locked(actor).await?;
        let row = self
            .control
            .delete_box(id)
            .await
            .map_err(|err| status_of(&err))?;
        if let Err(status) = Self::audit_and_commit(tx, "box_delete", &row, actor).await {
            tracing::error!(
                box_id = row.id,
                code = ?status.code(),
                "box deleted without an audit row"
            );
        }
        info_of(&row)
    }

    async fn list(&self, actor: i64) -> Result<ListManagedBoxesReply, Status> {
        let tx = self.locked(actor).await?;
        let rows = self.control.list().await.map_err(|err| status_of(&err))?;
        drop(tx);
        let boxes = rows.iter().map(info_of).collect::<Result<_, _>>()?;
        Ok(ListManagedBoxesReply { boxes })
    }
}

fn id_of(raw: u64) -> Result<i64, Status> {
    i64::try_from(raw)
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| Status::invalid_argument(INVALID_ID))
}

pub(super) fn status_of(err: &BoxManagerError) -> Status {
    match err {
        BoxManagerError::Busy => Status::aborted(BOXES_BUSY),
        BoxManagerError::AtCapacity | BoxManagerError::Platform(PlatformError::QuotaExceeded) => {
            Status::resource_exhausted(NO_FREE_SLOT)
        }
        BoxManagerError::NoSuchOwner => Status::not_found(NO_SUCH_USER),
        BoxManagerError::OwnerHasLiveBox => Status::already_exists(OWNER_HAS_BOX),
        BoxManagerError::NameTaken => Status::already_exists(fleet_core::NAME_TAKEN_TEXT),
        BoxManagerError::NoSuchBox => Status::not_found(NO_SUCH_BOX),
        BoxManagerError::Platform(_) => Status::unavailable(PLATFORM_FAILED),
        _ => Status::internal(STORE_FAILED),
    }
}

fn info_of(row: &ManagedBox) -> Result<ManagedBoxInfo, Status> {
    let id = |value: i64| u64::try_from(value).map_err(|_| Status::internal(STORE_FAILED));
    Ok(ManagedBoxInfo {
        id: id(row.id)?,
        owner_user_id: id(row.owner_user_id)?,
        name: row.name.as_str().to_owned(),
        state: row.state.as_str().to_owned(),
        created_at: row.created_at.clone(),
        ready_at: row.ready_at.clone(),
        last_activity_at: row.last_activity_at.clone(),
        retire_reason: row.retire_reason.clone(),
    })
}

impl FleetService {
    fn box_admin(&self) -> Result<&BoxAdmin, Status> {
        self.box_admin
            .as_ref()
            .ok_or_else(|| Status::failed_precondition(BOXES_OFF))
    }
}

#[tonic::async_trait]
impl FleetManagedBoxes for FleetService {
    async fn create_managed_box(
        &self,
        request: Request<CreateManagedBoxRequest>,
    ) -> Result<Response<ManagedBoxInfo>, Status> {
        let actor = admin_of(&request)?;
        let admin = self.box_admin()?;
        admin
            .create(actor, request.get_ref().user_id)
            .await
            .map(Response::new)
    }

    async fn delete_managed_box(
        &self,
        request: Request<DeleteManagedBoxRequest>,
    ) -> Result<Response<ManagedBoxInfo>, Status> {
        let actor = admin_of(&request)?;
        let admin = self.box_admin()?;
        admin
            .delete(actor, request.get_ref().id)
            .await
            .map(Response::new)
    }

    async fn list_managed_boxes(
        &self,
        request: Request<ListManagedBoxesRequest>,
    ) -> Result<Response<ListManagedBoxesReply>, Status> {
        let actor = admin_of(&request)?;
        let admin = self.box_admin()?;
        admin.list(actor).await.map(Response::new)
    }
}
