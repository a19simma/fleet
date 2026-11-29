//! `RemoveLogin` (ADR-0112): delete a login's directory on every box that holds it, then its
//! server state.
//!
//! The boxes are the login box named in the login row, the managed boxes that took a fan-out copy
//! and the boxes a failed earlier removal left pending. A plan names them and changes nothing. A
//! confirmed removal first takes an advisory lock on the login, so a second removal of the same
//! login is refused while one runs, then marks the row `removing` in one transaction that locks it, checks for
//! active Jobs and drops the fan-out rows: enqueue, claim and the fan-out scheduler refuse a
//! login in that state. The server then opens one `LoginRemove` shell session per ready managed
//! box, four at a time, each bounded by [`BOX_LIMIT`]. An Own Box has no relay, and an offline,
//! busy or paused box has no session, so those boxes keep their files. The row goes when every
//! box deleted its directory, or with `force` whatever the boxes did. Otherwise the row stays
//! `removing` with the kept boxes pending, and a re-run finishes the job. Backups are CMS-encrypted
//! per box (ADR-0131), so the server cannot cut one login out of them.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use fleet_core::LoginName;
use sqlx::{PgConnection, PgPool};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::fanout::{SESSION_LIMIT, SessionError};

/// The most boxes one removal deletes on at the same time.
const CONCURRENCY: usize = 4;

/// How long one box gets to delete its directory: the session limit plus time for the session to
/// close, record its end and clean up before this outer limit cancels it.
pub(super) const BOX_LIMIT: Duration = SESSION_LIMIT.saturating_add(Duration::from_secs(5));

macro_rules! login_row {
    () => {
        "SELECT login_box, login_removing_boxes FROM credentials WHERE user_id = $1 \
AND kind = 'claude_login' AND host = 'claude' AND label = $2"
    };
}

const READ_ROW: &str = login_row!();

const LOCK_ROW: &str = concat!(login_row!(), " FOR UPDATE");

const TARGET_NAMES: &str = "\
SELECT mb.name FROM login_fanout_target t JOIN managed_box mb ON mb.id = t.box_id \
WHERE t.owner_id = $1 AND t.login_name = $2 ORDER BY mb.id";

const OWN: &str = "SELECT name FROM own_box WHERE owner_user_id = $1 AND name = ANY($2)";

const RUN_LOCK: &str =
    "SELECT pg_try_advisory_xact_lock(hashtextextended($1::text || ':' || $2, 0))";

const MANAGED: &str = "\
SELECT id, name, state FROM managed_box WHERE owner_user_id = $1 AND name = ANY($2)";

const ACTIVE: &str = "\
SELECT count(*) FROM jobs WHERE user_id = $1 AND claude_login = $2 \
AND state IN ('QUEUED', 'RUNNING')";

const MARK: &str = "\
UPDATE credentials SET login_removing_at = COALESCE(login_removing_at, now()), \
login_removing_boxes = ARRAY(SELECT DISTINCT unnest(login_removing_boxes || $3)) WHERE user_id = $1 AND kind = 'claude_login' AND host = 'claude' \
AND label = $2";

const PEND: &str = "\
UPDATE credentials SET login_removing_boxes = $3 WHERE user_id = $1 AND kind = 'claude_login' \
AND host = 'claude' AND label = $2";

const CLEAR: &str = "\
UPDATE credentials SET login_removing_at = NULL, login_removing_boxes = '{}' WHERE user_id = $1 AND kind = 'claude_login' \
AND host = 'claude' AND label = $2";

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

/// Why a removal did not run or did not finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoveError {
    /// The user holds no login of this name.
    NotFound,
    /// A Job of the login is queued or running. Nothing was touched.
    Active,
    /// Another removal of the login is running. Nothing was touched.
    Running,
    /// A Job started after the boxes were touched: files may already be deleted. The login is
    /// open for Jobs again and the row stays.
    ActiveLate,
    /// The store failed before any box was touched.
    Storage,
    /// The store failed after boxes were touched: files may already be deleted.
    StorageLate,
}

/// What a removal did, or a plan would do.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Outcome {
    /// Boxes whose directory is deleted, or in a plan every box that holds the login.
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

fn early(_: sqlx::Error) -> RemoveError {
    RemoveError::Storage
}

fn late(_: sqlx::Error) -> RemoveError {
    RemoveError::StorageLate
}

async fn names(
    conn: &mut PgConnection,
    user_id: i64,
    login: &LoginName,
    lock: bool,
) -> Result<Vec<String>, RemoveError> {
    let row: Option<(Option<String>, Vec<String>)> =
        sqlx::query_as(if lock { LOCK_ROW } else { READ_ROW })
            .bind(user_id)
            .bind(login.as_str())
            .fetch_optional(&mut *conn)
            .await
            .map_err(early)?;
    let (login_box, pending) = row.ok_or(RemoveError::NotFound)?;
    let targets: Vec<String> = sqlx::query_scalar(TARGET_NAMES)
        .bind(user_id)
        .bind(login.as_str())
        .fetch_all(&mut *conn)
        .await
        .map_err(early)?;
    let mut names: Vec<String> = Vec::new();
    for name in login_box.into_iter().chain(targets).chain(pending) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Ok(names)
}

async fn holders(
    conn: &mut PgConnection,
    user_id: i64,
    names: &[String],
) -> Result<Vec<Holder>, RemoveError> {
    let own: Vec<String> = sqlx::query_scalar(OWN)
        .bind(user_id)
        .bind(names)
        .fetch_all(&mut *conn)
        .await
        .map_err(early)?;
    let managed: Vec<(i64, String, String)> = sqlx::query_as(MANAGED)
        .bind(user_id)
        .bind(names)
        .fetch_all(&mut *conn)
        .await
        .map_err(early)?;
    Ok(names
        .iter()
        .filter_map(|name| {
            if own.contains(name) {
                return Some(Holder {
                    reachable: None,
                    name: name.clone(),
                });
            }
            let (id, _, state) = managed.iter().find(|(_, found, _)| found == name)?;
            (!matches!(state.as_str(), "gone" | "failed_start" | "lost")).then(|| Holder {
                reachable: (state == "ready").then_some(*id),
                name: name.clone(),
            })
        })
        .collect())
}

async fn active_jobs(
    conn: &mut PgConnection,
    user_id: i64,
    login: &LoginName,
) -> Result<i64, RemoveError> {
    sqlx::query_scalar(ACTIVE)
        .bind(user_id)
        .bind(login.as_str())
        .fetch_one(&mut *conn)
        .await
        .map_err(early)
}

/// Names the boxes that hold the login `login` of `user_id` and changes nothing.
///
/// A login with a queued or running Job is refused.
pub(super) async fn plan(
    pool: &PgPool,
    user_id: i64,
    login: &LoginName,
) -> Result<Vec<String>, RemoveError> {
    let mut conn = pool.acquire().await.map_err(early)?;
    let names = names(&mut conn, user_id, login, false).await?;
    if active_jobs(&mut conn, user_id, login).await? > 0 {
        return Err(RemoveError::Active);
    }
    Ok(holders(&mut conn, user_id, &names)
        .await?
        .into_iter()
        .map(|holder| holder.name)
        .collect())
}

async fn begin(pool: &PgPool, user_id: i64, login: &LoginName) -> Result<Vec<String>, RemoveError> {
    let mut tx = pool.begin().await.map_err(early)?;
    let names = names(&mut tx, user_id, login, true).await?;
    if active_jobs(&mut tx, user_id, login).await? > 0 {
        return Err(RemoveError::Active);
    }
    sqlx::query(MARK)
        .bind(user_id)
        .bind(login.as_str())
        .bind(&names)
        .execute(&mut *tx)
        .await
        .map_err(early)?;
    sqlx::query(DELETE_FANOUT)
        .bind(user_id)
        .bind(login.as_str())
        .execute(&mut *tx)
        .await
        .map_err(early)?;
    tx.commit().await.map_err(early)?;
    let counted = match pool.acquire().await {
        Ok(mut conn) => active_jobs(&mut conn, user_id, login).await,
        Err(_) => Err(RemoveError::Storage),
    };
    match counted {
        Ok(0) => Ok(names),
        Ok(_) => {
            clear(pool, user_id, login).await;
            Err(RemoveError::Active)
        }
        Err(error) => {
            clear(pool, user_id, login).await;
            Err(error)
        }
    }
}

async fn clear(pool: &PgPool, user_id: i64, login: &LoginName) {
    let cleared = sqlx::query(CLEAR)
        .bind(user_id)
        .bind(login.as_str())
        .execute(pool)
        .await;
    if cleared.is_err() {
        tracing::warn!(
            user_id,
            login = login.as_str(),
            "login stays in the removing state: clearing it failed"
        );
    }
}

async fn pend(
    pool: &PgPool,
    user_id: i64,
    login: &LoginName,
    pending: &[String],
) -> Result<(), RemoveError> {
    sqlx::query(PEND)
        .bind(user_id)
        .bind(login.as_str())
        .bind(pending)
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(late)
}

async fn delete_row(pool: &PgPool, user_id: i64, login: &LoginName) -> Result<(), RemoveError> {
    let deleted = sqlx::query(DELETE_ROW)
        .bind(user_id)
        .bind(login.as_str())
        .execute(pool)
        .await
        .map_err(late)?
        .rows_affected();
    if deleted > 0 {
        return Ok(());
    }
    let mut conn = pool.acquire().await.map_err(late)?;
    match active_jobs(&mut conn, user_id, login).await {
        Ok(0) => Ok(()),
        Ok(_) => Err(RemoveError::ActiveLate),
        Err(_) => Err(RemoveError::StorageLate),
    }
}

fn class(
    result: &Result<Result<(), SessionError>, tokio::time::error::Elapsed>,
) -> Option<&'static str> {
    match result {
        Ok(Ok(())) => None,
        Ok(Err(SessionError::Unavailable)) => Some("unavailable"),
        Ok(Err(SessionError::Failed)) => Some("failed"),
        Err(_) => Some("timeout"),
    }
}

async fn delete_files<R: LoginRemover + Clone + 'static>(
    remover: Option<&R>,
    user_id: i64,
    login: &LoginName,
    holders: &[Holder],
    limit: Duration,
) -> Vec<Option<&'static str>> {
    let mut errors: Vec<Option<&'static str>> = holders
        .iter()
        .map(|holder| {
            Some(match (holder.reachable, remover) {
                (Some(_), Some(_)) => "failed",
                (Some(_), None) => "shell_off",
                (None, _) => "unreachable",
            })
        })
        .collect();
    let gate = Arc::new(Semaphore::new(CONCURRENCY));
    let mut set = JoinSet::new();
    for (index, holder) in holders.iter().enumerate() {
        let (Some(box_id), Some(remover)) = (holder.reachable, remover) else {
            continue;
        };
        let remover = remover.clone();
        let gate = Arc::clone(&gate);
        let login = login.clone();
        set.spawn(async move {
            let _permit = gate.acquire_owned().await;
            let done = timeout(limit, remover.remove(user_id, box_id, &login)).await;
            (index, class(&done))
        });
    }
    while let Some(joined) = set.join_next().await {
        if let Ok((index, error)) = joined
            && let Some(slot) = errors.get_mut(index)
        {
            *slot = error;
        }
    }
    errors
}

async fn confirm<R: LoginRemover + Clone + 'static>(
    pool: &PgPool,
    remover: Option<&R>,
    user_id: i64,
    login: &LoginName,
    force: bool,
    limit: Duration,
) -> Result<Outcome, RemoveError> {
    let mut guard = pool.begin().await.map_err(early)?;
    let free: bool = sqlx::query_scalar(RUN_LOCK)
        .bind(user_id)
        .bind(login.as_str())
        .fetch_one(&mut *guard)
        .await
        .map_err(early)?;
    if !free {
        return Err(RemoveError::Running);
    }
    let names = begin(pool, user_id, login).await?;
    let found = match pool.acquire().await {
        Ok(mut conn) => holders(&mut conn, user_id, &names).await,
        Err(_) => Err(RemoveError::Storage),
    };
    let found = match found {
        Ok(found) => found,
        Err(error) => {
            clear(pool, user_id, login).await;
            return Err(error);
        }
    };
    let errors = delete_files(remover, user_id, login, &found, limit).await;
    let mut outcome = Outcome::default();
    for (holder, error) in found.into_iter().zip(errors) {
        match error {
            None => {
                tracing::info!(
                    user_id,
                    login = login.as_str(),
                    box_name = holder.name,
                    "login directory deleted"
                );
                outcome.boxes.push(holder.name);
            }
            Some(error) => {
                tracing::warn!(
                    user_id,
                    login = login.as_str(),
                    box_name = holder.name,
                    error,
                    "login directory kept"
                );
                outcome.kept.push(holder.name);
            }
        }
    }
    let deleting = outcome.kept.is_empty() || force;
    if let Err(error) = pend(pool, user_id, login, &outcome.kept).await {
        if !deleting {
            return Err(error);
        }
        tracing::warn!(
            user_id,
            login = login.as_str(),
            "pending boxes not saved: the row is removed next"
        );
    }
    if !deleting {
        tracing::warn!(
            user_id,
            login = login.as_str(),
            kept = outcome.kept.len(),
            "login stays removing: a box kept its directory"
        );
        return Ok(outcome);
    }
    if let Err(error) = delete_row(pool, user_id, login).await {
        clear(pool, user_id, login).await;
        return Err(error);
    }
    outcome.removed = true;
    tracing::info!(
        user_id,
        login = login.as_str(),
        deleted = outcome.boxes.len(),
        kept = outcome.kept.len(),
        "login removed"
    );
    Ok(outcome)
}

/// Removes the login `login` of `user_id`: its directory on every box, then the row.
///
/// A login with a queued or running Job is refused before any box is touched. `remover` is `None`
/// while the Box shell is off, which keeps every box.
pub(super) async fn run<R: LoginRemover + Clone + 'static>(
    pool: &PgPool,
    remover: Option<&R>,
    user_id: i64,
    login: &LoginName,
    force: bool,
) -> Result<Outcome, RemoveError> {
    confirm(pool, remover, user_id, login, force, BOX_LIMIT).await
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    const CONFIRM: bool = false;
    const FORCE: bool = true;

    #[derive(Clone, Default)]
    struct Fake {
        fail: Vec<i64>,
        hang: Vec<i64>,
        job_on_call: Option<PgPool>,
        calls: Arc<Mutex<Vec<i64>>>,
    }

    impl Fake {
        fn called(&self) -> Vec<i64> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl LoginRemover for Fake {
        fn remove(
            &self,
            owner_id: i64,
            box_id: i64,
            _login: &LoginName,
        ) -> impl Future<Output = Result<(), SessionError>> + Send {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(box_id);
            }
            let fail = self.fail.contains(&box_id);
            let hang = self.hang.contains(&box_id);
            let pool = self.job_on_call.clone();
            async move {
                if let Some(pool) = pool {
                    sqlx::query(
                        "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, \
                         user_id, claude_login) \
                         VALUES ('late', 'p', 'r', 'main', 'b', false, 'QUEUED', $1, 'work')",
                    )
                    .bind(owner_id)
                    .execute(&pool)
                    .await
                    .unwrap();
                }
                if hang {
                    std::future::pending::<()>().await;
                }
                if fail {
                    Err(SessionError::Failed)
                } else {
                    Ok(())
                }
            }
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
            "INSERT INTO credentials (user_id, kind, host, label, shape, fingerprint, login_state, \
             login_box, login_auth) \
             VALUES ($1, 'claude_login', 'claude', $2, 'resident', '', 'ready', $3, 'token')",
        )
        .bind(owner)
        .bind(name)
        .bind(login_box)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn fanout(pool: &PgPool, owner: i64, login_box_id: i64, target_id: Option<i64>) {
        sqlx::query(
            "INSERT INTO login_fanout (owner_id, login_name, login_box_id, mode) \
             VALUES ($1, 'work', $2, 'interactive_fanout')",
        )
        .bind(owner)
        .bind(login_box_id)
        .execute(pool)
        .await
        .unwrap();
        if let Some(target_id) = target_id {
            sqlx::query(
                "INSERT INTO login_fanout_target (owner_id, login_name, box_id, expires_at) \
                 VALUES ($1, 'work', $2, now() + interval '1 hour')",
            )
            .bind(owner)
            .bind(target_id)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn rows(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM credentials WHERE kind = 'claude_login'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn fanout_rows(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM login_fanout")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn removing(pool: &PgPool) -> bool {
        sqlx::query_scalar("SELECT login_removing_at IS NOT NULL FROM credentials")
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
        fanout(&pool, owner, login_id, Some(target_id)).await;
        let fake = Fake::default();
        let outcome = run(&pool, Some(&fake), owner, &work(), CONFIRM)
            .await
            .unwrap();
        assert_eq!(outcome.boxes, [login_box, target]);
        assert_eq!(outcome.kept.len(), 0);
        assert!(outcome.removed);
        assert_eq!(fake.called().len(), 2);
        assert_eq!(rows(&pool).await, 0);
        assert_eq!(fanout_rows(&pool).await, 0);
    }

    #[sqlx::test]
    async fn a_login_with_an_active_job_removes_nothing_and_stays_open(pool: PgPool) {
        let owner = user(&pool).await;
        let (login_id, login_box) = managed_box(&pool, owner, "ready").await;
        login(&pool, owner, "work", &login_box).await;
        fanout(&pool, owner, login_id, None).await;
        sqlx::query(
            "INSERT INTO jobs (job_id, prompt, repo, base_ref, branch, open_pr, state, user_id, \
             claude_login) VALUES ('j1', 'p', 'r', 'main', 'b', false, 'RUNNING', $1, 'work')",
        )
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        let fake = Fake::default();
        let outcome = run(&pool, Some(&fake), owner, &work(), CONFIRM).await;
        assert_eq!(outcome, Err(RemoveError::Active));
        assert_eq!(fake.called().len(), 0);
        assert_eq!(rows(&pool).await, 1);
        assert_eq!(fanout_rows(&pool).await, 1);
        assert!(!removing(&pool).await);
    }

    #[sqlx::test]
    async fn a_job_that_appears_after_the_boxes_were_touched_leaves_the_login_recoverable(
        pool: PgPool,
    ) {
        let owner = user(&pool).await;
        let (_, login_box) = managed_box(&pool, owner, "ready").await;
        login(&pool, owner, "work", &login_box).await;
        let fake = Fake {
            job_on_call: Some(pool.clone()),
            ..Fake::default()
        };
        let outcome = run(&pool, Some(&fake), owner, &work(), CONFIRM).await;
        assert_eq!(outcome, Err(RemoveError::ActiveLate));
        assert_eq!(rows(&pool).await, 1);
        assert!(!removing(&pool).await);
        let pending: Vec<String> =
            sqlx::query_scalar("SELECT login_removing_boxes FROM credentials")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(pending.len(), 0);
        sqlx::query("DELETE FROM jobs")
            .execute(&pool)
            .await
            .unwrap();
        let again = run(&pool, Some(&Fake::default()), owner, &work(), CONFIRM)
            .await
            .unwrap();
        assert!(again.removed);
        assert_eq!(rows(&pool).await, 0);
    }

    #[sqlx::test]
    async fn an_unreachable_box_keeps_the_row_removing_and_drops_the_fanout_state(pool: PgPool) {
        let owner = user(&pool).await;
        let (login_id, login_box) = managed_box(&pool, owner, "ready").await;
        let (offline_id, offline) = managed_box(&pool, owner, "draining").await;
        login(&pool, owner, "work", &login_box).await;
        fanout(&pool, owner, login_id, Some(offline_id)).await;
        let fake = Fake::default();
        let outcome = run(&pool, Some(&fake), owner, &work(), CONFIRM)
            .await
            .unwrap();
        assert_eq!(outcome.boxes, [login_box]);
        assert_eq!(outcome.kept.as_slice(), std::slice::from_ref(&offline));
        assert!(!outcome.removed);
        assert_eq!(rows(&pool).await, 1);
        assert!(removing(&pool).await);
        assert_eq!(fanout_rows(&pool).await, 0);
        let pending: Vec<String> =
            sqlx::query_scalar("SELECT login_removing_boxes FROM credentials")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(pending, [offline]);
    }

    #[sqlx::test]
    async fn a_partial_failure_then_a_rerun_finishes_the_removal(pool: PgPool) {
        let owner = user(&pool).await;
        let (login_id, login_box) = managed_box(&pool, owner, "ready").await;
        let (target_id, target) = managed_box(&pool, owner, "ready").await;
        login(&pool, owner, "work", &login_box).await;
        fanout(&pool, owner, login_id, Some(target_id)).await;
        let failing = Fake {
            fail: vec![target_id],
            ..Fake::default()
        };
        let first = run(&pool, Some(&failing), owner, &work(), CONFIRM)
            .await
            .unwrap();
        assert_eq!(first.kept, [target]);
        assert!(!first.removed);
        assert_eq!(rows(&pool).await, 1);
        let healthy = Fake::default();
        let second = run(&pool, Some(&healthy), owner, &work(), CONFIRM)
            .await
            .unwrap();
        assert_eq!(second.kept.len(), 0);
        assert!(second.removed);
        assert!(healthy.called().contains(&target_id));
        assert_eq!(rows(&pool).await, 0);
    }

    #[sqlx::test]
    async fn without_a_shell_every_box_is_kept_and_force_still_removes_the_row(pool: PgPool) {
        let owner = user(&pool).await;
        let (_, login_box) = managed_box(&pool, owner, "ready").await;
        login(&pool, owner, "work", &login_box).await;
        let kept = run(&pool, None::<&Fake>, owner, &work(), CONFIRM)
            .await
            .unwrap();
        assert_eq!(kept.kept.as_slice(), std::slice::from_ref(&login_box));
        assert!(!kept.removed);
        assert_eq!(rows(&pool).await, 1);
        let forced = run(&pool, None::<&Fake>, owner, &work(), FORCE)
            .await
            .unwrap();
        assert_eq!(forced.kept, [login_box]);
        assert!(forced.removed);
        assert_eq!(rows(&pool).await, 0);
    }

    #[sqlx::test]
    async fn an_own_box_keeps_its_files_until_force_removes_the_row(pool: PgPool) {
        let owner = user(&pool).await;
        let own: String = sqlx::query_scalar(
            "INSERT INTO own_box (owner_user_id, state) VALUES ($1, 'enrolled') RETURNING name",
        )
        .bind(owner)
        .fetch_one(&pool)
        .await
        .unwrap();
        login(&pool, owner, "work", &own).await;
        let fake = Fake::default();
        let kept = run(&pool, Some(&fake), owner, &work(), CONFIRM)
            .await
            .unwrap();
        assert_eq!(kept.kept.as_slice(), std::slice::from_ref(&own));
        assert!(!kept.removed);
        assert_eq!(rows(&pool).await, 1);
        let forced = run(&pool, Some(&fake), owner, &work(), FORCE)
            .await
            .unwrap();
        assert_eq!(forced.kept.as_slice(), std::slice::from_ref(&own));
        assert!(forced.removed);
        assert_eq!(rows(&pool).await, 0);
        assert_eq!(fake.called().len(), 0);
    }

    #[sqlx::test]
    async fn a_lost_box_is_dropped_and_does_not_pend(pool: PgPool) {
        let owner = user(&pool).await;
        let (_, lost) = managed_box(&pool, owner, "lost").await;
        login(&pool, owner, "work", &lost).await;
        let fake = Fake::default();
        let outcome = run(&pool, Some(&fake), owner, &work(), CONFIRM)
            .await
            .unwrap();
        assert_eq!(outcome.kept.len(), 0);
        assert!(outcome.removed);
        assert_eq!(fake.called().len(), 0);
    }

    #[sqlx::test]
    async fn an_own_prefixed_name_without_an_own_box_row_is_dropped(pool: PgPool) {
        let owner = user(&pool).await;
        login(&pool, owner, "work", "own-99").await;
        let outcome = run(&pool, Some(&Fake::default()), owner, &work(), CONFIRM)
            .await
            .unwrap();
        assert_eq!(outcome.kept.len(), 0);
        assert!(outcome.removed);
    }

    #[sqlx::test]
    async fn a_second_removal_of_the_same_login_is_refused_while_one_runs(pool: PgPool) {
        let owner = user(&pool).await;
        let (_, login_box) = managed_box(&pool, owner, "ready").await;
        login(&pool, owner, "work", &login_box).await;
        let mut holder = pool.begin().await.unwrap();
        let free: bool = sqlx::query_scalar(RUN_LOCK)
            .bind(owner)
            .bind("work")
            .fetch_one(&mut *holder)
            .await
            .unwrap();
        assert!(free);
        let fake = Fake::default();
        let outcome = run(&pool, Some(&fake), owner, &work(), CONFIRM).await;
        assert_eq!(outcome, Err(RemoveError::Running));
        assert_eq!(fake.called().len(), 0);
        assert!(!removing(&pool).await);
        drop(holder);
        assert!(
            run(&pool, Some(&fake), owner, &work(), CONFIRM)
                .await
                .unwrap()
                .removed
        );
    }

    #[test]
    fn the_box_limit_outlasts_the_session_limit() {
        assert!(BOX_LIMIT > SESSION_LIMIT);
    }

    #[sqlx::test]
    async fn a_hung_box_times_out_and_the_others_still_finish(pool: PgPool) {
        let owner = user(&pool).await;
        let (login_id, login_box) = managed_box(&pool, owner, "ready").await;
        let (hung_id, hung) = managed_box(&pool, owner, "ready").await;
        login(&pool, owner, "work", &login_box).await;
        fanout(&pool, owner, login_id, Some(hung_id)).await;
        let fake = Fake {
            hang: vec![hung_id],
            ..Fake::default()
        };
        let outcome = confirm(
            &pool,
            Some(&fake),
            owner,
            &work(),
            CONFIRM,
            Duration::from_millis(100),
        )
        .await
        .unwrap();
        assert_eq!(outcome.boxes, [login_box]);
        assert_eq!(outcome.kept, [hung]);
        assert!(removing(&pool).await);
    }

    #[sqlx::test]
    async fn a_plan_lists_the_boxes_and_changes_nothing(pool: PgPool) {
        let owner = user(&pool).await;
        let (login_id, login_box) = managed_box(&pool, owner, "ready").await;
        login(&pool, owner, "work", &login_box).await;
        fanout(&pool, owner, login_id, None).await;
        let fake = Fake::default();
        let boxes = plan(&pool, owner, &work()).await.unwrap();
        assert_eq!(boxes, [login_box]);
        assert_eq!(fake.called().len(), 0);
        assert_eq!(rows(&pool).await, 1);
        assert_eq!(fanout_rows(&pool).await, 1);
        assert!(!removing(&pool).await);
    }
}
