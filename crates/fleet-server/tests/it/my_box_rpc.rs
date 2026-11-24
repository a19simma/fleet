//! The self-service `FleetMyBox` RPCs (ADR-0093) over `FakePlatform`: the handlers called
//! directly with a signed-in caller, and a real tonic server for the token boundary. The tests
//! need a Postgres superuser URL in `DATABASE_URL` and live in their own binary because one
//! binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, Semaphore};

use fleet_proto::v1::AddMyBoxRequest;
use fleet_proto::v1::fleet_my_box_client::FleetMyBoxClient;
use fleet_proto::v1::fleet_my_box_server::FleetMyBox;
use fleet_proto::v1::{GetMyBoxRequest, ListMyBoxesRequest};
use fleet_server::auth::{BearerAuth, Caller, Credential, MY_BOX_NEEDS_USER_TOKEN, OUT_OF_SCOPE};
use fleet_server::boxes::platform::fake::Op;
use fleet_server::boxes::{
    BoxControl, BoxManager, BoxPlatform, BoxSpec, BoxesConfig, BoxesSettings, CreatedPod,
    FakePlatform, ManagedBoxName, OwnerId, PlatformError, PodList, PvcState, VolumeKind,
};
use fleet_server::config::Token;
use fleet_server::cred::admin::{AdminCommand, run};
use fleet_server::cred::users::Users;
use fleet_server::service::{
    ADD_RATE_LIMITED, BOXES_OFF, DEFAULT_ATTEMPTS_PER_USER, FleetService, MyBoxLimits,
    NO_FREE_SLOT, NO_SUCH_MY_BOX, OWNER_HAS_BOX, router_with_boxes,
};
use fleet_server::store::Store;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tonic::metadata::MetadataValue;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request};

const BOX: &str = "box-token-0123456789abcdef0123456789";
const CLIENT: &str = "client-token-0123456789abcdef012345";
const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Shared(Arc<FakePlatform>);

impl BoxPlatform for Shared {
    fn ensure_home_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.ensure_home_pvc(spec)
    }

    fn create_pod(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<CreatedPod, PlatformError>> + Send {
        self.0.create_pod(spec)
    }

    fn delete_pod(
        &self,
        name: &ManagedBoxName,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.delete_pod(name)
    }

    fn delete_home_pvc(
        &self,
        owner: OwnerId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.delete_home_pvc(owner)
    }

    fn list_pods(&self) -> impl Future<Output = Result<PodList, PlatformError>> + Send {
        self.0.list_pods()
    }

    fn ensure_scratch_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.ensure_scratch_pvc(spec)
    }

    fn delete_scratch_pvc(
        &self,
        owner: OwnerId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.0.delete_scratch_pvc(owner)
    }

    fn get_pvc_state(
        &self,
        owner: OwnerId,
        kind: VolumeKind,
    ) -> impl Future<Output = Result<PvcState, PlatformError>> + Send {
        self.0.get_pvc_state(owner, kind)
    }
}

struct Rig {
    store: Store,
    users: Users,
    pool: PgPool,
    fake: Arc<FakePlatform>,
    control: Option<Arc<dyn BoxControl>>,
}

fn config() -> BoxesConfig {
    BoxesConfig::new(BoxesSettings::defaults(format!(
        "registry.example.org/fleet/box@sha256:{HEX}"
    )))
    .unwrap()
}

async fn rig(pool: PgPool, slots: usize, boxes_on: bool) -> Rig {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let fake = Arc::new(FakePlatform::new());
    let control: Option<Arc<dyn BoxControl>> = boxes_on.then(|| -> Arc<dyn BoxControl> {
        Arc::new(
            BoxManager::new(pool.clone(), Shared(Arc::clone(&fake)), config()).with_slots(slots),
        )
    });
    Rig {
        users: Users::new(pool.clone()),
        store,
        pool,
        fake,
        control,
    }
}

fn service(rig: &Rig, limits: MyBoxLimits) -> FleetService {
    FleetService::new(rig.store.clone())
        .with_box_control(rig.control.clone())
        .with_my_box_limits(limits)
}

fn limits(per_user: usize, global: usize) -> MyBoxLimits {
    MyBoxLimits {
        per_user,
        global,
        attempts_per_user: DEFAULT_ATTEMPTS_PER_USER,
        window: Duration::from_secs(3600),
    }
}

struct Gated {
    inner: Arc<FakePlatform>,
    entered: Arc<Notify>,
    gate: Arc<Semaphore>,
}

impl BoxPlatform for Gated {
    fn ensure_home_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.inner.ensure_home_pvc(spec)
    }

    async fn create_pod(&self, spec: &BoxSpec) -> Result<CreatedPod, PlatformError> {
        self.entered.notify_one();
        let permit = self.gate.acquire().await;
        drop(permit);
        self.inner.create_pod(spec).await
    }

    fn delete_pod(
        &self,
        name: &ManagedBoxName,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.inner.delete_pod(name)
    }

    fn delete_home_pvc(
        &self,
        owner: OwnerId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.inner.delete_home_pvc(owner)
    }

    fn list_pods(&self) -> impl Future<Output = Result<PodList, PlatformError>> + Send {
        self.inner.list_pods()
    }

    fn ensure_scratch_pvc(
        &self,
        spec: &BoxSpec,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.inner.ensure_scratch_pvc(spec)
    }

    fn delete_scratch_pvc(
        &self,
        owner: OwnerId,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send {
        self.inner.delete_scratch_pvc(owner)
    }

    fn get_pvc_state(
        &self,
        owner: OwnerId,
        kind: VolumeKind,
    ) -> impl Future<Output = Result<PvcState, PlatformError>> + Send {
        self.inner.get_pvc_state(owner, kind)
    }
}

fn as_user<T>(message: T, user: i64) -> Request<T> {
    let mut request = Request::new(message);
    request.extensions_mut().insert(Caller {
        user_id: user,
        is_admin: false,
    });
    request
        .extensions_mut()
        .insert(Credential::ApiToken { token_id: 1 });
    request
}

async fn make_user(rig: &Rig, name: &str) -> i64 {
    run(&rig.pool, &AdminCommand::CreateUser(name.into()), "op")
        .await
        .unwrap()
        .user_id
}

async fn add_n(svc: &FleetService, user: i64, count: usize) {
    for _ in 0..count {
        svc.add_my_box(as_user(AddMyBoxRequest::default(), user))
            .await
            .unwrap();
    }
}

async fn box_rows(rig: &Rig) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM managed_box")
        .fetch_one(&rig.pool)
        .await
        .unwrap()
}

async fn audit(rig: &Rig) -> Vec<(i64, String, Option<i64>)> {
    sqlx::query_as("SELECT user_id, outcome, managed_box_id FROM box_user_audit ORDER BY id")
        .fetch_all(&rig.pool)
        .await
        .unwrap()
}

#[sqlx::test(migrations = false)]
async fn add_creates_the_callers_box_and_audits_it(pool: PgPool) {
    let rig = rig(pool, 10, true).await;
    let alice = make_user(&rig, "alice").await;
    let svc = service(&rig, MyBoxLimits::default());

    let made = svc
        .add_my_box(as_user(AddMyBoxRequest::default(), alice))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(made.state, "starting");
    let tail = made.name.strip_prefix("sbx-").unwrap();
    assert!(
        tail.len() == 6
            && tail
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{}",
        made.name
    );
    assert_eq!(rig.fake.pod_names(), vec![made.name.clone()]);

    let owner: i64 = sqlx::query_scalar("SELECT owner_user_id FROM managed_box WHERE name = $1")
        .bind(&made.name)
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    assert_eq!(owner, alice);

    let got = svc
        .get_my_box(as_user(GetMyBoxRequest::default(), alice))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(got, made);

    let rows = audit(&rig).await;
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].0, rows[0].1.as_str()), (alice, "added"));
    let box_id: i64 = sqlx::query_scalar("SELECT id FROM managed_box WHERE name = $1")
        .bind(&made.name)
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    assert_eq!(rows[0].2, Some(box_id));
}

#[sqlx::test(migrations = false)]
async fn a_user_adds_boxes_up_to_the_cap_and_the_next_is_refused_with_fixed_text(pool: PgPool) {
    let rig = rig(pool, 10, true).await;
    let alice = make_user(&rig, "alice").await;
    let svc = service(&rig, MyBoxLimits::default());
    add_n(&svc, alice, 3).await;
    let calls = rig.fake.calls().len();

    let err = svc
        .add_my_box(as_user(AddMyBoxRequest::default(), alice))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::AlreadyExists);
    assert_eq!(err.message(), OWNER_HAS_BOX);
    assert_eq!(box_rows(&rig).await, 3);
    assert_eq!(rig.fake.pod_names().len(), 3);
    assert_eq!(rig.fake.calls().len(), calls);
    let outcomes: Vec<String> = audit(&rig).await.into_iter().map(|row| row.1).collect();
    assert_eq!(outcomes, ["added", "added", "added", "already_has_box"]);
}

#[sqlx::test(migrations = false)]
async fn several_boxes_need_a_name_to_read_one_and_list_returns_all_of_them(pool: PgPool) {
    let rig = rig(pool, 10, true).await;
    let alice = make_user(&rig, "alice").await;
    let bob = make_user(&rig, "bob").await;
    let svc = service(&rig, MyBoxLimits::default());
    add_n(&svc, alice, 2).await;
    svc.add_my_box(as_user(AddMyBoxRequest::default(), bob))
        .await
        .unwrap();

    let listed = svc
        .list_my_boxes(as_user(ListMyBoxesRequest::default(), alice))
        .await
        .unwrap()
        .into_inner()
        .boxes;
    assert_eq!(listed.len(), 2);

    let ambiguous = svc
        .get_my_box(as_user(GetMyBoxRequest::default(), alice))
        .await
        .unwrap_err();
    assert_eq!(ambiguous.code(), Code::InvalidArgument);
    assert_eq!(
        ambiguous.message(),
        fleet_core::box_name_required_text(listed.iter().map(|info| info.name.as_str()))
    );

    let named = svc
        .get_my_box(as_user(
            GetMyBoxRequest {
                name: Some(listed[1].name.clone()),
            },
            alice,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(named, listed[1]);

    let bobs = svc
        .list_my_boxes(as_user(ListMyBoxesRequest::default(), bob))
        .await
        .unwrap()
        .into_inner()
        .boxes;
    let foreign = svc
        .get_my_box(as_user(
            GetMyBoxRequest {
                name: Some(bobs[0].name.clone()),
            },
            alice,
        ))
        .await
        .unwrap_err();
    assert_eq!(foreign.code(), Code::NotFound);
    assert_eq!(foreign.message(), NO_SUCH_MY_BOX);
}

#[sqlx::test(migrations = false)]
async fn a_full_node_refuses_the_add_with_the_slot_text(pool: PgPool) {
    let rig = rig(pool, 1, true).await;
    let alice = make_user(&rig, "alice").await;
    let bob = make_user(&rig, "bob").await;
    let svc = service(&rig, MyBoxLimits::default());
    svc.add_my_box(as_user(AddMyBoxRequest::default(), alice))
        .await
        .unwrap();
    let calls = rig.fake.calls().len();

    let err = svc
        .add_my_box(as_user(AddMyBoxRequest::default(), bob))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert_eq!(err.message(), NO_FREE_SLOT);
    assert_eq!(box_rows(&rig).await, 1);
    assert_eq!(rig.fake.pod_names().len(), 1);
    assert_eq!(rig.fake.calls()[calls..], [Op::ListPods]);
    let last = audit(&rig).await.pop().unwrap();
    assert_eq!(
        (last.0, last.1.as_str(), last.2),
        (bob, "no_free_slot", None)
    );
}

#[sqlx::test(migrations = false)]
async fn an_owner_at_the_cap_on_a_full_node_is_told_of_the_cap(pool: PgPool) {
    let rig = rig(pool, 3, true).await;
    let alice = make_user(&rig, "alice").await;
    let svc = service(&rig, MyBoxLimits::default());
    add_n(&svc, alice, 3).await;
    let calls = rig.fake.calls().len();

    let err = svc
        .add_my_box(as_user(AddMyBoxRequest::default(), alice))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::AlreadyExists);
    assert_eq!(err.message(), OWNER_HAS_BOX);
    assert_eq!(box_rows(&rig).await, 3);
    assert_eq!(rig.fake.calls().len(), calls);
    let last = audit(&rig).await.pop().unwrap();
    assert_eq!(
        (last.0, last.1.as_str(), last.2),
        (alice, "already_has_box", None)
    );
}

#[sqlx::test(migrations = false)]
async fn the_per_user_and_the_global_window_refuse_with_their_own_text(pool: PgPool) {
    let rig = rig(pool, 10, true).await;
    let alice = make_user(&rig, "alice").await;
    let bob = make_user(&rig, "bob").await;
    let carol = make_user(&rig, "carol").await;
    let svc = service(&rig, limits(1, 2));
    svc.add_my_box(as_user(AddMyBoxRequest::default(), alice))
        .await
        .unwrap();
    sqlx::query("UPDATE managed_box SET state = 'gone'")
        .execute(&rig.pool)
        .await
        .unwrap();
    let calls = rig.fake.calls().len();

    let again = svc
        .add_my_box(as_user(AddMyBoxRequest::default(), alice))
        .await
        .unwrap_err();
    assert_eq!(again.code(), Code::ResourceExhausted);
    assert_eq!(again.message(), ADD_RATE_LIMITED);
    assert_ne!(again.message(), NO_FREE_SLOT);
    assert_eq!(box_rows(&rig).await, 1);
    assert_eq!(rig.fake.calls().len(), calls);

    svc.add_my_box(as_user(AddMyBoxRequest::default(), bob))
        .await
        .unwrap();
    let calls = rig.fake.calls().len();
    let over = svc
        .add_my_box(as_user(AddMyBoxRequest::default(), carol))
        .await
        .unwrap_err();
    assert_eq!(over.code(), Code::ResourceExhausted);
    assert_eq!(over.message(), ADD_RATE_LIMITED);
    assert_eq!(box_rows(&rig).await, 2);
    assert_eq!(rig.fake.calls().len(), calls);
    let last = audit(&rig).await.pop().unwrap();
    assert_eq!(
        (last.0, last.1.as_str(), last.2),
        (carol, "rate_limited", None)
    );
}

#[sqlx::test(migrations = false)]
async fn boxes_off_refuses_the_add_and_touches_nothing(pool: PgPool) {
    let rig = rig(pool, 10, false).await;
    let alice = make_user(&rig, "alice").await;
    let svc = service(&rig, MyBoxLimits::default());

    let add = svc
        .add_my_box(as_user(AddMyBoxRequest::default(), alice))
        .await
        .unwrap_err();
    let get = svc
        .get_my_box(as_user(GetMyBoxRequest::default(), alice))
        .await
        .unwrap_err();
    for err in [add, get] {
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert_eq!(err.message(), BOXES_OFF);
    }
    assert_eq!(box_rows(&rig).await, 0);
    assert_eq!(rig.fake.calls().len(), 0);
    assert_eq!(audit(&rig).await.len(), 0);
}

#[sqlx::test(migrations = false)]
async fn only_a_per_user_token_adds_and_the_owner_is_the_token_user(pool: PgPool) {
    let rig = rig(pool, 10, true).await;
    let alice = make_user(&rig, "alice").await;
    let bob = make_user(&rig, "bob").await;
    let token = rig.users.create_api_token(alice, "t").await.unwrap();
    let token = String::from_utf8(token.token.expose().to_vec()).unwrap();
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    )
    .with_users(rig.users.clone());
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(
        router_with_boxes(&rig.store, &auth, None, None, rig.control.clone())
            .serve_with_incoming(incoming),
    );
    let mut client: FleetMyBoxClient<Channel> = FleetMyBoxClient::new(
        Endpoint::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect_lazy(),
    );
    let bearer = |token: &str| {
        let mut request = Request::new(AddMyBoxRequest::default());
        request.metadata_mut().insert(
            "authorization",
            MetadataValue::try_from(format!("Bearer {token}")).unwrap(),
        );
        request
    };

    let shared = client.add_my_box(bearer(CLIENT)).await.unwrap_err();
    assert_eq!(shared.code(), Code::PermissionDenied);
    assert_eq!(shared.message(), MY_BOX_NEEDS_USER_TOKEN);
    let static_box = client.add_my_box(bearer(BOX)).await.unwrap_err();
    assert_eq!(static_box.code(), Code::PermissionDenied);
    assert_eq!(static_box.message(), OUT_OF_SCOPE);

    let svc = service(&rig, MyBoxLimits::default());
    let anonymous = svc
        .add_my_box(Request::new(AddMyBoxRequest::default()))
        .await
        .unwrap_err();
    let mut forged = Request::new(AddMyBoxRequest::default());
    forged.extensions_mut().insert(Caller {
        user_id: bob,
        is_admin: true,
    });
    forged
        .extensions_mut()
        .insert(Credential::SharedClientToken);
    let forged = svc.add_my_box(forged).await.unwrap_err();
    for err in [anonymous, forged] {
        assert_eq!(err.code(), Code::PermissionDenied);
        assert_eq!(err.message(), MY_BOX_NEEDS_USER_TOKEN);
    }
    assert_eq!(box_rows(&rig).await, 0);
    assert_eq!(rig.fake.calls().len(), 0);
    assert_eq!(audit(&rig).await.len(), 0);

    let made = client
        .add_my_box(bearer(&token))
        .await
        .unwrap()
        .into_inner();
    let owner: i64 = sqlx::query_scalar("SELECT owner_user_id FROM managed_box WHERE name = $1")
        .bind(&made.name)
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    assert_eq!(owner, alice);
    assert_eq!(box_rows(&rig).await, 1);
}

#[sqlx::test(migrations = false)]
async fn refused_adds_spend_the_attempt_window_and_audit_one_rate_limited_row(pool: PgPool) {
    let rig = rig(pool, 10, true).await;
    let alice = make_user(&rig, "alice").await;
    let svc = service(
        &rig,
        MyBoxLimits {
            attempts_per_user: 5,
            ..MyBoxLimits::default()
        },
    );
    add_n(&svc, alice, 3).await;
    let calls = rig.fake.calls().len();

    let mut codes = Vec::new();
    for _ in 0..5 {
        let err = svc
            .add_my_box(as_user(AddMyBoxRequest::default(), alice))
            .await
            .unwrap_err();
        codes.push((err.code(), err.message().to_owned()));
    }
    let taken = (Code::AlreadyExists, OWNER_HAS_BOX.to_owned());
    let limited = (Code::ResourceExhausted, ADD_RATE_LIMITED.to_owned());
    assert_eq!(
        codes,
        [
            taken.clone(),
            taken,
            limited.clone(),
            limited.clone(),
            limited
        ]
    );
    assert_eq!(rig.fake.calls().len(), calls);
    let outcomes: Vec<String> = audit(&rig).await.into_iter().map(|row| row.1).collect();
    assert_eq!(
        outcomes,
        [
            "added",
            "added",
            "added",
            "already_has_box",
            "already_has_box",
            "rate_limited"
        ]
    );
}

#[sqlx::test(migrations = false)]
async fn an_add_needs_at_most_two_pool_connections(pool: PgPool) {
    let seed = rig(pool.clone(), 10, true).await;
    let alice = make_user(&seed, "alice").await;
    let small = PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_secs(2))
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let rig = rig(small, 10, true).await;
    let svc = service(&rig, MyBoxLimits::default());

    let made = svc
        .add_my_box(as_user(AddMyBoxRequest::default(), alice))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(made.state, "starting");
    assert_eq!(audit(&rig).await.len(), 1);
}

#[sqlx::test(migrations = false)]
async fn a_dropped_add_still_writes_its_audit_row(pool: PgPool) {
    let mut rig = rig(pool, 10, true).await;
    let alice = make_user(&rig, "alice").await;
    let entered = Arc::new(Notify::new());
    let gate = Arc::new(Semaphore::new(0));
    let control: Arc<dyn BoxControl> = Arc::new(
        BoxManager::new(
            rig.pool.clone(),
            Gated {
                inner: Arc::clone(&rig.fake),
                entered: Arc::clone(&entered),
                gate: Arc::clone(&gate),
            },
            config(),
        )
        .with_slots(10),
    );
    rig.control = Some(control);
    let svc = service(&rig, MyBoxLimits::default());
    let call = tokio::spawn({
        let svc = svc.clone();
        async move {
            svc.add_my_box(as_user(AddMyBoxRequest::default(), alice))
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    gate.add_permits(1);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while audit(&rig).await.is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(box_rows(&rig).await, 1);
    let rows = audit(&rig).await;
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].0, rows[0].1.as_str()), (alice, "added"));
}

fn named(name: &str) -> AddMyBoxRequest {
    AddMyBoxRequest {
        name: Some(name.to_owned()),
    }
}

#[sqlx::test(migrations = false)]
async fn a_chosen_name_becomes_the_box_and_pod_name(pool: PgPool) {
    let rig = rig(pool, 10, true).await;
    let alice = make_user(&rig, "alice").await;
    let svc = service(&rig, MyBoxLimits::default());

    let made = svc
        .add_my_box(as_user(named("scratch-dev"), alice))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(made.name, "scratch-dev");
    assert_eq!(rig.fake.pod_names(), vec!["scratch-dev".to_owned()]);
}

#[sqlx::test(migrations = false)]
async fn an_invalid_chosen_name_is_refused_with_fixed_text_and_creates_nothing(pool: PgPool) {
    let rig = rig(pool, 10, true).await;
    let alice = make_user(&rig, "alice").await;
    let svc = service(&rig, MyBoxLimits::default());
    let long = "a".repeat(25);

    for bad in [
        "",
        "Dev",
        "dev_1",
        "-dev",
        "dev-",
        concat!("box-", "1"),
        "sbx-0a1b2c",
        "own-1",
        "dev\n",
        "dev.pod",
        &long,
    ] {
        let err = svc
            .add_my_box(as_user(named(bad), alice))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument, "{bad:?}");
        assert_eq!(err.message(), fleet_core::BAD_CUSTOM_NAME_TEXT, "{bad:?}");
    }
    assert_eq!(box_rows(&rig).await, 0);
    assert_eq!(rig.fake.pod_names().len(), 0);
}

#[sqlx::test(migrations = false)]
async fn a_taken_chosen_name_is_refused_with_fixed_text_and_audited(pool: PgPool) {
    let rig = rig(pool, 10, true).await;
    let alice = make_user(&rig, "alice").await;
    let bob = make_user(&rig, "bob").await;
    let svc = service(&rig, MyBoxLimits::default());
    svc.add_my_box(as_user(named("shared"), alice))
        .await
        .unwrap();

    let err = svc
        .add_my_box(as_user(named("shared"), bob))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::AlreadyExists);
    assert_eq!(err.message(), fleet_core::NAME_TAKEN_TEXT);
    assert_eq!(box_rows(&rig).await, 1);
    assert_eq!(rig.fake.pod_names(), vec!["shared".to_owned()]);
    let rows = audit(&rig).await;
    assert_eq!(
        rows.last().map(|r| (r.0, r.1.as_str())),
        Some((bob, "name_taken"))
    );
}
