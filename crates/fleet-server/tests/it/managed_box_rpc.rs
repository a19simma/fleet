//! The `FleetManagedBoxes` admin RPCs over a real tonic server backed by `FakePlatform`, and the
//! handlers called directly with a stale admin caller. The tests need a Postgres superuser URL in
//! `DATABASE_URL` and live in their own binary because each one binds a socket.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;
use std::sync::Arc;

use fleet_proto::v1::fleet_managed_boxes_client::FleetManagedBoxesClient;
use fleet_proto::v1::fleet_managed_boxes_server::FleetManagedBoxes;
use fleet_proto::v1::{CreateManagedBoxRequest, DeleteManagedBoxRequest, ListManagedBoxesRequest};
use fleet_server::auth::{ADMIN_REQUIRED, BearerAuth, Caller};
use fleet_server::boxes::platform::fake::Op;
use fleet_server::boxes::{
    BoxControl, BoxManager, BoxPlatform, BoxSpec, BoxesConfig, BoxesSettings, CreatedPod,
    FakePlatform, ManagedBoxName, OwnerId, PlatformError, PodList, PvcState, VolumeKind,
};
use fleet_server::config::Token;
use fleet_server::cred::admin::{AdminCommand, run};
use fleet_server::cred::users::Users;
use fleet_server::service::{BOXES_OFF, FleetService, router_with_boxes};
use fleet_server::store::Store;
use sqlx::PgPool;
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
    addr: SocketAddr,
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

async fn start(pool: PgPool, slots: usize, boxes_on: bool) -> Rig {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let users = Users::new(pool.clone());
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    )
    .with_users(users.clone());
    let fake = Arc::new(FakePlatform::new());
    let control: Option<Arc<dyn BoxControl>> = boxes_on.then(|| -> Arc<dyn BoxControl> {
        Arc::new(
            BoxManager::new(pool.clone(), Shared(Arc::clone(&fake)), config()).with_slots(slots),
        )
    });
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(
        router_with_boxes(&store, &auth, None, None, control.clone()).serve_with_incoming(incoming),
    );
    Rig {
        addr,
        users,
        pool,
        fake,
        control,
    }
}

fn client(rig: &Rig) -> FleetManagedBoxesClient<Channel> {
    FleetManagedBoxesClient::new(
        Endpoint::from_shared(format!("http://{}", rig.addr))
            .unwrap()
            .connect_lazy(),
    )
}

fn bearer<T>(message: T, token: &str) -> Request<T> {
    let mut request = Request::new(message);
    request.metadata_mut().insert(
        "authorization",
        MetadataValue::try_from(format!("Bearer {token}")).unwrap(),
    );
    request
}

async fn make_user(rig: &Rig, name: &str, admin: bool) -> (u64, String) {
    let id = run(&rig.pool, &AdminCommand::CreateUser(name.into()), "op")
        .await
        .unwrap()
        .user_id;
    if admin {
        rig.users.set_admin(id, true).await.unwrap();
    }
    let token = rig.users.create_api_token(id, "t").await.unwrap();
    (
        u64::try_from(id).unwrap(),
        String::from_utf8(token.token.expose().to_vec()).unwrap(),
    )
}

fn create(user_id: u64) -> CreateManagedBoxRequest {
    CreateManagedBoxRequest { user_id }
}

fn delete(id: u64) -> DeleteManagedBoxRequest {
    DeleteManagedBoxRequest { id }
}

async fn box_rows(rig: &Rig) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM managed_box")
        .fetch_one(&rig.pool)
        .await
        .unwrap()
}

async fn audit_rows(rig: &Rig) -> Vec<(String, i64, String, String)> {
    sqlx::query_as(
        "SELECT action, user_id, username, operator FROM admin_audit \
         WHERE action LIKE 'box_%' ORDER BY id",
    )
    .fetch_all(&rig.pool)
    .await
    .unwrap()
}

#[sqlx::test(migrations = false)]
async fn create_list_delete_cycle_audits_each_write(pool: PgPool) {
    let rig = start(pool, 10, true).await;
    let (root, token) = make_user(&rig, "root", true).await;
    let (alice, _) = make_user(&rig, "alice", false).await;
    let mut boxes = client(&rig);

    let made = boxes
        .create_managed_box(bearer(create(alice), &token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(made.owner_user_id, alice);
    assert_eq!(made.state, "starting");
    assert!(
        made.name.len() == 10 && made.name.starts_with("sbx-"),
        "{}",
        made.name
    );
    assert_eq!(rig.fake.pod_names(), vec![made.name.clone()]);

    let listed = boxes
        .list_managed_boxes(bearer(ListManagedBoxesRequest {}, &token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.boxes, vec![made.clone()]);

    let gone = boxes
        .delete_managed_box(bearer(delete(made.id), &token))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(gone.state, "gone");
    assert_eq!(gone.retire_reason.as_deref(), Some("deleted"));
    assert_eq!(rig.fake.pod_names().len(), 0);
    assert!(
        rig.fake
            .has_home_pvc(OwnerId::new(i64::try_from(alice).unwrap()).unwrap())
    );

    let operator = format!("user:{root}");
    let alice_id = i64::try_from(alice).unwrap();
    assert_eq!(
        audit_rows(&rig).await,
        vec![
            (
                "box_create".into(),
                alice_id,
                "alice".into(),
                operator.clone()
            ),
            ("box_delete".into(), alice_id, "alice".into(), operator),
        ]
    );
}

#[sqlx::test(migrations = false)]
async fn a_failed_audit_write_does_not_leave_a_created_box_behind(pool: PgPool) {
    let rig = start(pool, 10, true).await;
    let (_, token) = make_user(&rig, "root", true).await;
    let (alice, _) = make_user(&rig, "alice", false).await;
    sqlx::query(
        "CREATE FUNCTION block_audit() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'blocked'; END $$",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER block_audit BEFORE INSERT ON admin_audit FOR EACH ROW \
         WHEN (NEW.action = 'box_create') EXECUTE FUNCTION block_audit()",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    let err = client(&rig)
        .create_managed_box(bearer(create(alice), &token))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Internal);
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM managed_box WHERE state NOT IN ('gone', 'failed_start', 'lost')",
    )
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!(live, 0);
    assert_eq!(rig.fake.pod_names().len(), 0);
}

#[sqlx::test(migrations = false)]
async fn a_failed_delete_audit_write_still_answers_ok_so_a_retry_is_not_needed(pool: PgPool) {
    let rig = start(pool, 10, true).await;
    let (_, token) = make_user(&rig, "root", true).await;
    let (alice, _) = make_user(&rig, "alice", false).await;
    let made = client(&rig)
        .create_managed_box(bearer(create(alice), &token))
        .await
        .unwrap()
        .into_inner();
    sqlx::query(
        "CREATE FUNCTION block_audit() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'blocked'; END $$",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER block_audit BEFORE INSERT ON admin_audit FOR EACH ROW \
         WHEN (NEW.action = 'box_delete') EXECUTE FUNCTION block_audit()",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    let deleted = client(&rig)
        .delete_managed_box(bearer(delete(made.id), &token))
        .await;
    assert!(deleted.is_ok(), "{deleted:?}");
    assert_eq!(rig.fake.pod_names().len(), 0);
}

#[sqlx::test(migrations = false)]
async fn only_an_admin_user_token_passes(pool: PgPool) {
    let rig = start(pool, 10, true).await;
    let (_, plain) = make_user(&rig, "plain", false).await;
    let (alice, _) = make_user(&rig, "alice", false).await;
    let mut boxes = client(&rig);
    for token in [plain.as_str(), CLIENT, BOX] {
        let denied = [
            boxes
                .create_managed_box(bearer(create(alice), token))
                .await
                .unwrap_err(),
            boxes
                .delete_managed_box(bearer(delete(1), token))
                .await
                .unwrap_err(),
            boxes
                .list_managed_boxes(bearer(ListManagedBoxesRequest {}, token))
                .await
                .unwrap_err(),
        ];
        for err in denied {
            assert_eq!(err.code(), Code::PermissionDenied);
            assert_eq!(err.message(), ADMIN_REQUIRED);
        }
    }
    assert_eq!(box_rows(&rig).await, 0);
    assert_eq!(rig.fake.calls().len(), 0);
    assert_eq!(audit_rows(&rig).await.len(), 0);
}

#[sqlx::test(migrations = false)]
async fn boxes_off_answers_failed_precondition_after_the_admin_check(pool: PgPool) {
    let rig = start(pool, 10, false).await;
    assert!(rig.control.is_none());
    let (_, admin) = make_user(&rig, "root", true).await;
    let (_, plain) = make_user(&rig, "plain", false).await;
    let mut boxes = client(&rig);
    let off = [
        boxes
            .create_managed_box(bearer(create(1), &admin))
            .await
            .unwrap_err(),
        boxes
            .delete_managed_box(bearer(delete(1), &admin))
            .await
            .unwrap_err(),
        boxes
            .list_managed_boxes(bearer(ListManagedBoxesRequest {}, &admin))
            .await
            .unwrap_err(),
    ];
    for err in off {
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert_eq!(err.message(), BOXES_OFF);
    }
    let err = boxes
        .list_managed_boxes(bearer(ListManagedBoxesRequest {}, &plain))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
}

#[sqlx::test(migrations = false)]
async fn refusals_are_fixed_text_that_never_echo_the_request(pool: PgPool) {
    let rig = start(pool, 4, true).await;
    let (_, token) = make_user(&rig, "root", true).await;
    let (alice, _) = make_user(&rig, "alice", false).await;
    let (bob, _) = make_user(&rig, "bob", false).await;
    let (carol, _) = make_user(&rig, "carol", false).await;
    let mut boxes = client(&rig);

    let cases = [
        (
            boxes
                .create_managed_box(bearer(create(0), &token))
                .await
                .unwrap_err(),
            Code::InvalidArgument,
        ),
        (
            boxes
                .create_managed_box(bearer(create(u64::MAX), &token))
                .await
                .unwrap_err(),
            Code::InvalidArgument,
        ),
        (
            boxes
                .delete_managed_box(bearer(delete(0), &token))
                .await
                .unwrap_err(),
            Code::InvalidArgument,
        ),
        (
            boxes
                .create_managed_box(bearer(create(987_654), &token))
                .await
                .unwrap_err(),
            Code::NotFound,
        ),
        (
            boxes
                .delete_managed_box(bearer(delete(987_654), &token))
                .await
                .unwrap_err(),
            Code::NotFound,
        ),
    ];
    for (err, code) in cases {
        assert_eq!(err.code(), code, "{}", err.message());
        assert!(!err.message().contains("987654"));
        assert!(!err.message().contains("18446744073709551615"));
    }

    for _ in 0..3 {
        boxes
            .create_managed_box(bearer(create(alice), &token))
            .await
            .unwrap();
    }
    let again = boxes
        .create_managed_box(bearer(create(alice), &token))
        .await
        .unwrap_err();
    assert_eq!(again.code(), Code::AlreadyExists);
    assert!(!again.message().contains(&alice.to_string()));
    boxes
        .create_managed_box(bearer(create(bob), &token))
        .await
        .unwrap();
    let full = boxes
        .create_managed_box(bearer(create(carol), &token))
        .await
        .unwrap_err();
    assert_eq!(full.code(), Code::ResourceExhausted);
    assert_eq!(audit_rows(&rig).await.len(), 4);
}

#[sqlx::test(migrations = false)]
async fn a_platform_failure_is_unavailable_leaves_no_pod_and_no_audit_row(pool: PgPool) {
    let rig = start(pool, 10, true).await;
    let (_, token) = make_user(&rig, "root", true).await;
    let (alice, _) = make_user(&rig, "alice", false).await;
    rig.fake
        .inject_error(Op::CreatePod, PlatformError::Unavailable);
    let err = client(&rig)
        .create_managed_box(bearer(create(alice), &token))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unavailable);
    assert_eq!(rig.fake.pod_names().len(), 0);
    assert_eq!(audit_rows(&rig).await.len(), 0);
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM managed_box WHERE state NOT IN ('gone', 'failed_start', 'lost')",
    )
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!(live, 0);
}

#[sqlx::test(migrations = false)]
async fn the_handlers_re_read_is_admin_for_a_stale_caller(pool: PgPool) {
    let rig = start(pool.clone(), 10, true).await;
    let (_, _) = make_user(&rig, "root", true).await;
    let (alice, _) = make_user(&rig, "alice", false).await;
    let service = FleetService::new(Store::new(pool)).with_box_control(rig.control.clone());
    let stale = |user: u64| Caller {
        user_id: i64::try_from(user).unwrap(),
        is_admin: true,
    };
    let mut request = Request::new(create(alice));
    request.extensions_mut().insert(stale(alice));
    let err = service.create_managed_box(request).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert_eq!(err.message(), ADMIN_REQUIRED);

    let mut request = Request::new(ListManagedBoxesRequest {});
    request.extensions_mut().insert(stale(alice));
    let err = service.list_managed_boxes(request).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);

    let mut request = Request::new(delete(1));
    request.extensions_mut().insert(stale(alice));
    let err = service.delete_managed_box(request).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);

    let err = service
        .create_managed_box(Request::new(create(alice)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert_eq!(box_rows(&rig).await, 0);
}
