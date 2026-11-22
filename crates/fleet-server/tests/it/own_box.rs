//! Own Boxes (ADR-0105, ADR-0106): enrolment through renewal with a fake fleetd, one test per
//! refusal, and one per security boundary: the anonymous path list, the owner filter, the Login
//! Job pin and the shared box token. The tests need a Postgres superuser URL in `DATABASE_URL`.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fleet_core::{BoxName, LoginName};
use fleet_proto::v1::fleet_own_box_client::FleetOwnBoxClient;
use fleet_proto::v1::fleet_own_box_enrol_client::FleetOwnBoxEnrolClient;
use fleet_proto::v1::fleet_own_box_enrol_server::FleetOwnBoxEnrol;
use fleet_proto::v1::fleet_own_box_server::FleetOwnBox;
use fleet_proto::v1::fleet_worker_server::FleetWorker;
use fleet_proto::v1::{
    AddOwnBoxRequest, ClaimJobRequest, ExchangeOwnBoxCodeRequest, GetJobCredentialsRequest,
    ListOwnBoxesRequest, OwnBoxState, RemoveOwnBoxRequest, RenewOwnBoxTokenRequest,
    SubmitJobRequest,
};
use fleet_server::auth::{BearerAuth, BoxCaller, Caller, ClientAddr};
use fleet_server::config::Token;
use fleet_server::cred::limiter::{Clock, Limiter, WINDOW};
use fleet_server::cred::logins::{LoginStateKind, Logins};
use fleet_server::cred::users::Users;
use fleet_server::own_box::{
    ERR_OWN_BOX_RATE, ERR_OWN_BOX_REFUSED, ERR_TOO_MANY_OWN_BOXES, ERR_TOO_MANY_PENDING,
    MAX_OWN_BOXES_PER_USER, MAX_PENDING_PER_USER, OwnBoxLimits, OwnBoxes,
};
use fleet_server::service::{FleetService, OWN_BOX_NEEDS_BOX_TOKEN, router};
use fleet_server::store::Store;
use sqlx::PgPool;
use tonic::metadata::MetadataValue;
use tonic::transport::Endpoint;
use tonic::transport::server::TcpIncoming;
use tonic::{Code, Request, Status};

const ADDR: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7));
const SHARED_BOX: &str = "box-token-0123456789abcdef0123456789";
const SHARED_CLIENT: &str = "client-token-0123456789abcdef012345";
const STALE_TOKEN: &str = "fbx_0000000000000000000000000000000000000000000000000000000000000000";

async fn user(pool: &PgPool, username: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO users (username) VALUES ($1) RETURNING id")
        .bind(username)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn service(pool: &PgPool) -> FleetService {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    FleetService::new(store)
}

fn as_user<T>(user_id: i64, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.extensions_mut().insert(Caller {
        user_id,
        is_admin: false,
    });
    request
}

fn anonymous<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.extensions_mut().insert(ClientAddr(Some(ADDR)));
    request
}

fn as_box<T>(user_id: i64, box_name: &str, message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.extensions_mut().insert(BoxCaller {
        token_id: 0,
        user_id,
        box_name: box_name.to_owned(),
    });
    request
}

struct FakeFleetd {
    service: FleetService,
    name: String,
    token: String,
}

impl FakeFleetd {
    async fn enrol(service: &FleetService, owner: i64) -> Self {
        let added = service
            .add_own_box(as_user(owner, AddOwnBoxRequest::default()))
            .await
            .unwrap()
            .into_inner();
        Self::exchange(service, &added.code).await.unwrap()
    }

    async fn exchange(service: &FleetService, code: &str) -> Result<Self, Status> {
        let reply = service
            .exchange_own_box_code(anonymous(ExchangeOwnBoxCodeRequest {
                code: code.to_owned(),
                fleetd_version: None,
            }))
            .await?
            .into_inner();
        Ok(Self {
            service: service.clone(),
            name: reply.box_name,
            token: reply.box_token,
        })
    }

    async fn renew(&mut self) -> Result<(), Status> {
        let reply = self.renew_with(&self.token.clone()).await?;
        self.token = reply;
        Ok(())
    }

    async fn renew_with(&self, token: &str) -> Result<String, Status> {
        self.service
            .renew_own_box_token(anonymous(RenewOwnBoxTokenRequest {
                box_token: token.to_owned(),
            }))
            .await
            .map(|reply| reply.into_inner().box_token)
    }
}

async fn resolves(pool: &PgPool, token: &str) -> bool {
    Users::new(pool.clone())
        .resolve_box_token(token.as_bytes())
        .await
        .unwrap()
        .is_some()
}

fn job(key: &str, login: &str) -> SubmitJobRequest {
    SubmitJobRequest {
        idempotency_key: key.to_owned(),
        prompt: "p".to_owned(),
        repo: "https://example.com/o/r.git".to_owned(),
        base_ref: "main".to_owned(),
        open_pr: false,
        agent: String::new(),
        profile: String::new(),
        environment: String::new(),
        platform_off: false,
        claude_login: login.to_owned(),
    }
}

async fn ready_login(pool: &PgPool, owner: i64, login: &str, reported_by: &str) {
    Logins::new(pool.clone())
        .report(
            owner,
            reported_by,
            &LoginName::new(login).unwrap(),
            LoginStateKind::Ready,
            None,
        )
        .await
        .unwrap();
}

fn refused(err: &Status) {
    assert_eq!(err.code(), Code::PermissionDenied, "{err:?}");
    assert_eq!(err.message(), ERR_OWN_BOX_REFUSED);
}

#[sqlx::test]
async fn enrolment_through_renewal(pool: PgPool) {
    let service = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let added = service
        .add_own_box(as_user(
            alice,
            AddOwnBoxRequest {
                label: "  garage\u{202e}pi ".to_owned(),
            },
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(added.box_name.starts_with("own-"));
    assert_eq!(added.code.len(), 32);
    let stored: Vec<u8> = sqlx::query_scalar("SELECT code_hash FROM own_box")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_ne!(stored, added.code.as_bytes());
    let listed = service
        .list_own_boxes(as_user(alice, ListOwnBoxesRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.boxes[0].state, i32::from(OwnBoxState::Pending));
    assert_eq!(listed.boxes[0].label, "garagepi");
    let mut fleetd = FakeFleetd::exchange(&service, &added.code).await.unwrap();
    assert_eq!(fleetd.name, added.box_name);
    assert!(fleetd.token.starts_with("fbx_"));
    assert!(resolves(&pool, &fleetd.token).await);
    let first = fleetd.token.clone();
    fleetd.renew().await.unwrap();
    assert_ne!(first, fleetd.token);
    assert!(!resolves(&pool, &first).await);
    assert!(resolves(&pool, &fleetd.token).await);
    let listed = service
        .list_own_boxes(as_user(alice, ListOwnBoxesRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.boxes[0].state, i32::from(OwnBoxState::Enrolled));
    assert!(listed.boxes[0].token_expires_at_unix.is_some());
    let span: i64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM expires_at - created_at)::bigint FROM box_tokens \
         WHERE revoked_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(span, 7 * 24 * 3600);
}

#[sqlx::test]
async fn an_expired_code_is_refused(pool: PgPool) {
    let service = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let added = service
        .add_own_box(as_user(alice, AddOwnBoxRequest::default()))
        .await
        .unwrap()
        .into_inner();
    sqlx::query("UPDATE own_box SET code_expires_at = now() - interval '1 second'")
        .execute(&pool)
        .await
        .unwrap();
    refused(
        &FakeFleetd::exchange(&service, &added.code)
            .await
            .err()
            .unwrap(),
    );
}

#[sqlx::test]
async fn a_used_code_is_refused(pool: PgPool) {
    let service = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let added = service
        .add_own_box(as_user(alice, AddOwnBoxRequest::default()))
        .await
        .unwrap()
        .into_inner();
    FakeFleetd::exchange(&service, &added.code).await.unwrap();
    refused(
        &FakeFleetd::exchange(&service, &added.code)
            .await
            .err()
            .unwrap(),
    );
    for hostile in [
        "",
        "zz",
        &"a".repeat(33),
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    ] {
        refused(&FakeFleetd::exchange(&service, hostile).await.err().unwrap());
    }
}

#[sqlx::test]
async fn too_many_pending_codes_are_refused(pool: PgPool) {
    let service = service(&pool).await;
    let alice = user(&pool, "alice").await;
    for _ in 0..MAX_PENDING_PER_USER {
        service
            .add_own_box(as_user(alice, AddOwnBoxRequest::default()))
            .await
            .unwrap();
    }
    let err = service
        .add_own_box(as_user(alice, AddOwnBoxRequest::default()))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert_eq!(err.message(), ERR_TOO_MANY_PENDING);
    let bob = user(&pool, "bob").await;
    service
        .add_own_box(as_user(bob, AddOwnBoxRequest::default()))
        .await
        .unwrap();
}

#[sqlx::test]
async fn the_per_user_box_cap_is_refused_and_revoked_boxes_do_not_count(pool: PgPool) {
    let service = service(&pool).await;
    let alice = user(&pool, "alice").await;
    for _ in 0..MAX_OWN_BOXES_PER_USER {
        FakeFleetd::enrol(&service, alice).await;
    }
    let err = service
        .add_own_box(as_user(alice, AddOwnBoxRequest::default()))
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert_eq!(err.message(), ERR_TOO_MANY_OWN_BOXES);
    sqlx::query("UPDATE own_box SET state = 'revoked' WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    service
        .add_own_box(as_user(alice, AddOwnBoxRequest::default()))
        .await
        .unwrap();
}

#[sqlx::test]
async fn a_replayed_token_revokes_the_box(pool: PgPool) {
    let service = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let mut fleetd = FakeFleetd::enrol(&service, alice).await;
    let stolen = fleetd.token.clone();
    fleetd.renew().await.unwrap();
    refused(&fleetd.renew_with(&stolen).await.unwrap_err());
    assert!(!resolves(&pool, &fleetd.token).await);
    refused(&fleetd.renew().await.unwrap_err());
    let listed = service
        .list_own_boxes(as_user(alice, ListOwnBoxesRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.boxes[0].state, i32::from(OwnBoxState::Revoked));
    refused(&fleetd.renew_with(STALE_TOKEN).await.unwrap_err());
}

#[sqlx::test]
async fn only_the_owner_removes_an_own_box(pool: PgPool) {
    let service = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let fleetd = FakeFleetd::enrol(&service, alice).await;
    let request = || RemoveOwnBoxRequest {
        box_name: fleetd.name.clone(),
    };
    let err = service
        .remove_own_box(as_user(bob, request()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
    assert!(resolves(&pool, &fleetd.token).await);
    let listed = service
        .list_own_boxes(as_user(bob, ListOwnBoxesRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.boxes.len(), 0);
    service
        .remove_own_box(as_user(alice, request()))
        .await
        .unwrap();
    assert!(!resolves(&pool, &fleetd.token).await);
    refused(&fleetd.renew_with(&fleetd.token).await.unwrap_err());
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM own_box")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[sqlx::test]
async fn refused_attempts_hit_the_per_client_limit(pool: PgPool) {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let clock: Clock = Arc::new(Instant::now);
    let limits = OwnBoxLimits::new(
        Limiter::with_limits(clock.clone(), 100, 2, WINDOW),
        Limiter::with_limits(clock, 100, 2, Duration::from_mins(15)),
    );
    let service = FleetService::new(store.clone())
        .with_own_boxes(OwnBoxes::with_limits(pool.clone(), limits));
    let alice = user(&pool, "alice").await;
    for _ in 0..2 {
        refused(
            &FakeFleetd::exchange(&service, &"0".repeat(32))
                .await
                .err()
                .unwrap(),
        );
    }
    let added = service
        .add_own_box(as_user(alice, AddOwnBoxRequest::default()))
        .await
        .unwrap()
        .into_inner();
    let err = FakeFleetd::exchange(&service, &added.code)
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert_eq!(err.message(), ERR_OWN_BOX_RATE);
    let fleetd = FakeFleetd {
        service: service.clone(),
        name: String::new(),
        token: STALE_TOKEN.to_owned(),
    };
    for _ in 0..2 {
        refused(&fleetd.renew_with(STALE_TOKEN).await.unwrap_err());
    }
    let err = fleetd.renew_with(STALE_TOKEN).await.unwrap_err();
    assert_eq!(err.message(), ERR_OWN_BOX_RATE);
}

#[sqlx::test]
async fn the_enrolment_paths_are_anonymous_and_the_rest_need_a_person(pool: PgPool) {
    let store = Store::new(pool.clone());
    store.migrate().await.unwrap();
    let auth = BearerAuth::new(
        &Token::new(SHARED_BOX.to_owned()).unwrap(),
        Some(&Token::new(SHARED_CLIENT.to_owned()).unwrap()),
    )
    .with_users(Users::new(pool.clone()));
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(router(&store, &auth).serve_with_incoming(incoming));
    let channel = Endpoint::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect_lazy();
    let bearer = |token: &str| MetadataValue::try_from(format!("Bearer {token}")).unwrap();
    let mut enrol = FleetOwnBoxEnrolClient::new(channel.clone());
    for credential in [None, Some("garbage"), Some(SHARED_BOX), Some(SHARED_CLIENT)] {
        let mut exchange = Request::new(ExchangeOwnBoxCodeRequest {
            code: "0".repeat(32),
            fleetd_version: None,
        });
        let mut renew = Request::new(RenewOwnBoxTokenRequest {
            box_token: STALE_TOKEN.to_owned(),
        });
        if let Some(token) = credential {
            exchange
                .metadata_mut()
                .insert("authorization", bearer(token));
            renew.metadata_mut().insert("authorization", bearer(token));
        }
        let err = enrol.exchange_own_box_code(exchange).await.err().unwrap();
        assert_eq!(err.code(), Code::PermissionDenied, "{credential:?}");
        assert_eq!(err.message(), ERR_OWN_BOX_REFUSED, "{credential:?}");
        let err = enrol.renew_own_box_token(renew).await.err().unwrap();
        assert_eq!(err.message(), ERR_OWN_BOX_REFUSED, "{credential:?}");
    }
    let mut owner = FleetOwnBoxClient::new(channel);
    let err = owner
        .add_own_box(AddOwnBoxRequest::default())
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Code::Unauthenticated);
    let mut shared = Request::new(AddOwnBoxRequest::default());
    shared
        .metadata_mut()
        .insert("authorization", bearer(SHARED_BOX));
    let err = owner.add_own_box(shared).await.err().unwrap();
    assert_eq!(err.code(), Code::PermissionDenied);
    let mut shared = Request::new(ListOwnBoxesRequest {});
    shared
        .metadata_mut()
        .insert("authorization", bearer(SHARED_CLIENT));
    let err = owner.list_own_boxes(shared).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
}

#[sqlx::test]
async fn an_own_box_claims_only_its_owners_jobs(pool: PgPool) {
    let service = service(&pool).await;
    let store = Store::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let alices = FakeFleetd::enrol(&service, alice).await;
    store
        .submit_job_for(Some(bob), &job("b", ""))
        .await
        .unwrap();
    let claim = |user: i64| {
        let request = ClaimJobRequest {
            r#box: alices.name.clone(),
        };
        as_box(user, &alices.name, request)
    };
    assert!(
        service
            .claim_job(claim(alice))
            .await
            .unwrap()
            .into_inner()
            .job
            .is_none()
    );
    let mine = store
        .submit_job_for(Some(alice), &job("a", ""))
        .await
        .unwrap();
    let got = service.claim_job(claim(alice)).await.unwrap().into_inner();
    assert_eq!(got.job.unwrap().job_id, mine.job_id);
    let missing = format!("own-{}", 9000 + 999);
    let other = as_box(
        alice,
        &missing,
        ClaimJobRequest {
            r#box: alices.name.clone(),
        },
    );
    assert_eq!(
        service.claim_job(other).await.unwrap_err().code(),
        Code::PermissionDenied
    );
}

#[sqlx::test]
async fn a_login_job_goes_only_to_the_own_box_that_reported_the_login(pool: PgPool) {
    let service = service(&pool).await;
    let store = Store::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let reporter = FakeFleetd::enrol(&service, alice).await;
    let sibling = FakeFleetd::enrol(&service, alice).await;
    let strangers = FakeFleetd::enrol(&service, bob).await;
    ready_login(&pool, alice, "work", &reporter.name).await;
    let queued = store
        .submit_job_for(Some(alice), &job("a", "work"))
        .await
        .unwrap();
    let name = |fleetd: &FakeFleetd| BoxName::new(&fleetd.name).unwrap();
    for (fleetd, owner) in [(&sibling, alice), (&strangers, bob), (&strangers, alice)] {
        assert!(
            store
                .claim_job_for(&name(fleetd), Some(owner))
                .await
                .unwrap()
                .is_none(),
            "{}",
            fleetd.name
        );
    }
    assert!(
        store
            .claim_job_for(&name(&reporter), None)
            .await
            .unwrap()
            .is_none()
    );
    let got = store
        .claim_job_for(&name(&reporter), Some(alice))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.job_id, queued.job_id);
    let err = Logins::new(pool.clone())
        .report(
            alice,
            &strangers.name,
            &LoginName::new("other").unwrap(),
            LoginStateKind::Ready,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err, fleet_server::cred::logins::LoginError::NotOwner);
}

#[sqlx::test]
async fn an_own_box_never_reaches_another_users_credentials_or_the_shared_token(pool: PgPool) {
    let service = service(&pool).await;
    let store = Store::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let alices = FakeFleetd::enrol(&service, alice).await;
    let bobs_job = store
        .submit_job_for(Some(bob), &job("b", ""))
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET state = 'RUNNING', box = $1, attempt = 1 WHERE job_id = $2")
        .bind(&alices.name)
        .bind(&bobs_job.job_id)
        .execute(&pool)
        .await
        .unwrap();
    let err = service
        .get_job_credentials(as_box(
            alice,
            &alices.name,
            GetJobCredentialsRequest {
                r#box: alices.name.clone(),
                job_id: bobs_job.job_id.clone(),
                attempt: 1,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert_eq!(err.message(), fleet_proto::ERR_LEASE_MISMATCH);
    let mut shared = Request::new(ClaimJobRequest {
        r#box: alices.name.clone(),
    });
    shared.extensions_mut().insert(ClientAddr(None));
    let err = service.claim_job(shared).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    assert_eq!(err.message(), OWN_BOX_NEEDS_BOX_TOKEN);
}

#[sqlx::test]
async fn another_box_cannot_repin_a_reported_login(pool: PgPool) {
    let service = service(&pool).await;
    let store = Store::new(pool.clone());
    let alice = user(&pool, "alice").await;
    let first = FakeFleetd::enrol(&service, alice).await;
    let second = FakeFleetd::enrol(&service, alice).await;
    ready_login(&pool, alice, "work", &first.name).await;
    let err = Logins::new(pool.clone())
        .report(
            alice,
            &second.name,
            &LoginName::new("work").unwrap(),
            LoginStateKind::Ready,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(err, fleet_server::cred::logins::LoginError::NameTaken);
    let pin: String = sqlx::query_scalar("SELECT login_box FROM credentials WHERE label = 'work'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(pin, first.name);
    ready_login(&pool, alice, "work", &first.name).await;
    store
        .submit_job_for(Some(alice), &job("a", "work"))
        .await
        .unwrap();
}

#[sqlx::test]
async fn a_revoked_box_login_can_move_and_removal_keeps_the_pin(pool: PgPool) {
    let service = service(&pool).await;
    let alice = user(&pool, "alice").await;
    let first = FakeFleetd::enrol(&service, alice).await;
    let second = FakeFleetd::enrol(&service, alice).await;
    ready_login(&pool, alice, "work", &first.name).await;
    service
        .remove_own_box(as_user(
            alice,
            RemoveOwnBoxRequest {
                box_name: first.name.clone(),
            },
        ))
        .await
        .unwrap();
    let pin: String = sqlx::query_scalar("SELECT login_box FROM credentials WHERE label = 'work'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(pin, first.name);
    ready_login(&pool, alice, "work", &second.name).await;
    let pin: String = sqlx::query_scalar("SELECT login_box FROM credentials WHERE label = 'work'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(pin, second.name);
}
