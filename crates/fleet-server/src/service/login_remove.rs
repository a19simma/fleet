//! `RemoveLogin` (ADR-0112): delete a login's directory on every box that holds it, then its
//! server state.
//!
//! The boxes are the login box named in the login row and the managed boxes that took a fan-out
//! copy. The server opens one `LoginRemove` shell session on each ready managed box. An Own Box
//! has no relay, and an offline, busy or paused box has no session, so those boxes keep their
//! files. The row, the fan-out state and the cached status go only when every box deleted its
//! directory: a row removed while a directory stays would come back with the next sweep. Backups
//! are CMS-encrypted per box (ADR-0131), so the server cannot cut one login out of them.

use std::future::Future;

use fleet_core::LoginName;
use sqlx::PgPool;

use crate::fanout::SessionError;

const LOGIN_BOX: &str = "\
SELECT login_box FROM credentials WHERE user_id = $1 AND kind = 'claude_login' \
AND host = 'claude' AND label = $2";

const MANAGED: &str = "\
SELECT id, name, state FROM managed_box WHERE owner_user_id = $1 AND (name = $3 OR id IN ( \
SELECT box_id FROM login_fanout_target WHERE owner_id = $1 AND login_name = $2)) ORDER BY id";

const ACTIVE: &str = "\
SELECT count(*) FROM jobs WHERE user_id = $1 AND claude_login = $2 \
AND state IN ('QUEUED', 'RUNNING')";

const DELETE_FANOUT: &str = "DELETE FROM login_fanout WHERE owner_id = $1 AND login_name = $2";

const DELETE_ROW: &str = "\
DELETE FROM credentials WHERE user_id = $1 AND kind = 'claude_login' AND host = 'claude' \
AND label = $2 AND NOT EXISTS (SELECT 1 FROM jobs WHERE user_id = $1 AND claude_login = $2 \
AND state IN ('QUEUED', 'RUNNING'))";

/// Opens the session that deletes a login directory on one box.
pub(super) trait LoginRemover: Send + Sync {
    /// Runs a `LoginRemove` session on the managed box `box_id` of `owner_id`.
    fn remove(
        &self,
        owner_id: i64,
        box_id: i64,
        login: &LoginName,
    ) -> impl Future<Output = Result<(), SessionError>> + Send;
}

/// Why a removal did not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoveError {
    /// The user holds no login of this name.
    NotFound,
    /// A Job of the login is queued or running.
    Active,
    /// The store failed.
    Storage,
}

/// What a removal did, or with a dry run would do.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Outcome {
    /// Boxes whose directory is deleted, or with a dry run every box that holds the login.
    pub(super) boxes: Vec<String>,
    /// Boxes whose files stay.
    pub(super) kept: Vec<String>,
    /// Whether the server row is gone.
    pub(super) removed: bool,
}

struct Holder {
    reachable: Option<i64>,
    name: String,
}

async fn holders(
    pool: &PgPool,
    user_id: i64,
    login: &LoginName,
) -> Result<Vec<Holder>, RemoveError> {
    let storage = |_| RemoveError::Storage;
    let login_box: Option<Option<String>> = sqlx::query_scalar(LOGIN_BOX)
        .bind(user_id)
        .bind(login.as_str())
        .fetch_optional(pool)
        .await
        .map_err(storage)?;
    let login_box = login_box.ok_or(RemoveError::NotFound)?;
    let managed: Vec<(i64, String, String)> = sqlx::query_as(MANAGED)
        .bind(user_id)
        .bind(login.as_str())
        .bind(login_box.as_deref().unwrap_or_default())
        .fetch_all(pool)
        .await
        .map_err(storage)?;
    let mut found: Vec<Holder> = managed
        .into_iter()
        .filter(|(_, _, state)| !matches!(state.as_str(), "gone" | "failed_start"))
        .map(|(id, name, state)| Holder {
            reachable: (state == "ready").then_some(id),
            name,
        })
        .collect();
    if let Some(name) = login_box.filter(|name| name.starts_with("own-")) {
        found.push(Holder {
            reachable: None,
            name,
        });
    }
    Ok(found)
}

async fn active_jobs(pool: &PgPool, user_id: i64, login: &LoginName) -> Result<i64, RemoveError> {
    sqlx::query_scalar(ACTIVE)
        .bind(user_id)
        .bind(login.as_str())
        .fetch_one(pool)
        .await
        .map_err(|_| RemoveError::Storage)
}

async fn delete_rows(pool: &PgPool, user_id: i64, login: &LoginName) -> Result<(), RemoveError> {
    let storage = |_| RemoveError::Storage;
    let mut tx = pool.begin().await.map_err(storage)?;
    sqlx::query(DELETE_FANOUT)
        .bind(user_id)
        .bind(login.as_str())
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
    let deleted = sqlx::query(DELETE_ROW)
        .bind(user_id)
        .bind(login.as_str())
        .execute(&mut *tx)
        .await
        .map_err(storage)?
        .rows_affected();
    if deleted == 0 {
        tx.rollback().await.map_err(storage)?;
        return Err(if active_jobs(pool, user_id, login).await? > 0 {
            RemoveError::Active
        } else {
            RemoveError::NotFound
        });
    }
    tx.commit().await.map_err(storage)
}

/// Removes the login `login` of `user_id`, or with `dry_run` only lists the boxes that hold it.
///
/// A login with a queued or running Job is refused before any box is touched, and the row delete
/// repeats the check. `remover` is `None` while the Box shell is off, which keeps every box.
pub(super) async fn run<R: LoginRemover>(
    pool: &PgPool,
    remover: Option<&R>,
    user_id: i64,
    login: &LoginName,
    dry_run: bool,
) -> Result<Outcome, RemoveError> {
    let holders = holders(pool, user_id, login).await?;
    if active_jobs(pool, user_id, login).await? > 0 {
        return Err(RemoveError::Active);
    }
    let mut outcome = Outcome::default();
    if dry_run {
        outcome.boxes = holders.into_iter().map(|holder| holder.name).collect();
        return Ok(outcome);
    }
    for holder in holders {
        let deleted = match (holder.reachable, remover) {
            (Some(box_id), Some(remover)) => remover.remove(user_id, box_id, login).await.is_ok(),
            _ => false,
        };
        if deleted {
            outcome.boxes.push(holder.name);
        } else {
            outcome.kept.push(holder.name);
        }
    }
    if outcome.kept.is_empty() {
        delete_rows(pool, user_id, login).await?;
        outcome.removed = true;
        tracing::info!(
            login = login.as_str(),
            boxes = outcome.boxes.len(),
            "login removed"
        );
    } else {
        tracing::warn!(
            login = login.as_str(),
            deleted = outcome.boxes.len(),
            kept = outcome.kept.len(),
            "login kept: a box could not delete its directory"
        );
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct Fake {
        fail: Vec<i64>,
        calls: Mutex<Vec<i64>>,
    }

    impl LoginRemover for Fake {
        fn remove(
            &self,
            _owner_id: i64,
            box_id: i64,
            _login: &LoginName,
        ) -> impl Future<Output = Result<(), SessionError>> + Send {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(box_id);
            }
            std::future::ready(if self.fail.contains(&box_id) {
                Err(SessionError::Unavailable)
            } else {
                Ok(())
            })
        }
    }

    async fn user(pool: &PgPool) -> i64 {
        sqlx::query_scalar("INSERT INTO users (username) VALUES ('alice') RETURNING id")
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

    async fn login(pool: &PgPool, owner: i64, name: &str, login_box: &str) {
        sqlx::query(
            "INSERT INTO credentials (user_id, kind, host, label, shape, login_state, login_box, \
             login_auth) VALUES ($1, 'claude_login', 'claude', $2, 'resident', 'ready', $3, 'token')",
        )
        .bind(owner)
        .bind(name)
        .bind(login_box)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn rows(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM credentials WHERE kind = 'claude_login'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn work() -> LoginName {
        LoginName::new("work").unwrap()
    }

    #[sqlx::test]
    async fn a_removal_deletes_on_the_login_box_and_each_fanout_target_then_the_row(pool: PgPool) {
        let owner = user(&pool).await;
        let (login_id, login_box) = managed_box(&pool, owner, "ready").await;
        let (target_id, target) = managed_box(&pool, owner, "ready").await;
        login(&pool, owner, "work", &login_box).await;
        sqlx::query(
            "INSERT INTO login_fanout (owner_id, login_name, login_box_id, mode) \
             VALUES ($1, 'work', $2, 'interactive_fanout')",
        )
        .bind(owner)
        .bind(login_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO login_fanout_target (owner_id, login_name, box_id, expires_at) \
             VALUES ($1, 'work', $2, now() + interval '1 hour')",
        )
        .bind(owner)
        .bind(target_id)
        .execute(&pool)
        .await
        .unwrap();
        let fake = Fake::default();
        let outcome = run(&pool, Some(&fake), owner, &work(), false)
            .await
            .unwrap();
        assert_eq!(outcome.boxes, [login_box, target]);
        assert_eq!(outcome.kept.len(), 0);
        assert!(outcome.removed);
        assert_eq!(*fake.calls.lock().unwrap(), [login_id, target_id]);
        assert_eq!(rows(&pool).await, 0);
        let fanout: i64 = sqlx::query_scalar("SELECT count(*) FROM login_fanout")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(fanout, 0);
    }

    #[sqlx::test]
    async fn a_login_with_an_active_job_removes_nothing(pool: PgPool) {
        let owner = user(&pool).await;
        let (_, login_box) = managed_box(&pool, owner, "ready").await;
        login(&pool, owner, "work", &login_box).await;
        sqlx::query(
            "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, user_id, \
             claude_login) VALUES ('j1', 'p', 'r', 'main', 'b', false, 'RUNNING', $1, 'work')",
        )
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        let fake = Fake::default();
        let outcome = run(&pool, Some(&fake), owner, &work(), false).await;
        assert_eq!(outcome, Err(RemoveError::Active));
        assert_eq!(fake.calls.lock().unwrap().len(), 0);
        assert_eq!(rows(&pool).await, 1);
    }

    #[sqlx::test]
    async fn an_unreachable_box_keeps_the_row_and_the_fanout_state(pool: PgPool) {
        let owner = user(&pool).await;
        let (login_id, login_box) = managed_box(&pool, owner, "ready").await;
        let (offline_id, offline) = managed_box(&pool, owner, "draining").await;
        login(&pool, owner, "work", &login_box).await;
        sqlx::query(
            "INSERT INTO login_fanout (owner_id, login_name, login_box_id, mode) \
             VALUES ($1, 'work', $2, 'interactive_fanout')",
        )
        .bind(owner)
        .bind(login_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO login_fanout_target (owner_id, login_name, box_id, expires_at) \
             VALUES ($1, 'work', $2, now() + interval '1 hour')",
        )
        .bind(owner)
        .bind(offline_id)
        .execute(&pool)
        .await
        .unwrap();
        let fake = Fake::default();
        let outcome = run(&pool, Some(&fake), owner, &work(), false)
            .await
            .unwrap();
        assert_eq!(outcome.boxes, [login_box]);
        assert_eq!(outcome.kept, [offline]);
        assert!(!outcome.removed);
        assert_eq!(rows(&pool).await, 1);
    }

    #[sqlx::test]
    async fn a_dry_run_lists_the_boxes_and_changes_nothing(pool: PgPool) {
        let owner = user(&pool).await;
        let (_, login_box) = managed_box(&pool, owner, "ready").await;
        login(&pool, owner, "work", &login_box).await;
        let fake = Fake::default();
        let outcome = run(&pool, Some(&fake), owner, &work(), true).await.unwrap();
        assert_eq!(outcome.boxes, [login_box]);
        assert!(!outcome.removed);
        assert_eq!(fake.calls.lock().unwrap().len(), 0);
        assert_eq!(rows(&pool).await, 1);
    }
}
