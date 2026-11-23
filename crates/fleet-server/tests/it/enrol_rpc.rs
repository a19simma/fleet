//! `EnrolBox` over a real tonic server on the enrolment listener (ADR-0089): the projected
//! token is verified with a fake key source, the exchange runs against Postgres, and no other
//! RPC is served. The tests need a Postgres superuser URL in `DATABASE_URL` and live in their
//! own binary because each binds sockets.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::net::SocketAddr;
use std::sync::Arc;

use fleet_proto::v1::enrol_service_client::EnrolServiceClient;
use fleet_proto::v1::fleet_session_client::FleetSessionClient;
use fleet_proto::v1::{EnrolBoxRequest, GetSessionRequest};
use fleet_proto::{ENROL_REFUSAL_HEADER, EnrolRefusal};
use fleet_server::auth::client_verifier::{
    CLIENT_HEADER, KeySource, KeySourceError, SystemClock, TokenVerifier,
};
use fleet_server::auth::enrol_verifier::{ENROL_AUDIENCE, ENROL_SUBJECT, EnrolVerifier};
use fleet_server::cred::admin::{AdminCommand, run};
use fleet_server::cred::users::{EnrolTtl, Users};
use fleet_server::managed_box::{ManagedBoxState, ManagedBoxes, PodName, PodUid};
use fleet_server::service::{
    ENROL_RATE_LIMITED_MESSAGE, ENROL_REFUSED_MESSAGE, EnrolHandler, MAX_PRESENTED_TOKEN_BYTES,
    serve_enrol,
};
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};
use sqlx::PgPool;
use tonic::metadata::MetadataValue;
use tonic::transport::server::TcpIncoming;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

const ISS: &str = "https://kubernetes.default.svc.cluster.local";
const POD: &str = "sbx-test-pod";
const UID: &str = "3f2b8c1e-9d4a-4e6f-8a1b-0c2d3e4f5a6b";

struct Keys(Vec<u8>);

impl KeySource for Keys {
    fn fetch(&self) -> impl Future<Output = Result<Vec<u8>, KeySourceError>> + Send {
        std::future::ready(Ok(self.0.clone()))
    }
}

struct Signer {
    enc: EncodingKey,
    jwk: Jwk,
}

fn signer() -> Signer {
    let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let enc = EncodingKey::from_ec_der(&pair.serialize_der());
    let mut jwk = Jwk::from_encoding_key(&enc, Algorithm::ES256).unwrap();
    jwk.common.key_id = Some("k1".to_owned());
    Signer { enc, jwk }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn claims(pod: &str, uid: &str) -> Value {
    json!({
        "iss": ISS,
        "aud": [ENROL_AUDIENCE],
        "sub": ENROL_SUBJECT,
        "exp": now() + 600,
        "nbf": now(),
        "iat": now(),
        "kubernetes.io": {
            "namespace": "fleet-boxes",
            "pod": { "name": pod, "uid": uid },
            "serviceaccount": { "name": "fleet-box", "uid": "11111111-2222-3333-4444-555555555555" },
        },
    })
}

struct Rig {
    addr: SocketAddr,
    signer: Signer,
    users: Users,
    boxes: ManagedBoxes,
    pool: PgPool,
    owner: i64,
}

async fn start(pool: PgPool) -> Rig {
    start_with(pool, None).await
}

async fn start_with(pool: PgPool, limit: Option<(u32, u32, std::time::Duration)>) -> Rig {
    fleet_server::store::Store::new(pool.clone())
        .migrate()
        .await
        .unwrap();
    let signer = signer();
    let body = serde_json::to_vec(&json!({ "keys": [&signer.jwk] })).unwrap();
    let users = Users::new(pool.clone());
    let verifier = EnrolVerifier::new(Arc::new(TokenVerifier::new(
        ISS.to_owned(),
        Keys(body),
        SystemClock,
    )));
    let mut handler = EnrolHandler::new(users.clone(), Arc::new(verifier), EnrolTtl::default());
    if let Some((pod_max, anon_max, window)) = limit {
        handler = handler.with_rate_limits(pod_max, anon_max, window);
    }
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = incoming.local_addr().unwrap();
    tokio::spawn(serve_enrol(handler, incoming, std::future::pending()));
    let owner = run(&pool, &AdminCommand::CreateUser("alice".into()), "op")
        .await
        .unwrap()
        .user_id;
    Rig {
        addr,
        signer,
        users,
        boxes: ManagedBoxes::new(pool.clone()),
        pool,
        owner,
    }
}

impl Rig {
    async fn channel(&self) -> Channel {
        Endpoint::from_shared(format!("http://{}", self.addr))
            .unwrap()
            .connect()
            .await
            .unwrap()
    }

    async fn starting(&self) -> i64 {
        let row = self.boxes.create(self.owner, None).await.unwrap();
        self.boxes
            .record_pod(
                row.id,
                &PodName::new(POD).unwrap(),
                &PodUid::new(UID).unwrap(),
            )
            .await
            .unwrap();
        row.id
    }

    fn sign(&self, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some("k1".to_owned());
        jsonwebtoken::encode(&header, claims, &self.signer.enc).unwrap()
    }

    async fn enrol(
        &self,
        projected: Option<&str>,
        box_token: Option<&str>,
    ) -> Result<fleet_proto::v1::EnrolBoxResponse, Status> {
        let mut request = Request::new(EnrolBoxRequest {
            box_token: box_token.map(str::to_owned),
        });
        if let Some(projected) = projected {
            request
                .metadata_mut()
                .insert(CLIENT_HEADER, MetadataValue::try_from(projected).unwrap());
        }
        EnrolServiceClient::new(self.channel().await)
            .enrol_box(request)
            .await
            .map(tonic::Response::into_inner)
    }

    async fn enrol_as_pod(
        &self,
        box_token: Option<&str>,
    ) -> Result<fleet_proto::v1::EnrolBoxResponse, Status> {
        let token = self.sign(&claims(POD, UID));
        self.enrol(Some(&token), box_token).await
    }

    async fn audit_reasons(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT reason FROM box_enrol_audit ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }
}

fn assert_refused(result: Result<fleet_proto::v1::EnrolBoxResponse, Status>) {
    let status = result.err().unwrap();
    assert_eq!(status.code(), Code::Unauthenticated);
    assert_eq!(status.message(), ENROL_REFUSED_MESSAGE);
}

#[sqlx::test]
async fn a_valid_projected_token_enrols_a_starting_box(pool: PgPool) {
    let rig = start(pool).await;
    let id = rig.starting().await;
    let reply = rig.enrol_as_pod(None).await.unwrap();
    let stored = rig.boxes.get(id).await.unwrap().unwrap().name;
    assert_eq!(reply.box_name, stored.as_str());
    assert!(reply.box_token.starts_with("fbx_"));
    let ttl = reply.expires_at_unix - i64::try_from(now()).unwrap();
    assert!((24 * 3600 - 120..=24 * 3600 + 120).contains(&ttl), "{ttl}");
    let owner = rig
        .users
        .resolve_box_token(reply.box_token.as_bytes())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owner.user_id, rig.owner);
    assert_eq!(owner.box_name, reply.box_name);
    assert_eq!(
        rig.boxes.get(id).await.unwrap().unwrap().state,
        ManagedBoxState::Ready
    );
}

#[sqlx::test]
async fn a_token_for_the_wrong_audience_or_subject_is_refused(pool: PgPool) {
    let rig = start(pool).await;
    let id = rig.starting().await;
    let mut wrong_aud = claims(POD, UID);
    wrong_aud["aud"] = json!("fleet-server");
    let mut extra_aud = claims(POD, UID);
    extra_aud["aud"] = json!([ENROL_AUDIENCE, "fleet-server"]);
    let mut wrong_sub = claims(POD, UID);
    wrong_sub["sub"] = json!("system:serviceaccount:fleet-boxes:other");
    let mut wrong_ns = claims(POD, UID);
    wrong_ns["kubernetes.io"]["namespace"] = json!("default");
    let mut no_pod = claims(POD, UID);
    no_pod.as_object_mut().unwrap().remove("kubernetes.io");
    let mut expired = claims(POD, UID);
    expired["exp"] = json!(now() - 3600);
    expired["nbf"] = json!(now() - 7200);
    for case in [wrong_aud, extra_aud, wrong_sub, wrong_ns, no_pod, expired] {
        let token = rig.sign(&case);
        assert_refused(rig.enrol(Some(&token), None).await);
    }
    let stranger = signer();
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("k1".to_owned());
    let forged = jsonwebtoken::encode(&header, &claims(POD, UID), &stranger.enc).unwrap();
    assert_refused(rig.enrol(Some(&forged), None).await);
    assert_refused(rig.enrol(None, None).await);
    assert_refused(rig.enrol(Some("not.a.jwt"), None).await);
    assert_eq!(
        rig.boxes.get(id).await.unwrap().unwrap().state,
        ManagedBoxState::Starting
    );
    assert_eq!(rig.audit_reasons().await.len(), 0);
}

#[sqlx::test]
async fn requests_over_the_global_budget_get_the_fixed_refusal(pool: PgPool) {
    let rig = start_with(pool, Some((100, 3, std::time::Duration::from_secs(3600)))).await;
    for _ in 0..3 {
        assert_refused(rig.enrol(Some("not.a.jwt"), None).await);
    }
    let status = rig.enrol(Some("not.a.jwt"), None).await.err().unwrap();
    assert_eq!(status.code(), Code::ResourceExhausted);
    assert_eq!(status.message(), ENROL_RATE_LIMITED_MESSAGE);
    assert_eq!(rig.audit_reasons().await.len(), 0);
}

#[sqlx::test]
async fn a_verified_pod_still_enrols_after_the_anonymous_bucket_is_spent(pool: PgPool) {
    let rig = start_with(pool, Some((100, 3, std::time::Duration::from_secs(3600)))).await;
    rig.starting().await;
    for _ in 0..3 {
        assert_refused(rig.enrol(Some("not.a.jwt"), None).await);
    }
    let status = rig.enrol(Some("not.a.jwt"), None).await.err().unwrap();
    assert_eq!(status.code(), Code::ResourceExhausted);
    assert!(rig.enrol_as_pod(None).await.is_ok());
}

#[sqlx::test]
async fn a_verified_pod_over_its_own_budget_is_refused(pool: PgPool) {
    let rig = start_with(pool, Some((1, 100, std::time::Duration::from_secs(3600)))).await;
    rig.starting().await;
    let first = rig.enrol_as_pod(None).await.unwrap();
    let status = rig
        .enrol_as_pod(Some(&first.box_token))
        .await
        .err()
        .unwrap();
    assert_eq!(status.code(), Code::ResourceExhausted);
    assert_eq!(status.message(), ENROL_RATE_LIMITED_MESSAGE);
}

#[sqlx::test]
async fn a_pod_that_is_not_recorded_is_refused(pool: PgPool) {
    let rig = start(pool).await;
    rig.starting().await;
    let wrong_uid = rig.sign(&claims(POD, "7a1d2c3b-0e9f-4a8b-9c7d-6e5f4a3b2c1d"));
    assert_refused(rig.enrol(Some(&wrong_uid), None).await);
    let wrong_name = rig.sign(&claims("another-pod", UID));
    assert_refused(rig.enrol(Some(&wrong_name), None).await);
    assert_eq!(rig.audit_reasons().await, ["no_such_pod", "pod_mismatch"]);
}

#[sqlx::test]
async fn renewal_needs_the_current_box_token(pool: PgPool) {
    let rig = start(pool).await;
    rig.starting().await;
    let first = rig.enrol_as_pod(None).await.unwrap();
    assert_refused(rig.enrol_as_pod(None).await);
    let wrong = format!("fbx_{}", "0".repeat(64));
    assert_refused(rig.enrol_as_pod(Some(&wrong)).await);
    assert_refused(rig.enrol_as_pod(Some("fbx_short")).await);
    assert_refused(
        rig.enrol_as_pod(Some(&"x".repeat(MAX_PRESENTED_TOKEN_BYTES + 1)))
            .await,
    );
    let renewed = rig.enrol_as_pod(Some(&first.box_token)).await.unwrap();
    assert_eq!(renewed.box_name, first.box_name);
    assert_ne!(renewed.box_token, first.box_token);
    assert!(
        rig.users
            .resolve_box_token(first.box_token.as_bytes())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        rig.users
            .resolve_box_token(renewed.box_token.as_bytes())
            .await
            .unwrap()
            .is_some()
    );
    assert_refused(rig.enrol_as_pod(Some(&first.box_token)).await);
}

#[sqlx::test]
async fn an_expired_box_token_cannot_renew(pool: PgPool) {
    let rig = start(pool).await;
    rig.starting().await;
    let first = rig.enrol_as_pod(None).await.unwrap();
    sqlx::query("UPDATE box_tokens SET created_at = now() - interval '2 days', expires_at = now() - interval '1 hour'")
        .execute(&rig.pool)
        .await
        .unwrap();
    assert_refused(rig.enrol_as_pod(Some(&first.box_token)).await);
}

#[sqlx::test]
async fn a_projected_token_replayed_after_the_box_is_gone_is_refused(pool: PgPool) {
    let rig = start(pool).await;
    let id = rig.starting().await;
    let first = rig.enrol_as_pod(None).await.unwrap();
    sqlx::query("UPDATE managed_box SET state = 'gone' WHERE id = $1")
        .bind(id)
        .execute(&rig.pool)
        .await
        .unwrap();
    assert_refused(rig.enrol_as_pod(None).await);
    assert_refused(rig.enrol_as_pod(Some(&first.box_token)).await);
}

#[sqlx::test]
async fn no_other_rpc_is_served_on_the_enrolment_port(pool: PgPool) {
    let rig = start(pool).await;
    let mut session = FleetSessionClient::new(rig.channel().await);
    let status = session.get_session(GetSessionRequest {}).await.unwrap_err();
    assert_eq!(status.code(), Code::Unimplemented);
}

#[sqlx::test]
async fn no_refusal_echoes_a_client_value(pool: PgPool) {
    let rig = start(pool).await;
    rig.starting().await;
    let first = rig.enrol_as_pod(None).await.unwrap();
    let marker = "ZZmarkerZZ";
    let mut hostile = claims(marker, UID);
    hostile["sub"] = json!(marker);
    let hostile = rig.sign(&hostile);
    let results = vec![
        rig.enrol(Some(&hostile), Some(marker)).await,
        rig.enrol(Some(marker), None).await,
        rig.enrol_as_pod(None).await,
        rig.enrol_as_pod(Some(&format!("fbx_{}", "1".repeat(64))))
            .await,
        rig.enrol(Some(&rig.sign(&claims(marker, UID))), None).await,
    ];
    let oversized = rig
        .enrol_as_pod(Some(&marker.repeat(MAX_PRESENTED_TOKEN_BYTES)))
        .await
        .err()
        .unwrap();
    assert_ne!(oversized.code(), Code::Ok);
    assert!(!oversized.message().contains(marker));
    for result in results {
        let status = result.err().unwrap();
        assert_eq!(status.message(), ENROL_REFUSED_MESSAGE);
        assert_eq!(status.code(), Code::Unauthenticated);
        for secret in [marker, POD, UID, first.box_token.as_str()] {
            assert!(!status.message().contains(secret));
            assert!(
                status
                    .metadata()
                    .iter()
                    .all(|entry| !format!("{entry:?}").contains(secret))
            );
        }
    }
}

fn refusal_status(result: Result<fleet_proto::v1::EnrolBoxResponse, Status>) -> Status {
    result.err().unwrap()
}

fn marker(result: Result<fleet_proto::v1::EnrolBoxResponse, Status>) -> Option<EnrolRefusal> {
    let status = refusal_status(result);
    assert_eq!(status.code(), Code::Unauthenticated);
    assert_eq!(status.message(), ENROL_REFUSED_MESSAGE);
    let marked = status
        .metadata()
        .get_all(ENROL_REFUSAL_HEADER)
        .iter()
        .count();
    let parsed = EnrolRefusal::from_status(&status);
    assert_eq!(marked, usize::from(parsed.is_some()));
    parsed
}

#[sqlx::test]
async fn a_real_refusal_carries_its_marker(pool: PgPool) {
    let rig = start(pool).await;
    let id = rig.starting().await;
    let wrong_name = rig.sign(&claims("another-pod", UID));
    assert_eq!(
        marker(rig.enrol(Some(&wrong_name), None).await),
        Some(EnrolRefusal::PodMismatch)
    );
    assert_eq!(
        marker(rig.enrol_as_pod(Some("fbx_short")).await),
        Some(EnrolRefusal::BoxTokenInvalid)
    );
    let first = rig.enrol_as_pod(None).await.unwrap();
    assert_eq!(
        marker(rig.enrol_as_pod(None).await),
        Some(EnrolRefusal::BoxTokenRequired)
    );
    let unknown = format!("fbx_{}", "0".repeat(64));
    assert_eq!(
        marker(rig.enrol_as_pod(Some(&unknown)).await),
        Some(EnrolRefusal::BoxTokenInvalid)
    );
    sqlx::query("UPDATE managed_box SET state = 'gone' WHERE id = $1")
        .bind(id)
        .execute(&rig.pool)
        .await
        .unwrap();
    assert_eq!(
        marker(rig.enrol_as_pod(Some(&first.box_token)).await),
        Some(EnrolRefusal::WrongState)
    );
}

#[sqlx::test]
async fn a_transient_or_identity_refusal_carries_no_marker(pool: PgPool) {
    let rig = start(pool).await;
    rig.starting().await;
    let unrecorded = rig.sign(&claims(POD, "7a1d2c3b-0e9f-4a8b-9c7d-6e5f4a3b2c1d"));
    assert_eq!(marker(rig.enrol(Some(&unrecorded), None).await), None);
    assert_eq!(marker(rig.enrol(Some("not.a.jwt"), None).await), None);
    assert_eq!(marker(rig.enrol(None, None).await), None);
    let mut expired = claims(POD, UID);
    expired["exp"] = json!(now() - 3600);
    expired["nbf"] = json!(now() - 7200);
    assert_eq!(
        marker(rig.enrol(Some(&rig.sign(&expired)), None).await),
        None
    );
}
