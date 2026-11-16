//! `FleetLayers` (ADR-0080, ADR-0081): one test per caller class through the real bearer auth
//! and the handlers, the hash-gated version bump and the byte cap. The tests need a Postgres
//! superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use fleet_proto::v1::fleet_layers_server::FleetLayers;
use fleet_proto::v1::{
    BoxLayerMode, GetBoxLayerRequest, GetPlatformLayerRequest, ListPlatformLayerVersionsRequest,
    SetBoxLayerRequest, SetPlatformLayerRequest,
};
use fleet_proto::{
    ERR_BOX_LAYER_NOT_FOUND, ERR_LAYER_TOO_LARGE, ERR_LAYERS_NEED_USER_TOKEN, MAX_LAYER_TEXT_BYTES,
    validate_box,
};
use fleet_server::auth::{ADMIN_REQUIRED, BearerAuth, Caller};
use fleet_server::config::Token;
use fleet_server::cred::admin::{AdminCommand, run};
use fleet_server::cred::users::{BoxTokenLabel, BoxTokenTtl, Users};
use fleet_server::service::FleetService;
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::{Code, Request, Status};

const BOX: &str = "box-token-0123456789abcdef0123456789";
const CLIENT: &str = "client-token-0123456789abcdef012345";
const PREFIX: &str = "/fleet.v1.FleetLayers/";

#[derive(Clone, Copy, Debug)]
enum Rpc {
    GetPlatform,
    ListPlatform,
    SetPlatform,
    GetBox,
    SetBox,
}

const ALL: [Rpc; 5] = [
    Rpc::GetPlatform,
    Rpc::ListPlatform,
    Rpc::SetPlatform,
    Rpc::GetBox,
    Rpc::SetBox,
];

impl Rpc {
    fn path(self) -> String {
        let name = match self {
            Self::GetPlatform => "GetPlatformLayer",
            Self::ListPlatform => "ListPlatformLayerVersions",
            Self::SetPlatform => "SetPlatformLayer",
            Self::GetBox => "GetBoxLayer",
            Self::SetBox => "SetBoxLayer",
        };
        format!("{PREFIX}{name}")
    }
}

struct Rig {
    pool: PgPool,
    users: Users,
    auth: BearerAuth,
    svc: FleetService,
}

async fn rig(pool: PgPool) -> Rig {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let users = Users::new(pool.clone());
    let auth = BearerAuth::new(
        &Token::new(BOX.to_owned()).unwrap(),
        Some(&Token::new(CLIENT.to_owned()).unwrap()),
    )
    .with_users(users.clone());
    Rig {
        pool,
        users,
        auth,
        svc: FleetService::new(store),
    }
}

fn name(n: u32) -> String {
    format!("box-{n}")
}

async fn user(rig: &Rig, username: &str, admin: bool) -> (i64, String) {
    let id = run(&rig.pool, &AdminCommand::CreateUser(username.into()), "op")
        .await
        .unwrap()
        .user_id;
    if admin {
        rig.users.set_admin(id, true).await.unwrap();
    }
    let token = rig.users.create_api_token(id, "t").await.unwrap();
    (
        id,
        String::from_utf8(token.token.expose().to_vec()).unwrap(),
    )
}

async fn box_token(rig: &Rig, user_id: i64, box_name: &str) -> (i64, String) {
    let issued = rig
        .users
        .issue_box_token(
            user_id,
            &validate_box(box_name).unwrap(),
            &BoxTokenLabel::new("").unwrap(),
            BoxTokenTtl::default(),
        )
        .await
        .unwrap();
    (
        issued.id,
        String::from_utf8(issued.token.expose().to_vec()).unwrap(),
    )
}

fn set_box(box_name: &str, mode: BoxLayerMode, text: &str) -> SetBoxLayerRequest {
    SetBoxLayerRequest {
        r#box: box_name.to_owned(),
        mode: mode.into(),
        text: text.to_owned(),
    }
}

fn get_box(box_name: &str) -> GetBoxLayerRequest {
    GetBoxLayerRequest {
        r#box: box_name.to_owned(),
        version: None,
    }
}

async fn send<T>(
    rig: &Rig,
    path: &str,
    token: Option<&str>,
    message: T,
) -> Result<Request<T>, Status> {
    let header = token.map(|t| format!("Bearer {t}").into_bytes());
    let resolved = rig.auth.resolve(path, header.as_deref()).await?;
    let mut request = Request::new(message);
    if let Some(caller) = resolved.caller {
        request.extensions_mut().insert(caller);
    }
    if let Some(box_caller) = resolved.box_caller {
        request.extensions_mut().insert(box_caller);
    }
    Ok(request)
}

async fn call(rig: &Rig, rpc: Rpc, token: Option<&str>, box_name: &str) -> Result<(), Status> {
    let path = rpc.path();
    match rpc {
        Rpc::GetPlatform => {
            let request =
                send(rig, &path, token, GetPlatformLayerRequest { version: None }).await?;
            rig.svc.get_platform_layer(request).await.map(|_| ())
        }
        Rpc::ListPlatform => {
            let request = send(rig, &path, token, ListPlatformLayerVersionsRequest {}).await?;
            rig.svc
                .list_platform_layer_versions(request)
                .await
                .map(|_| ())
        }
        Rpc::SetPlatform => {
            let message = SetPlatformLayerRequest {
                text: "platform".to_owned(),
            };
            let request = send(rig, &path, token, message).await?;
            rig.svc.set_platform_layer(request).await.map(|_| ())
        }
        Rpc::GetBox => {
            let request = send(rig, &path, token, get_box(box_name)).await?;
            rig.svc.get_box_layer(request).await.map(|_| ())
        }
        Rpc::SetBox => {
            let request = send(
                rig,
                &path,
                token,
                set_box(box_name, BoxLayerMode::Append, "box text"),
            )
            .await?;
            rig.svc.set_box_layer(request).await.map(|_| ())
        }
    }
}

fn refused(result: Result<(), Status>, code: Code, message: &str) {
    let status = result.unwrap_err();
    assert_eq!(status.code(), code, "{status:?}");
    assert_eq!(status.message(), message);
}

async fn rows(rig: &Rig) -> (i64, i64) {
    let platform: i64 = sqlx::query_scalar("SELECT count(*) FROM platform_layer_versions")
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    let boxes: i64 = sqlx::query_scalar("SELECT count(*) FROM box_layer_versions")
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    (platform, boxes)
}

async fn seed_platform(rig: &Rig) {
    let (_, admin) = user(rig, "seed-admin", true).await;
    call(rig, Rpc::SetPlatform, Some(&admin), "").await.unwrap();
}

#[sqlx::test]
async fn an_admin_sets_and_reads_the_platform_layer(pool: PgPool) {
    let rig = rig(pool).await;
    let (_, admin) = user(&rig, "admin", true).await;
    let path = Rpc::SetPlatform.path();
    let message = SetPlatformLayerRequest {
        text: "base rules".to_owned(),
    };
    let request = send(&rig, &path, Some(&admin), message).await.unwrap();
    let reply = rig
        .svc
        .set_platform_layer(request)
        .await
        .unwrap()
        .into_inner();
    assert!(reply.created);
    let layer = reply.layer.unwrap();
    assert_eq!(layer.version, 1);
    assert_eq!(layer.hash, fleet_server::layers::layer_hash("base rules"));
    call(&rig, Rpc::GetPlatform, Some(&admin), "")
        .await
        .unwrap();
    call(&rig, Rpc::ListPlatform, Some(&admin), "")
        .await
        .unwrap();
}

#[sqlx::test]
async fn a_plain_user_reads_the_platform_layer_but_cannot_set_it(pool: PgPool) {
    let rig = rig(pool).await;
    seed_platform(&rig).await;
    let (_, alice) = user(&rig, "alice", false).await;
    call(&rig, Rpc::GetPlatform, Some(&alice), "")
        .await
        .unwrap();
    call(&rig, Rpc::ListPlatform, Some(&alice), "")
        .await
        .unwrap();
    refused(
        call(&rig, Rpc::SetPlatform, Some(&alice), "").await,
        Code::PermissionDenied,
        ADMIN_REQUIRED,
    );
    assert_eq!(rows(&rig).await, (1, 0));
}

#[sqlx::test]
async fn the_handler_rechecks_admin_against_the_users_row(pool: PgPool) {
    let rig = rig(pool).await;
    let (alice, _) = user(&rig, "alice", false).await;
    let mut request = Request::new(SetPlatformLayerRequest {
        text: "x".to_owned(),
    });
    request.extensions_mut().insert(Caller {
        user_id: alice,
        is_admin: true,
    });
    let status = rig.svc.set_platform_layer(request).await.unwrap_err();
    assert_eq!(status.code(), Code::PermissionDenied);
    assert_eq!(status.message(), ADMIN_REQUIRED);
    let bare = Request::new(GetBoxLayerRequest::default());
    let status = rig.svc.get_box_layer(bare).await.unwrap_err();
    assert_eq!(status.message(), ERR_LAYERS_NEED_USER_TOKEN);
    assert_eq!(rows(&rig).await, (0, 0));
}

#[sqlx::test]
async fn the_holder_of_a_per_box_token_sets_and_reads_that_box_layer(pool: PgPool) {
    let rig = rig(pool).await;
    let (alice, token) = user(&rig, "alice", false).await;
    let b = name(7);
    box_token(&rig, alice, &b).await;
    let path = Rpc::SetBox.path();
    let request = send(
        &rig,
        &path,
        Some(&token),
        set_box(&b, BoxLayerMode::Replace, "mine"),
    )
    .await
    .unwrap();
    let reply = rig.svc.set_box_layer(request).await.unwrap().into_inner();
    assert!(reply.created);
    let request = send(&rig, &Rpc::GetBox.path(), Some(&token), get_box(&b))
        .await
        .unwrap();
    let layer = rig.svc.get_box_layer(request).await.unwrap().into_inner();
    assert_eq!(layer.version, 1);
    assert_eq!(layer.mode, i32::from(BoxLayerMode::Replace));
    assert_eq!(layer.text, "mine");
}

#[sqlx::test]
async fn a_user_without_a_matching_per_box_token_gets_not_found(pool: PgPool) {
    let rig = rig(pool).await;
    let (alice, alice_token) = user(&rig, "alice", false).await;
    let (bob, bob_token) = user(&rig, "bob", false).await;
    let (b, other) = (name(7), name(8));
    box_token(&rig, alice, &b).await;
    box_token(&rig, bob, &other).await;
    call(&rig, Rpc::SetBox, Some(&alice_token), &b)
        .await
        .unwrap();
    for rpc in [Rpc::GetBox, Rpc::SetBox] {
        refused(
            call(&rig, rpc, Some(&bob_token), &b).await,
            Code::NotFound,
            ERR_BOX_LAYER_NOT_FOUND,
        );
        refused(
            call(&rig, rpc, Some(&alice_token), &other).await,
            Code::NotFound,
            ERR_BOX_LAYER_NOT_FOUND,
        );
        refused(
            call(&rig, rpc, Some(&bob_token), "not a box").await,
            Code::NotFound,
            ERR_BOX_LAYER_NOT_FOUND,
        );
    }
    assert_eq!(rows(&rig).await, (0, 1));
}

#[sqlx::test]
async fn an_admin_without_the_per_box_token_gets_not_found(pool: PgPool) {
    let rig = rig(pool).await;
    let (alice, alice_token) = user(&rig, "alice", false).await;
    let (_, admin) = user(&rig, "admin", true).await;
    let b = name(7);
    box_token(&rig, alice, &b).await;
    call(&rig, Rpc::SetBox, Some(&alice_token), &b)
        .await
        .unwrap();
    for rpc in [Rpc::GetBox, Rpc::SetBox] {
        refused(
            call(&rig, rpc, Some(&admin), &b).await,
            Code::NotFound,
            ERR_BOX_LAYER_NOT_FOUND,
        );
    }
    assert_eq!(rows(&rig).await, (0, 1));
}

#[sqlx::test]
async fn a_revoked_per_box_token_gives_not_found(pool: PgPool) {
    let rig = rig(pool).await;
    let (alice, token) = user(&rig, "alice", false).await;
    let b = name(7);
    let (id, _) = box_token(&rig, alice, &b).await;
    call(&rig, Rpc::SetBox, Some(&token), &b).await.unwrap();
    rig.users.revoke_box_token(alice, id).await.unwrap();
    for rpc in [Rpc::GetBox, Rpc::SetBox] {
        refused(
            call(&rig, rpc, Some(&token), &b).await,
            Code::NotFound,
            ERR_BOX_LAYER_NOT_FOUND,
        );
    }
    assert_eq!(rows(&rig).await, (0, 1));
}

#[sqlx::test]
async fn an_expired_per_box_token_gives_not_found(pool: PgPool) {
    let rig = rig(pool).await;
    let (alice, token) = user(&rig, "alice", false).await;
    let b = name(7);
    let (id, _) = box_token(&rig, alice, &b).await;
    call(&rig, Rpc::SetBox, Some(&token), &b).await.unwrap();
    sqlx::query(
        "UPDATE box_tokens SET created_at = now() - interval '2 days', \
         expires_at = now() - interval '1 day' WHERE id = $1",
    )
    .bind(id)
    .execute(&rig.pool)
    .await
    .unwrap();
    for rpc in [Rpc::GetBox, Rpc::SetBox] {
        refused(
            call(&rig, rpc, Some(&token), &b).await,
            Code::NotFound,
            ERR_BOX_LAYER_NOT_FOUND,
        );
    }
    assert_eq!(rows(&rig).await, (0, 1));
}

#[sqlx::test]
async fn a_per_box_token_caller_is_refused_on_every_layer_rpc(pool: PgPool) {
    let rig = rig(pool).await;
    let (alice, _) = user(&rig, "alice", false).await;
    let b = name(7);
    let (_, fbx) = box_token(&rig, alice, &b).await;
    for rpc in ALL {
        let status = call(&rig, rpc, Some(&fbx), &b).await.unwrap_err();
        assert_eq!(status.code(), Code::PermissionDenied, "{rpc:?}");
        assert!(!status.message().contains(&b), "{rpc:?}");
    }
    assert_eq!(rows(&rig).await, (0, 0));
}

#[sqlx::test]
async fn the_static_tokens_are_refused_on_every_layer_rpc(pool: PgPool) {
    let rig = rig(pool).await;
    let b = name(7);
    for rpc in ALL {
        let status = call(&rig, rpc, Some(CLIENT), &b).await.unwrap_err();
        assert_eq!(status.code(), Code::PermissionDenied, "{rpc:?}");
        let status = call(&rig, rpc, Some(BOX), &b).await.unwrap_err();
        assert_eq!(status.code(), Code::PermissionDenied, "{rpc:?}");
        let header = format!("Bearer {CLIENT}").into_bytes();
        let status = rig.auth.check(&rpc.path(), Some(&header)).unwrap_err();
        assert_eq!(status.code(), Code::PermissionDenied, "{rpc:?}");
    }
    let status = call(&rig, Rpc::GetBox, Some(CLIENT), &b).await.unwrap_err();
    assert_eq!(status.message(), ERR_LAYERS_NEED_USER_TOKEN);
    assert_eq!(rows(&rig).await, (0, 0));
}

#[sqlx::test]
async fn an_unauthenticated_caller_is_refused_on_every_layer_rpc(pool: PgPool) {
    let rig = rig(pool).await;
    for rpc in ALL {
        let status = call(&rig, rpc, None, &name(7)).await.unwrap_err();
        assert_eq!(status.code(), Code::Unauthenticated, "{rpc:?}");
        let status = call(&rig, rpc, Some("nope"), &name(7)).await.unwrap_err();
        assert_eq!(status.code(), Code::Unauthenticated, "{rpc:?}");
    }
    assert_eq!(rows(&rig).await, (0, 0));
}

#[sqlx::test]
async fn a_new_version_is_stored_only_when_the_content_changes(pool: PgPool) {
    let rig = rig(pool).await;
    let (alice, token) = user(&rig, "alice", true).await;
    let b = name(7);
    box_token(&rig, alice, &b).await;
    let mut seen = Vec::new();
    for text in ["a", "a", "b", "b"] {
        let message = SetPlatformLayerRequest {
            text: text.to_owned(),
        };
        let request = send(&rig, &Rpc::SetPlatform.path(), Some(&token), message)
            .await
            .unwrap();
        let reply = rig
            .svc
            .set_platform_layer(request)
            .await
            .unwrap()
            .into_inner();
        seen.push((reply.layer.unwrap().version, reply.created));
    }
    assert_eq!(seen, [(1, true), (1, false), (2, true), (2, false)]);
    let mut seen = Vec::new();
    for (mode, text) in [
        (BoxLayerMode::Append, "x"),
        (BoxLayerMode::Append, "x"),
        (BoxLayerMode::Replace, "x"),
        (BoxLayerMode::Replace, "y"),
        (BoxLayerMode::Replace, "y"),
    ] {
        let request = send(
            &rig,
            &Rpc::SetBox.path(),
            Some(&token),
            set_box(&b, mode, text),
        )
        .await
        .unwrap();
        let reply = rig.svc.set_box_layer(request).await.unwrap().into_inner();
        seen.push((reply.layer.unwrap().version, reply.created));
    }
    assert_eq!(
        seen,
        [(1, true), (1, false), (2, true), (3, true), (3, false)]
    );
    assert_eq!(rows(&rig).await, (2, 3));
}

#[sqlx::test]
async fn a_box_layer_set_without_a_mode_is_refused(pool: PgPool) {
    let rig = rig(pool).await;
    let (alice, token) = user(&rig, "alice", false).await;
    let b = name(7);
    box_token(&rig, alice, &b).await;
    let request = send(
        &rig,
        &Rpc::SetBox.path(),
        Some(&token),
        set_box(&b, BoxLayerMode::Unspecified, "x"),
    )
    .await
    .unwrap();
    let status = rig.svc.set_box_layer(request).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    assert_eq!(status.message(), fleet_proto::ERR_BOX_LAYER_MODE);
    assert_eq!(rows(&rig).await, (0, 0));
}

fn at_cap() -> String {
    "é".repeat(MAX_LAYER_TEXT_BYTES / 2)
}

fn over_cap_in_bytes_only() -> String {
    let text = format!("{}a", at_cap());
    assert!(text.chars().count() <= MAX_LAYER_TEXT_BYTES);
    assert_eq!(text.len(), MAX_LAYER_TEXT_BYTES + 1);
    text
}

#[sqlx::test]
async fn the_cap_admits_the_limit_and_refuses_one_byte_more(pool: PgPool) {
    let rig = rig(pool).await;
    let (alice, token) = user(&rig, "alice", true).await;
    let b = name(7);
    box_token(&rig, alice, &b).await;
    for (text, ok) in [(over_cap_in_bytes_only(), false), (at_cap(), true)] {
        let message = SetPlatformLayerRequest { text: text.clone() };
        let request = send(&rig, &Rpc::SetPlatform.path(), Some(&token), message)
            .await
            .unwrap();
        let platform = rig.svc.set_platform_layer(request).await;
        let request = send(
            &rig,
            &Rpc::SetBox.path(),
            Some(&token),
            set_box(&b, BoxLayerMode::Append, &text),
        )
        .await
        .unwrap();
        let boxed = rig.svc.set_box_layer(request).await;
        if ok {
            assert!(platform.unwrap().into_inner().created);
            assert!(boxed.unwrap().into_inner().created);
        } else {
            for status in [platform.unwrap_err(), boxed.unwrap_err()] {
                assert_eq!(status.code(), Code::InvalidArgument);
                assert_eq!(status.message(), ERR_LAYER_TOO_LARGE);
            }
            assert_eq!(rows(&rig).await, (0, 0));
        }
    }
    assert_eq!(rows(&rig).await, (1, 1));
}

async fn seed_box_versions(rig: &Rig, user_id: i64, box_name: &str, count: i64) {
    sqlx::query(
        "INSERT INTO box_layer_versions (user_id, box_name, version, mode, text, hash) \
         SELECT $1, $2, g, 'append', 'seed ' || g, \
         encode(sha256(convert_to('seed ' || g, 'UTF8')), 'hex') \
         FROM generate_series(1, $3) g",
    )
    .bind(user_id)
    .bind(box_name)
    .bind(count)
    .execute(&rig.pool)
    .await
    .unwrap();
}

#[sqlx::test]
async fn a_box_layer_set_past_a_shrunk_cap_is_refused_and_writes_nothing(pool: PgPool) {
    use fleet_server::layers::{self, BoxLayerMode as Mode, LayerError};
    let rig = rig(pool).await;
    let (alice, _) = user(&rig, "alice", false).await;
    let b = name(7);
    box_token(&rig, alice, &b).await;
    let named = validate_box(&b).unwrap();
    for text in ["one", "two"] {
        let set = layers::set_box(&rig.pool, alice, &named, Mode::Append, text, 2)
            .await
            .unwrap();
        assert!(set.created, "{text}");
    }
    let before = rows(&rig).await;
    let err = layers::set_box(&rig.pool, alice, &named, Mode::Append, "three", 2)
        .await
        .unwrap_err();
    assert!(matches!(err, LayerError::TooManyVersions), "{err:?}");
    assert_eq!(err.to_string(), layers::ERR_BOX_LAYER_VERSIONS);
    assert_eq!(rows(&rig).await, before);
    assert_eq!(before.1, 2);
    let unchanged = layers::set_box(&rig.pool, alice, &named, Mode::Append, "two", 2)
        .await
        .unwrap();
    assert!(!unchanged.created);
    assert_eq!(rows(&rig).await, before);
}

#[sqlx::test]
async fn set_box_layer_past_the_version_cap_is_resource_exhausted(pool: PgPool) {
    use fleet_server::layers::{ERR_BOX_LAYER_VERSIONS, MAX_BOX_LAYER_VERSIONS};
    let rig = rig(pool).await;
    let (alice, token) = user(&rig, "alice", false).await;
    let b = name(7);
    box_token(&rig, alice, &b).await;
    seed_box_versions(&rig, alice, &b, MAX_BOX_LAYER_VERSIONS - 1).await;
    let path = Rpc::SetBox.path();
    let request = send(
        &rig,
        &path,
        Some(&token),
        set_box(&b, BoxLayerMode::Append, "last"),
    )
    .await
    .unwrap();
    let reply = rig.svc.set_box_layer(request).await.unwrap().into_inner();
    assert!(reply.created);
    let before = rows(&rig).await;
    assert_eq!(before.1, MAX_BOX_LAYER_VERSIONS);
    let request = send(
        &rig,
        &path,
        Some(&token),
        set_box(&b, BoxLayerMode::Append, "echo-me-not"),
    )
    .await
    .unwrap();
    let result = rig.svc.set_box_layer(request).await.map(|_| ());
    refused(result, Code::ResourceExhausted, ERR_BOX_LAYER_VERSIONS);
    assert_eq!(rows(&rig).await, before);
}

#[sqlx::test]
async fn set_box_takes_the_token_row_for_update(pool: PgPool) {
    use fleet_server::layers::{self, BoxLayerMode as Mode, MAX_BOX_LAYER_VERSIONS};
    use std::time::Duration;
    let rig = rig(pool).await;
    let (alice, _) = user(&rig, "alice", false).await;
    let b = name(7);
    let (token_id, _) = box_token(&rig, alice, &b).await;
    let named = validate_box(&b).unwrap();
    let mut share = rig.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM box_tokens WHERE id = $1 FOR SHARE")
        .bind(token_id)
        .execute(&mut *share)
        .await
        .unwrap();
    let pool = rig.pool.clone();
    let mut set = tokio::spawn(async move {
        layers::set_box(
            &pool,
            alice,
            &named,
            Mode::Append,
            "locked",
            MAX_BOX_LAYER_VERSIONS,
        )
        .await
        .map(|set| set.created)
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(500), &mut set)
            .await
            .is_err()
    );
    share.rollback().await.unwrap();
    let created = tokio::time::timeout(Duration::from_secs(5), set)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(created);
}
