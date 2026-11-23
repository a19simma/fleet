//! The enrolment exchange store (ADR-0089): [`Users::enrol_box`] turns a verified pod identity
//! into a per-Box token for the Managed Box's owner.
//!
//! The exchange is one transaction. It locks the `managed_box` row found by pod UID `FOR
//! UPDATE`, then the owner row as [`Users::issue_box_token`] does, so two enrols of one pod
//! serialise. Every refusal and every success writes one `box_enrol_audit` row holding the
//! outcome, the box id and a closed reason code, never a client value.

use std::fmt;

use fleet_core::BoxName;
use fleet_core::box_token::{ENROL_DEFAULT_HOURS, hours_are_valid};
use fleet_core::credential::Secret;
use fleet_proto::EnrolRefusal;
use sqlx::{Postgres, Transaction};

use super::{
    AUDIT_BOX_TOKEN, BOX_TOKEN_PREFIX, LOCK_BOX_TOKEN_OWNER, NewBoxToken, UserError, Users,
    random_hex,
};
use crate::managed_box::{ManagedBoxState, PodName, PodUid};

const FIND_MANAGED_BY_POD: &str = "\
SELECT id, owner_user_id, name, state, pod_name FROM managed_box WHERE pod_uid = $1 FOR UPDATE";
const FIND_CURRENT_TOKEN: &str = "\
SELECT id FROM box_tokens WHERE hash = sha256($1::bytea) AND box_name = $2 AND user_id = $3 \
AND revoked_at IS NULL AND expires_at > now() FOR UPDATE";
const CLOSE_BOX_TOKENS: &str = "\
UPDATE box_tokens SET revoked_at = least(now(), expires_at) \
WHERE box_name = $1 AND revoked_at IS NULL RETURNING id, user_id, expires_at <= now()";
const INSERT_SYSTEM_TOKEN: &str = "\
INSERT INTO box_tokens (user_id, box_name, hash, label, expires_at, system_issued) \
VALUES ($1, $2, sha256($3::bytea), 'enrol', now() + make_interval(hours => $4), true) \
RETURNING id, expires_at::text, extract(epoch FROM expires_at)::bigint";
const MARK_READY: &str = "\
UPDATE managed_box SET state = 'ready', ready_at = now(), last_activity_at = now() \
WHERE id = $1 AND state = 'starting'";
const MARK_RENEWED: &str = "\
UPDATE managed_box SET last_activity_at = now() WHERE id = $1 AND state = 'ready'";
const AUDIT_ENROL: &str =
    "INSERT INTO box_enrol_audit (outcome, managed_box_id, reason) VALUES ($1, $2, $3)";

/// A validated enrolment token lifetime in hours, 1 to
/// [`fleet_core::box_token::ENROL_MAX_HOURS`]. Not the days type of [`super::BoxTokenTtl`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnrolTtl(u32);

impl EnrolTtl {
    /// Validates a lifetime in hours.
    ///
    /// # Errors
    ///
    /// Returns [`UserError::InvalidTtl`] for zero and above the maximum.
    pub const fn hours(hours: u32) -> Result<Self, UserError> {
        if hours_are_valid(hours) {
            Ok(Self(hours))
        } else {
            Err(UserError::InvalidTtl)
        }
    }

    /// The lifetime in hours.
    pub const fn as_hours(self) -> u32 {
        self.0
    }
}

impl Default for EnrolTtl {
    fn default() -> Self {
        Self(ENROL_DEFAULT_HOURS)
    }
}

/// Why an enrolment was refused. Each value is a `box_enrol_audit.reason` code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrolReason {
    /// The projected token failed verification.
    Identity,
    /// No Managed Box records the pod UID.
    NoSuchPod,
    /// The pod UID matches a box that records another pod name.
    PodMismatch,
    /// The box is in no state that enrols: not `starting` and not `ready`.
    WrongState,
    /// The box is `ready` and no box token was presented.
    BoxTokenRequired,
    /// The presented box token is unknown, expired, revoked or bound to another name or user.
    BoxTokenInvalid,
}

impl EnrolReason {
    /// The audit code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::NoSuchPod => "no_such_pod",
            Self::PodMismatch => "pod_mismatch",
            Self::WrongState => "wrong_state",
            Self::BoxTokenRequired => "box_token_required",
            Self::BoxTokenInvalid => "box_token_invalid",
        }
    }
}

impl EnrolReason {
    /// The marker a client sees with this refusal, `None` when a retry can change the outcome.
    ///
    /// [`EnrolReason::Identity`] and [`EnrolReason::NoSuchPod`] stay unmarked: a key refresh, a
    /// clock step or a pod that starts before the server records its UID ends them.
    pub const fn refusal(self) -> Option<EnrolRefusal> {
        match self {
            Self::Identity | Self::NoSuchPod => None,
            Self::PodMismatch => Some(EnrolRefusal::PodMismatch),
            Self::WrongState => Some(EnrolRefusal::WrongState),
            Self::BoxTokenRequired => Some(EnrolRefusal::BoxTokenRequired),
            Self::BoxTokenInvalid => Some(EnrolRefusal::BoxTokenInvalid),
        }
    }
}

impl fmt::Display for EnrolReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// Why [`Users::enrol_box`] failed.
#[derive(Debug)]
pub enum EnrolError {
    /// The exchange was refused and the refusal was audited.
    Refused(EnrolReason),
    /// The database failed.
    Db(sqlx::Error),
}

impl fmt::Display for EnrolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Refused(_) => "enrolment refused",
            Self::Db(_) => "enrolment database error",
        })
    }
}

impl std::error::Error for EnrolError {}

impl From<sqlx::Error> for EnrolError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

/// A box token issued by the enrolment exchange.
#[derive(Debug)]
pub struct Enrolled {
    /// The Managed Box the token is bound to.
    pub box_name: BoxName,
    /// The token and its row id. The plaintext is shown once.
    pub token: NewBoxToken,
    /// The expiry in seconds since the Unix epoch.
    pub expires_at_unix: i64,
    /// Whether this was a renewal of a `ready` box. A first enrol is `false`.
    pub renewal: bool,
}

async fn audit(
    tx: &mut Transaction<'_, Postgres>,
    outcome: &str,
    managed_box_id: Option<i64>,
    reason: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(AUDIT_ENROL)
        .bind(outcome)
        .bind(managed_box_id)
        .bind(reason)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

async fn refuse(
    mut tx: Transaction<'_, Postgres>,
    managed_box_id: Option<i64>,
    reason: EnrolReason,
) -> EnrolError {
    let written = async {
        audit(&mut tx, "refused", managed_box_id, reason.code()).await?;
        tx.commit().await
    }
    .await;
    match written {
        Ok(()) => EnrolError::Refused(reason),
        Err(e) => EnrolError::Db(e),
    }
}

impl Users {
    /// Exchanges a verified pod identity for a per-Box token of the box's owner.
    ///
    /// The row is found by `pod_uid` and its recorded pod name must equal `pod_name`. A
    /// `starting` row enrols and moves to `ready`. A `ready` row renews only when
    /// `presented` is the current valid token bound to the box name and its owner; any other
    /// state is refused. The token is bound to the owner and to the box name, issued by the
    /// system and exempt from the cap on user-issued tokens, and every other active token of the
    /// name is closed in the same transaction. A refusal writes an audit row and changes
    /// nothing else.
    ///
    /// # Errors
    ///
    /// Returns [`EnrolError::Refused`] with the [`EnrolReason`] and [`EnrolError::Db`].
    pub async fn enrol_box(
        &self,
        pod_name: &PodName,
        pod_uid: &PodUid,
        presented: Option<&[u8]>,
        ttl: EnrolTtl,
    ) -> Result<Enrolled, EnrolError> {
        let mut tx = self.pool.begin().await?;
        let found: Option<(i64, i64, String, String, Option<String>)> =
            sqlx::query_as(FIND_MANAGED_BY_POD)
                .bind(pod_uid.as_str())
                .fetch_optional(&mut *tx)
                .await?;
        let Some((box_id, owner, name, state, recorded_pod)) = found else {
            return Err(refuse(tx, None, EnrolReason::NoSuchPod).await);
        };
        if recorded_pod.as_deref() != Some(pod_name.as_str()) {
            return Err(refuse(tx, Some(box_id), EnrolReason::PodMismatch).await);
        }
        let Ok(box_name) = BoxName::new(&name) else {
            return Err(EnrolError::Db(sqlx::Error::Decode(
                "managed_box name".into(),
            )));
        };
        if !box_name.is_managed() {
            return Err(refuse(tx, Some(box_id), EnrolReason::WrongState).await);
        }
        let renewal = match ManagedBoxState::parse(&state) {
            Some(ManagedBoxState::Starting) => false,
            Some(ManagedBoxState::Ready) => true,
            _ => return Err(refuse(tx, Some(box_id), EnrolReason::WrongState).await),
        };
        let owner_row = sqlx::query(LOCK_BOX_TOKEN_OWNER)
            .bind(owner)
            .fetch_optional(&mut *tx)
            .await?;
        if owner_row.is_none() {
            return Err(refuse(tx, Some(box_id), EnrolReason::WrongState).await);
        }
        if renewal {
            let Some(bytes) = presented else {
                return Err(refuse(tx, Some(box_id), EnrolReason::BoxTokenRequired).await);
            };
            let current: Option<i64> = sqlx::query_scalar(FIND_CURRENT_TOKEN)
                .bind(bytes)
                .bind(box_name.as_str())
                .bind(owner)
                .fetch_optional(&mut *tx)
                .await?;
            if current.is_none() {
                return Err(refuse(tx, Some(box_id), EnrolReason::BoxTokenInvalid).await);
            }
        }
        let closed: Vec<(i64, i64, bool)> = sqlx::query_as(CLOSE_BOX_TOKENS)
            .bind(box_name.as_str())
            .fetch_all(&mut *tx)
            .await?;
        for (closed_id, closed_user, expired) in closed {
            sqlx::query(AUDIT_BOX_TOKEN)
                .bind(closed_id)
                .bind(closed_user)
                .bind(box_name.as_str())
                .bind(if expired { "expired" } else { "revoke" })
                .execute(&mut *tx)
                .await?;
        }
        let token = Secret::new(format!("{BOX_TOKEN_PREFIX}{}", random_hex()));
        let (id, expires_at, expires_at_unix): (i64, String, i64) =
            sqlx::query_as(INSERT_SYSTEM_TOKEN)
                .bind(owner)
                .bind(box_name.as_str())
                .bind(token.expose())
                .bind(i32::try_from(ttl.as_hours()).unwrap_or(i32::MAX))
                .fetch_one(&mut *tx)
                .await?;
        sqlx::query(AUDIT_BOX_TOKEN)
            .bind(id)
            .bind(owner)
            .bind(box_name.as_str())
            .bind("issue")
            .execute(&mut *tx)
            .await?;
        sqlx::query(if renewal { MARK_RENEWED } else { MARK_READY })
            .bind(box_id)
            .execute(&mut *tx)
            .await?;
        let (outcome, reason) = if renewal {
            ("renewed", "renewal")
        } else {
            ("issued", "first_enrol")
        };
        audit(&mut tx, outcome, Some(box_id), reason).await?;
        tx.commit().await?;
        Ok(Enrolled {
            box_name,
            token: NewBoxToken {
                id,
                token,
                expires_at,
            },
            expires_at_unix,
            renewal,
        })
    }

    /// Writes a refused `box_enrol_audit` row for a request that never reached
    /// [`Users::enrol_box`], with no box. Only [`EnrolReason::Identity`] is meaningful here.
    ///
    /// # Errors
    ///
    /// Returns the database error.
    pub async fn audit_enrol_refusal(&self, reason: EnrolReason) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        audit(&mut tx, "refused", None, reason.code()).await?;
        tx.commit().await
    }
}
