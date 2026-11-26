//! The `FleetMyBox` RPCs (ADR-0093): a signed-in User adds and reads their own Managed Box.
//!
//! The request names no user: the owner is the [`Caller`] behind the per-user API token. A
//! request with no `Caller`, or one carried by the shared client token, is refused with
//! [`NEEDS_USER_TOKEN`]. Each add re-reads the actor row under `FOR SHARE`, reserves a slot in
//! the per-User and global windows of [`MyBoxLimits`], calls [`BoxControl::create_for_user`]
//! and writes one `box_user_audit` row, for a refusal as well as for a success.
//!
//! Every add first spends one slot of the per-User attempt window, which no outcome refunds, so
//! a flood of refused adds stops at [`DEFAULT_ATTEMPTS_PER_USER`] and writes at most one
//! `rate_limited` audit row per User and window. A User who holds [`MAX_BOXES_PER_USER`] live boxes is refused before
//! any transaction or platform call. The actor check, the create and the audit write each use
//! their own short pool connection, and the whole attempt runs in a spawned task so a client
//! that drops its request cannot lose the audit row of a box that was created. The cap is
//! guarded by the trigger `managed_box_cap` of migration `0077` (ADR-0119). Every refusal
//! carries a fixed message: no client value reaches a status.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fleet_core::BoxName;
use fleet_proto::v1::fleet_my_box_server::FleetMyBox;
use fleet_proto::v1::{
    AddMyBoxRequest, GetMyBoxRequest, ListMyBoxesReply, ListMyBoxesRequest, MyBoxInfo,
};
use sqlx::PgPool;
use tonic::{Request, Response, Status};

use super::FleetService;
use super::managed_boxes::{BOXES_OFF, STORE_FAILED, status_of};
use crate::auth::{Caller, Credential};
use crate::boxes::{BoxControl, BoxManagerError, OwnerId};
use crate::managed_box::{LivePick, MAX_BOXES_PER_USER, ManagedBox, ManagedBoxes};

/// `PERMISSION_DENIED` text when the token names no User who may own a box.
pub const NEEDS_USER_TOKEN: &str = crate::auth::MY_BOX_NEEDS_USER_TOKEN;

/// `RESOURCE_EXHAUSTED` text when the per-User or the global add window is full.
pub const ADD_RATE_LIMITED: &str = "too many box adds, try again later";

/// `NOT_FOUND` text when the caller has no live box.
pub const NO_BOX_YET: &str = "you have no managed box";

/// `NOT_FOUND` text for a box name the caller has no live box of, whoever else holds it.
pub const NO_SUCH_MY_BOX: &str = "you have no managed box of that name";

/// `INVALID_ARGUMENT` text for a box name that is not a managed box name.
pub const MY_BOX_NAME_INVALID: &str = "box name is not valid";

/// Adds one User may make in one window, by default.
pub const DEFAULT_ADDS_PER_USER: usize = 3;

/// Adds all Users together may make in one window, by default.
pub const DEFAULT_ADDS_GLOBAL: usize = 20;

/// Add attempts one User may make in one window, by default. No outcome refunds an attempt.
pub const DEFAULT_ATTEMPTS_PER_USER: usize = 10;

/// The default window length.
pub const DEFAULT_ADD_WINDOW: Duration = Duration::from_hours(1);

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
    /// Add attempts one User may make in one window, whatever the outcome.
    pub attempts_per_user: usize,
    /// The sliding window length.
    pub window: Duration,
}

impl Default for MyBoxLimits {
    fn default() -> Self {
        Self {
            per_user: DEFAULT_ADDS_PER_USER,
            global: DEFAULT_ADDS_GLOBAL,
            attempts_per_user: DEFAULT_ATTEMPTS_PER_USER,
            window: DEFAULT_ADD_WINDOW,
        }
    }
}

#[derive(Default)]
struct Windows {
    global: VecDeque<Instant>,
    per_user: HashMap<i64, VecDeque<Instant>>,
    attempts: HashMap<i64, VecDeque<Instant>>,
    limited_audit: HashMap<i64, Instant>,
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

    fn prune(state: &mut Windows, now: Instant, window: Duration) {
        live(&mut state.global, now, window);
        for map in [&mut state.per_user, &mut state.attempts] {
            map.retain(|_, queue| {
                live(queue, now, window);
                !queue.is_empty()
            });
        }
        state
            .limited_audit
            .retain(|_, at| now.saturating_duration_since(*at) < window);
    }

    fn spend(state: &mut Windows, limits: MyBoxLimits, user: i64, now: Instant) -> bool {
        Self::prune(state, now, limits.window);
        let queue = state.attempts.entry(user).or_default();
        if queue.len() >= limits.attempts_per_user {
            return false;
        }
        queue.push_back(now);
        true
    }

    fn attempt(&self, user: i64) -> bool {
        Self::spend(&mut self.lock(), self.limits, user, Instant::now())
    }

    fn first_limited(&self, user: i64) -> bool {
        let now = Instant::now();
        let mut state = self.lock();
        Self::prune(&mut state, now, self.limits.window);
        state.limited_audit.insert(user, now).is_none()
    }

    fn reserve(&self, user: i64) -> Option<Instant> {
        let now = Instant::now();
        let window = self.limits.window;
        let mut state = self.lock();
        Self::prune(&mut state, now, window);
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
            Self::Box(BoxManagerError::NameTaken) => "name_taken",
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

    async fn require_user(&self, user: i64) -> Result<(), Status> {
        let failed = |_: sqlx::Error| Status::internal(STORE_FAILED);
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let found: Option<i64> = sqlx::query_scalar(LOCK_USER)
            .bind(user)
            .fetch_optional(&mut *tx)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        found
            .map(|_| ())
            .ok_or_else(|| Status::permission_denied(NEEDS_USER_TOKEN))
    }

    async fn record(
        &self,
        user: i64,
        outcome: &'static str,
        box_id: Option<i64>,
    ) -> Result<(), Status> {
        sqlx::query(AUDIT)
            .bind(user)
            .bind(outcome)
            .bind(box_id)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(|_| Status::internal(STORE_FAILED))
    }

    async fn refuse(&self, user: i64, refusal: Refusal) -> Status {
        let audited = !matches!(refusal, Refusal::RateLimited) || self.limiter.first_limited(user);
        if audited && let Err(status) = self.record(user, refusal.outcome(), None).await {
            return status;
        }
        refusal.status()
    }

    async fn create(
        &self,
        user: i64,
        owner: OwnerId,
        name: Option<BoxName>,
    ) -> Result<ManagedBox, Refusal> {
        let slot = self.limiter.reserve(user).ok_or(Refusal::RateLimited)?;
        match self.control.create_for_user(owner, name).await {
            Ok(row) => Ok(row),
            Err(err) => {
                if !spends_budget(&err) {
                    self.limiter.release(user, slot);
                }
                Err(Refusal::Box(err))
            }
        }
    }

    async fn attempt(
        &self,
        user: i64,
        owner: OwnerId,
        name: Option<BoxName>,
    ) -> Result<MyBoxInfo, Status> {
        if !self.limiter.attempt(user) {
            return Err(self.refuse(user, Refusal::RateLimited).await);
        }
        let live = ManagedBoxes::new(self.pool.clone())
            .live_for_owner(user)
            .await
            .map_err(|_| Status::internal(STORE_FAILED))?;
        if live.len() >= MAX_BOXES_PER_USER {
            let refusal = Refusal::Box(BoxManagerError::OwnerHasLiveBox);
            return Err(self.refuse(user, refusal).await);
        }
        self.require_user(user).await?;
        match self.create(user, owner, name).await {
            Ok(row) => {
                self.record(user, "added", Some(row.id)).await?;
                Ok(info_of(&row, false))
            }
            Err(refusal) => Err(self.refuse(user, refusal).await),
        }
    }

    async fn add(&self, user: i64, name: Option<BoxName>) -> Result<MyBoxInfo, Status> {
        let owner = OwnerId::new(user).map_err(|_| Status::permission_denied(NEEDS_USER_TOKEN))?;
        let this = self.clone();
        tokio::spawn(async move { this.attempt(user, owner, name).await })
            .await
            .map_err(|_| Status::internal(STORE_FAILED))?
    }

    async fn get(&self, user: i64, name: Option<&str>) -> Result<MyBoxInfo, Status> {
        let picked = ManagedBoxes::new(self.pool.clone())
            .pick_live(user, name)
            .await
            .map_err(|_| Status::internal(STORE_FAILED))?;
        match picked {
            LivePick::One(row) => Ok(info_of(&row, self.control.image_pending(row.id))),
            LivePick::NoBox => Err(Status::not_found(NO_BOX_YET)),
            LivePick::Unknown => Err(Status::not_found(NO_SUCH_MY_BOX)),
            LivePick::Several(names) => Err(Status::invalid_argument(
                fleet_core::box_name_required_text(names.iter().map(String::as_str)),
            )),
        }
    }

    async fn list(&self, user: i64) -> Result<Vec<MyBoxInfo>, Status> {
        let rows = ManagedBoxes::new(self.pool.clone())
            .live_for_owner(user)
            .await
            .map_err(|_| Status::internal(STORE_FAILED))?;
        Ok(rows
            .iter()
            .map(|row| info_of(row, self.control.image_pending(row.id)))
            .collect())
    }
}

fn info_of(row: &ManagedBox, image_pending: bool) -> MyBoxInfo {
    MyBoxInfo {
        name: row.name.as_str().to_owned(),
        state: row.state.as_str().to_owned(),
        created_at: row.created_at.clone(),
        ready_at: row.ready_at.clone(),
        image_pending,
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
        let name = request
            .get_ref()
            .name
            .as_deref()
            .map(|raw| {
                BoxName::custom(raw)
                    .map_err(|_| Status::invalid_argument(fleet_core::BAD_CUSTOM_NAME_TEXT))
            })
            .transpose()?;
        self.my_box()?.add(user, name).await.map(Response::new)
    }

    async fn get_my_box(
        &self,
        request: Request<GetMyBoxRequest>,
    ) -> Result<Response<MyBoxInfo>, Status> {
        let user = user_of(&request)?;
        let name = request
            .get_ref()
            .name
            .as_deref()
            .map(|raw| {
                BoxName::new(raw)
                    .ok()
                    .filter(BoxName::is_managed)
                    .ok_or_else(|| Status::invalid_argument(MY_BOX_NAME_INVALID))
            })
            .transpose()?;
        self.my_box()?
            .get(user, name.as_ref().map(BoxName::as_str))
            .await
            .map(Response::new)
    }

    async fn list_my_boxes(
        &self,
        request: Request<ListMyBoxesRequest>,
    ) -> Result<Response<ListMyBoxesReply>, Status> {
        let user = user_of(&request)?;
        let boxes = self.my_box()?.list(user).await?;
        Ok(Response::new(ListMyBoxesReply { boxes }))
    }
}
