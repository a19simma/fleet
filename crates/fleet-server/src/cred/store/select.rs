//! Credential selection under the pool row lock (ADR-0086).
//!
//! Selection locks the `credential_pools` row `FOR UPDATE` before it reads any member, so two
//! attempts for one User and kind serialise and the second sees the first's `last_picked_at`
//! and every limit write committed before it.

use fleet_core::credential::CredentialKind;
use sqlx::Row;

use super::{CredentialStore, StoreError, lock_pool};
use crate::cred::clock::Clock;

const JOB_OWNER: &str = "SELECT user_id FROM jobs WHERE job_id = $1";

const STICKY: &str = "SELECT credential_id FROM job_credential_pick \
WHERE job_id = $1 AND attempt = $2 AND kind = $3";

/// Reads every live member of one pool with its usable flag and selection keys.
///
/// Binds `$1` user id, `$2` kind and `$3` now in ms. `free_at_ms` is the latest future
/// `reset_at` among the member's `exhausted` windows; `stuck` marks an `exhausted` window with
/// no reset. Rows come in selection order.
const MEMBERS: &str = "\
WITH t AS (SELECT to_timestamp($3::bigint / 1000.0) AS now) \
SELECT c.id, \
(c.expires_at IS NOT NULL AND c.expires_at <= t.now) AS expired, \
EXISTS (SELECT 1 FROM credential_limits l WHERE l.credential_id = c.id AND l.status = 'disabled') AS disabled, \
EXISTS (SELECT 1 FROM credential_limits l WHERE l.credential_id = c.id AND l.status = 'exhausted' \
AND l.reset_at IS NULL) AS stuck, \
(SELECT (extract(epoch FROM max(l.reset_at)) * 1000)::bigint FROM credential_limits l \
WHERE l.credential_id = c.id AND l.status = 'exhausted' AND l.reset_at > t.now) AS free_at_ms, \
COALESCE((SELECT max(COALESCE(l.utilization, 0)) FROM credential_limits l \
WHERE l.credential_id = c.id), 0) AS utilization \
FROM credentials c CROSS JOIN t \
WHERE c.user_id = $1 AND c.kind = $2 AND c.tombstoned_at IS NULL \
ORDER BY c.priority, utilization, c.last_picked_at ASC NULLS FIRST, c.id";

const GROUP_STICKY: &str = "SELECT credential_id, kind FROM job_credential_pick \
WHERE job_id = $1 AND attempt = $2 AND kind = ANY($3::text[]) \
ORDER BY picked_at DESC, kind LIMIT 1";

const DROP_STALE: &str = "DELETE FROM job_credential_pick \
WHERE job_id = $1 AND attempt = $2 AND kind = ANY($3::text[]) AND kind <> $4";

const WRITE_PICK: &str = "\
INSERT INTO job_credential_pick (job_id, attempt, kind, credential_id, picked_at) \
VALUES ($1, $2, $3, $4, to_timestamp($5::bigint / 1000.0)) \
ON CONFLICT (job_id, attempt, kind) DO UPDATE SET credential_id = EXCLUDED.credential_id, \
picked_at = EXCLUDED.picked_at";

const WRITE_LAST_PICKED: &str =
    "UPDATE credentials SET last_picked_at = to_timestamp($2::bigint / 1000.0) WHERE id = $1";

pub(super) struct Member {
    pub(super) id: i64,
    pub(super) usable: bool,
    pub(super) free_at_ms: Option<i64>,
}

/// Picks the Credential of `kind` for `attempt` of `job_id` inside `tx` (ADR-0086).
///
/// `user_id` must own the Job. See [`CredentialStore::select_for_job`] for the rules.
pub(super) async fn select_in(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: i64,
    job_id: &str,
    attempt: i32,
    kind: CredentialKind,
    now_ms: i64,
) -> Result<i64, StoreError> {
    if !kind.is_agent() {
        return Err(StoreError::NotFound);
    }
    lock_pool(tx, user_id, kind).await?;
    let members = members(tx, user_id, kind, now_ms).await?;
    let sticky: Option<i64> = sqlx::query_scalar(STICKY)
        .bind(job_id)
        .bind(attempt)
        .bind(kind.wire_name())
        .fetch_optional(&mut **tx)
        .await?;
    if let Some(id) = sticky
        && members.iter().any(|m| m.usable && m.id == id)
    {
        return Ok(id);
    }
    let Some(chosen) = members.iter().find(|m| m.usable) else {
        return Err(StoreError::NoUsable {
            kind,
            earliest_reset_ms: members.iter().filter_map(|m| m.free_at_ms).min(),
        });
    };
    sqlx::query(WRITE_PICK)
        .bind(job_id)
        .bind(attempt)
        .bind(kind.wire_name())
        .bind(chosen.id)
        .bind(now_ms)
        .execute(&mut **tx)
        .await?;
    sqlx::query(WRITE_LAST_PICKED)
        .bind(chosen.id)
        .bind(now_ms)
        .execute(&mut **tx)
        .await?;
    Ok(chosen.id)
}

/// Reads the live members of the pool of `user_id` and `kind` in selection order.
///
/// The caller holds the pool row lock.
pub(super) async fn members(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: i64,
    kind: CredentialKind,
    now_ms: i64,
) -> Result<Vec<Member>, StoreError> {
    let rows = sqlx::query(MEMBERS)
        .bind(user_id)
        .bind(kind.wire_name())
        .bind(now_ms)
        .fetch_all(&mut **tx)
        .await?;
    let mut members = Vec::with_capacity(rows.len());
    for row in &rows {
        let expired: bool = row.try_get("expired")?;
        let disabled: bool = row.try_get("disabled")?;
        let stuck: bool = row.try_get("stuck")?;
        let free_at_ms: Option<i64> = row.try_get("free_at_ms")?;
        let never = expired || disabled || stuck;
        members.push(Member {
            id: row.try_get("id")?,
            usable: !never && free_at_ms.is_none(),
            free_at_ms: if never { None } else { free_at_ms },
        });
    }
    Ok(members)
}

/// Returns the group's existing pick for the attempt when its Credential is still usable.
///
/// Reads the newest `job_credential_pick` row of the attempt whose kind is in `kinds`, then
/// checks that member against its pool under the lock the caller holds.
async fn group_sticky(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: i64,
    job_id: &str,
    attempt: i32,
    kinds: &[CredentialKind],
    now_ms: i64,
) -> Result<Option<(i64, CredentialKind)>, StoreError> {
    let names: Vec<String> = kinds.iter().map(|k| k.wire_name().to_owned()).collect();
    let row: Option<(i64, String)> = sqlx::query_as(GROUP_STICKY)
        .bind(job_id)
        .bind(attempt)
        .bind(&names)
        .fetch_optional(&mut **tx)
        .await?;
    let Some((id, name)) = row else {
        return Ok(None);
    };
    let Some(kind) = kinds.iter().copied().find(|k| k.wire_name() == name) else {
        return Ok(None);
    };
    let members = members(tx, user_id, kind, now_ms).await?;
    Ok(members
        .iter()
        .any(|m| m.usable && m.id == id)
        .then_some((id, kind)))
}

impl CredentialStore {
    /// Replaces the agent rows of `found` with one picked Credential for the agent group.
    ///
    /// `group` is the static kind group of the Job's agent, whose pools the caller has already
    /// locked in the order stated on `lock_pool`; selection tries the group kinds present in
    /// `found`. Stickiness is per group: when the attempt
    /// already holds a pick of any group kind and that Credential is still usable, it is
    /// returned and nothing is written, even when a more preferred kind has become usable.
    /// Otherwise runs [`select_in`] per kind in `AGENT_KIND_PREFERENCE` order and stops at the
    /// first kind that yields a Credential, then deletes the attempt's pick rows of every other
    /// kind of `group`, present in `found` or not, so an attempt holds at most one agent pick
    /// per group. The agent row put back is the id [`select_in`] returns, so
    /// a member `found` lacks can never leave the group without a credential. When no kind has a
    /// usable member, fails with [`StoreError::NoUsable`] for the kind with the earliest known
    /// reset across the group, or the most preferred kind when none is known; nothing was
    /// written.
    pub(super) async fn pick_agents(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        user_id: i64,
        job_id: &str,
        attempt: i32,
        group: &[CredentialKind],
        found: &mut Vec<(i64, CredentialKind, bool)>,
    ) -> Result<(), StoreError> {
        let mut kinds: Vec<CredentialKind> = found
            .iter()
            .map(|(_, kind, _)| *kind)
            .filter(|kind| kind.is_agent())
            .collect();
        kinds.sort_by_key(|kind| super::preference_rank(*kind));
        kinds.dedup();
        let now_ms = self.clock.now_ms();
        if let Some((id, kind)) = group_sticky(tx, user_id, job_id, attempt, &kinds, now_ms).await?
        {
            found.retain(|(_, kind, _)| !kind.is_agent());
            found.push((id, kind, false));
            return Ok(());
        }
        let names: Vec<String> = group.iter().map(|k| k.wire_name().to_owned()).collect();
        let mut picked = None;
        let mut refusal: Option<(CredentialKind, Option<i64>)> = None;
        for kind in kinds {
            match select_in(tx, user_id, job_id, attempt, kind, now_ms).await {
                Ok(id) => {
                    picked = Some((id, kind, false));
                    break;
                }
                Err(StoreError::NoUsable {
                    kind,
                    earliest_reset_ms,
                }) => {
                    let earlier = match (refusal, earliest_reset_ms) {
                        (None, _) | (Some((_, None)), Some(_)) => true,
                        (Some((_, Some(best))), Some(ms)) => ms < best,
                        (Some(_), None) => false,
                    };
                    if earlier {
                        refusal = Some((kind, earliest_reset_ms));
                    }
                }
                Err(err) => return Err(err),
            }
        }
        let Some(picked) = picked else {
            let (kind, earliest_reset_ms) = refusal.ok_or(StoreError::NoAgentCredential)?;
            return Err(StoreError::NoUsable {
                kind,
                earliest_reset_ms,
            });
        };
        sqlx::query(DROP_STALE)
            .bind(job_id)
            .bind(attempt)
            .bind(&names)
            .bind(picked.1.wire_name())
            .execute(&mut **tx)
            .await?;
        found.retain(|(_, kind, _)| !kind.is_agent());
        found.push(picked);
        Ok(())
    }

    /// Picks the Credential of `kind` for one attempt of a Job (ADR-0086 Selection).
    ///
    /// Reads the Job owner unlocked, then locks the pool row of the owner and `kind` `FOR UPDATE`
    /// (step 2 of the order on `lock_pool`), then reads the live
    /// members. A member is usable when it is not expired at `clock` now, has no `disabled`
    /// window, and every `exhausted` window has a `reset_at` at or before now. When this
    /// attempt already holds a pick for `kind` and that member is usable, it is returned and
    /// nothing is written. Otherwise the first usable member by `priority` (lower first),
    /// maximum window utilization (unknown counts as 0), oldest `last_picked_at` (never picked
    /// first) and id is written to `job_credential_pick` and its `last_picked_at` set to now.
    ///
    /// # Errors
    ///
    /// [`StoreError::NoUsable`] when no member is usable, with the earliest instant a member
    /// that is neither expired, disabled nor exhausted without a reset becomes usable: for each
    /// such member the latest future `reset_at` of its `exhausted` windows, minimum across the
    /// pool, or `None` when there is no such member. Nothing is written.
    /// [`StoreError::NotFound`] when the Job is unknown or `kind` is not an agent kind.
    pub async fn select_for_job(
        &self,
        job_id: &str,
        attempt: i32,
        kind: CredentialKind,
        clock: &dyn Clock,
    ) -> Result<i64, StoreError> {
        let mut tx = self.pool.begin().await?;
        let owner: Option<i64> = sqlx::query_scalar(JOB_OWNER)
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(user_id) = owner else {
            return Err(StoreError::NotFound);
        };
        let id = select_in(&mut tx, user_id, job_id, attempt, kind, clock.now_ms()).await?;
        tx.commit().await?;
        Ok(id)
    }
}
