//! The `FleetMyBox` RPCs (ADR-0093): a signed-in User adds and reads their own Managed Box.
//!
//! The request names no user: the owner is the [`Caller`] behind the per-user API token. A
//! request with no `Caller`, or one carried by the shared client token, is refused with
//! [`NEEDS_USER_TOKEN`]. Each add re-reads the actor row under `FOR SHARE`, reserves a slot in
//! the per-User and global windows of [`MyBoxLimits`], calls [`BoxControl::create_for_user`]
//! and writes one `box_user_audit` row before the transaction commits, for a refusal as well
//! as for a success. One live box per User is guarded by the partial unique index
//! `managed_box_one_live_per_owner`. Every refusal carries a fixed message: no client value
//! reaches a status.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fleet_proto::v1::fleet_my_box_server::FleetMyBox;
use fleet_proto::v1::{AddMyBoxRequest, GetMyBoxRequest, MyBoxInfo};
use sqlx::{PgPool, Postgres, Transaction};
use tonic::{Request, Response, Status};

use super::FleetService;
use super::managed_boxes::{BOXES_OFF, STORE_FAILED, status_of};
use crate::auth::{Caller, Credential};
use crate::boxes::{BoxControl, BoxManagerError, OwnerId};
use crate::managed_box::{ManagedBox, ManagedBoxes};

/// `PERMISSION_DENIED` text when the token names no User who may own a box.
pub const NEEDS_USER_TOKEN: &str = crate::auth::MY_BOX_NEEDS_USER_TOKEN;

/// `RESOURCE_EXHAUSTED` text when the per-User or the global add window is full.
pub const ADD_RATE_LIMITED: &str = "too many box adds, try again later";

/// `NOT_FOUND` text when the caller has no live box.
pub const NO_BOX_YET: &str = "you have no managed box";

/// Adds one User may make in one window, by default.
pub const DEFAULT_ADDS_PER_USER: usize = 3;

/// Adds all Users together may make in one window, by default.
pub const DEFAULT_ADDS_GLOBAL: usize = 20;

/// The default window length.
pub const DEFAULT_ADD_WINDOW: Duration = Duration::from_secs(60 * 60);

const LOCK_USER: &str = "SELECT id FROM users WHERE id = $1 FOR SHARE";
const AUDIT: &str =
    "INSERT INTO box_user_audit (user_id, outcome, managed_box_id) VALUES ($1, $2, $3)";

/// The add rate limits of [`FleetService::with_my_box_limits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MyBoxLimits {
    /// Adds one User may make in one window.
    pub per_user: usize,
    /// Adds all Users together may make in one window.
    pub global: usize,
    /// The sliding window length.
    pub window: Duration,
}

impl Default for MyBoxLimits {
    fn default() -> Self {
        Self {
            per_user: DEFAULT_ADDS_PER_USER,
            global: DEFAULT_ADDS_GLOBAL,
            window: DEFAULT_ADD_WINDOW,
        }
    }
}

#[derive(Default)]
struct Windows {
    global: VecDeque<Instant>,
    per_user: HashMap<i64, VecDeque<Instant>>,
}

fn live(queue: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while queue
        .front()
        .is_some_and(|at| now.saturating_duration_since(*at) >= window)
    {
        queue.pop_front();
    }
}

fn remove_one(queue: &mut VecDeque<Instant>, at: Instant) {
    if let Some(index) = queue.iter().rposition(|entry| *entry == at) {
        queue.remove(index);
    }
}

struct AddLimiter {
    limits: MyBoxLimits,
    state: Mutex<Windows>,
}

impl AddLimiter {
    fn new(limits: MyBoxLimits) -> Self {
        Self {
            limits,
            state: Mutex::new(Windows::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Windows> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn reserve(&self, user: i64) -> Option<Instant> {
        let now = Instant::now();
        let window = self.limits.window;
        let mut state = self.lock();
        live(&mut state.global, now, window);
        state.per_user.retain(|_, queue| {
            live(queue, now, window);
            !queue.is_empty()
        });
        if state.global.len() >= self.limits.global
            || state.per_user.get(&user).map_or(0, VecDeque::len) >= self.limits.per_user
        {
            return None;
        }
        state.global.push_back(now);
        state.per_user.entry(user).or_default().push_back(now);
        drop(state);
        Some(now)
    }

    fn release(&self, user: i64, at: Instant) {
        let mut state = self.lock();
        remove_one(&mut state.global, at);
        if let Some(queue) = state.per_user.get_mut(&user) {
            remove_one(queue, at);
        }
    }
}

enum Refusal {
    RateLimited,
    Box(BoxManagerError),
}

impl Refusal {
    const fn outcome(&self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::Box(BoxManagerError::OwnerHasLiveBox) => "already_has_box",
            Self::Box(BoxManagerError::AtCapacity) => "no_free_slot",
            Self::Box(BoxManagerError::Busy) => "busy",
            Self::Box(_) => "failed",
        }
    }

    fn status(&self) -> Status {
        match self {
            Self::RateLimited => Status::resource_exhausted(ADD_RATE_LIMITED),
            Self::Box(err) => status_of(err),
        }
    }
}

const fn spends_budget(err: &BoxManagerError) -> bool {
    !matches!(
        err,
        BoxManagerError::Busy
            | BoxManagerError::AtCapacity
            | BoxManagerError::NoSuchOwner
            | BoxManagerError::OwnerHasLiveBox
    )
}

/// The self-service backend: the box control handle, the pool and the add windows.
#[derive(Clone)]
pub(super) struct MyBox {
    pool: PgPool,
    control: Arc<dyn BoxControl>,
    limiter: Arc<AddLimiter>,
}

impl fmt::Debug for MyBox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MyBox").finish_non_exhaustive()
    }
}

impl MyBox {
    pub(super) fn new(pool: PgPool, control: Arc<dyn BoxControl>) -> Self {
        Self {
            pool,
            control,
            limiter: Arc::new(AddLimiter::new(MyBoxLimits::default())),
        }
    }

    pub(super) fn with_limits(mut self, limits: MyBoxLimits) -> Self {
        self.limiter = Arc::new(AddLimiter::new(limits));
        self
    }

    async fn locked(&self, user: i64) -> Result<Transaction<'static, Postgres>, Status> {
        let failed = |_: sqlx::Error| Status::internal(STORE_FAILED);
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let found: Option<i64> = sqlx::query_scalar(LOCK_USER)
            .bind(user)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?;
        found
            .map(|_| tx)
            .ok_or_else(|| Status::permission_denied(NEEDS_USER_TOKEN))
    }

    async fn attempt(&self, user: i64, owner: OwnerId) -> Result<ManagedBox, Refusal> {
        let slot = self.limiter.reserve(user).ok_or(Refusal::RateLimited)?;
        match self.control.create_for_user(owner).await {
            Ok(row) => Ok(row),
            Err(err) => {
                if !spends_budget(&err) {
                    self.limiter.release(user, slot);
                }
                Err(Refusal::Box(err))
            }
        }
    }

    async fn add(&self, user: i64) -> Result<MyBoxInfo, Status> {
        let owner = OwnerId::new(user).map_err(|_| Status::permission_denied(NEEDS_USER_TOKEN))?;
        let mut tx = self.locked(user).await?;
        let result = self.attempt(user, owner).await;
        let (outcome, box_id) = match &result {
            Ok(row) => ("added", Some(row.id)),
            Err(refusal) => (refusal.outcome(), None),
        };
        sqlx::query(AUDIT)
            .bind(user)
            .bind(outcome)
            .bind(box_id)
            .execute(&mut *tx)
            .await
            .map_err(|_| Status::internal(STORE_FAILED))?;
        tx.commit()
            .await
            .map_err(|_| Status::internal(STORE_FAILED))?;
        match result {
            Ok(row) => Ok(info_of(&row)),
            Err(refusal) => Err(refusal.status()),
        }
    }

    async fn get(&self, user: i64) -> Result<MyBoxInfo, Status> {
        ManagedBoxes::new(self.pool.clone())
            .live_for_owner(user)
            .await
            .map_err(|_| Status::internal(STORE_FAILED))?
            .map(|row| info_of(&row))
            .ok_or_else(|| Status::not_found(NO_BOX_YET))
    }
}

fn info_of(row: &ManagedBox) -> MyBoxInfo {
    MyBoxInfo {
        name: row.name.as_str().to_owned(),
        state: row.state.as_str().to_owned(),
        created_at: row.created_at.clone(),
        ready_at: row.ready_at.clone(),
    }
}

fn user_of<T>(request: &Request<T>) -> Result<i64, Status> {
    let caller = request
        .extensions()
        .get::<Caller>()
        .filter(|_| {
            request.extensions().get::<Credential>() != Some(&Credential::SharedClientToken)
        })
        .ok_or_else(|| Status::permission_denied(NEEDS_USER_TOKEN))?;
    Ok(caller.user_id)
}

impl FleetService {
    fn my_box(&self) -> Result<&MyBox, Status> {
        self.my_box
            .as_ref()
            .ok_or_else(|| Status::failed_precondition(BOXES_OFF))
    }

    /// Sets the add limits of `AddMyBox`. Call it after [`FleetService::with_box_control`],
    /// which resets them to [`MyBoxLimits::default`]. Without box control it does nothing.
    #[must_use]
    pub fn with_my_box_limits(mut self, limits: MyBoxLimits) -> Self {
        self.my_box = self.my_box.take().map(|my_box| my_box.with_limits(limits));
        self
    }
}

#[tonic::async_trait]
impl FleetMyBox for FleetService {
    async fn add_my_box(
        &self,
        request: Request<AddMyBoxRequest>,
    ) -> Result<Response<MyBoxInfo>, Status> {
        let user = user_of(&request)?;
        self.my_box()?.add(user).await.map(Response::new)
    }

    async fn get_my_box(
        &self,
        request: Request<GetMyBoxRequest>,
    ) -> Result<Response<MyBoxInfo>, Status> {
        let user = user_of(&request)?;
        self.my_box()?.get(user).await.map(Response::new)
    }
}
