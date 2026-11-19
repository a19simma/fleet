//! Read side of credential pools (ADR-0086): members with their per-window limit state.
//!
//! The reads take no lock. They feed display only, never selection, so a member set read
//! here is never trusted under the order stated on `lock_pool`.

use fleet_core::pool::{LimitReason, LimitSource, LimitStatus, Window};
use sqlx::Row;

use super::{CredentialStore, CredentialSummary, LIST, SealError, StoreError, summaries};

/// The priority a new member gets when the put names none; the `credentials.priority`
/// column default in migration 0057.
pub const DEFAULT_ROW_PRIORITY: i16 = 100;

const WINDOWS: &str = "\
SELECT credential_id, \"window\", status, remaining, \"limit\", utilization, \
(EXTRACT(EPOCH FROM reset_at) * 1000)::bigint AS reset_ms, \
(EXTRACT(EPOCH FROM observed_at) * 1000)::bigint AS observed_ms, source, reason \
FROM credential_limits WHERE credential_id = ANY($1) ORDER BY credential_id, \"window\"";

/// The limit state of one Credential in one window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowState {
    /// The provider window.
    pub window: Window,
    /// The last observed status.
    pub status: LimitStatus,
    /// Units left in the window, when the provider said.
    pub remaining: Option<i64>,
    /// Window size, when the provider said.
    pub limit: Option<i64>,
    /// Utilization in basis points, when the provider said.
    pub utilization_bp: Option<i16>,
    /// When the window resets, in ms since the Unix epoch, when known.
    pub reset_at_ms: Option<i64>,
    /// When the state was observed, in ms since the Unix epoch.
    pub observed_at_ms: i64,
    /// Store [`Clock`](crate::cred::clock::Clock) time minus `observed_at_ms`, at least zero.
    pub age_ms: i64,
    /// Where the observation came from.
    pub source: LimitSource,
    /// Why the status is what it is.
    pub reason: LimitReason,
}

/// One live agent Credential of a Pool and its limit state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolMember {
    /// The Credential, with its label and priority.
    pub credential: CredentialSummary,
    /// One entry per window with recorded state, in window-name order.
    pub windows: Vec<WindowState>,
}

fn parsed<T>(value: Option<T>) -> Result<T, StoreError> {
    value.ok_or(StoreError::Seal(SealError::Open))
}

fn window_state(row: &sqlx::postgres::PgRow, now_ms: i64) -> Result<WindowState, StoreError> {
    let window: String = row.try_get("window")?;
    let status: String = row.try_get("status")?;
    let source: String = row.try_get("source")?;
    let reason: String = row.try_get("reason")?;
    let observed_at_ms: i64 = row.try_get("observed_ms")?;
    Ok(WindowState {
        window: parsed(Window::from_wire_name(&window))?,
        status: parsed(LimitStatus::from_wire_name(&status))?,
        remaining: row.try_get("remaining")?,
        limit: row.try_get("limit")?,
        utilization_bp: row.try_get("utilization")?,
        reset_at_ms: row.try_get("reset_ms")?,
        observed_at_ms,
        age_ms: now_ms.saturating_sub(observed_at_ms).max(0),
        source: parsed(LimitSource::from_wire_name(&source))?,
        reason: parsed(LimitReason::from_wire_name(&reason))?,
    })
}

impl CredentialStore {
    /// The live agent Credentials of `user_id`, ordered by kind wire name, priority, then id,
    /// each with its limit windows. `only` keeps the one member with that id.
    ///
    /// Forge kinds have no Pool and never appear. Another user's id yields no member.
    ///
    /// # Errors
    ///
    /// [`StoreError::Seal`] when a stored kind, window, status, source or reason is unknown to
    /// this build and [`StoreError::Db`] for a database failure.
    pub async fn pool_members(
        &self,
        user_id: i64,
        only: Option<i64>,
    ) -> Result<Vec<PoolMember>, StoreError> {
        let rows = sqlx::query(LIST)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?;
        let mut members: Vec<CredentialSummary> = summaries(&rows)?
            .into_iter()
            .filter(|c| c.kind.is_agent() && only.is_none_or(|id| id == c.id))
            .collect();
        members.sort_by(|a, b| {
            (a.kind.wire_name(), a.priority, a.id).cmp(&(b.kind.wire_name(), b.priority, b.id))
        });
        let ids: Vec<i64> = members.iter().map(|c| c.id).collect();
        let now_ms = self.clock.now_ms();
        let rows = sqlx::query(WINDOWS)
            .bind(&ids)
            .fetch_all(&self.pool)
            .await?;
        let mut out: Vec<PoolMember> = members
            .into_iter()
            .map(|credential| PoolMember {
                credential,
                windows: Vec::new(),
            })
            .collect();
        for row in &rows {
            let id: i64 = row.try_get("credential_id")?;
            let state = window_state(row, now_ms)?;
            if let Some(member) = out.iter_mut().find(|m| m.credential.id == id) {
                member.windows.push(state);
            }
        }
        Ok(out)
    }
}
