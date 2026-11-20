//! The enrolment token verifier (ADR-0089): audience, exact subject and the bound-pod claims,
//! against a fake key source.

#![expect(clippy::unwrap_used, reason = "test code asserts by panicking")]

use std::sync::Arc;

use fleet_server::auth::client_verifier::{
    CLIENT_HEADER, ClientVerifier, Clock, KeySource, KeySourceError, Refusal, TokenVerifier,
};
use fleet_server::auth::enrol_verifier::{ENROL_AUDIENCE, ENROL_SUBJECT, EnrolVerifier};
use fleet_server::config::{ClientSubject, INTERNAL_AUDIENCE};
use hyper::header::{HeaderMap, HeaderValue};
use jsonwebtoken::jwk::Jwk;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};

const NOW: u64 = 1_800_000_000;
const ISS: &str = "https://kubernetes.default.svc.cluster.local";
const UID: &str = "3f2b8c1e-9d4a-4e6f-8a1b-0c2d3e4f5a6b";

struct Fixed;

impl Clock for Fixed {
    fn now_unix(&self) -> u64 {
        NOW
    }
}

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

fn kube() -> Value {
    json!({
        "namespace": "fleet-boxes",
        "pod": { "name": "sbx-1-pod", "uid": UID },
        "serviceaccount": { "name": "fleet-box", "uid": "11111111-2222-3333-4444-555555555555" },
        "node": { "name": "n", "uid": "x" },
    })
}

fn claims() -> Value {
    json!({
        "iss": ISS,
        "aud": [ENROL_AUDIENCE],
        "sub": ENROL_SUBJECT,
        "exp": NOW + 600,
        "nbf": NOW,
        "iat": NOW,
        "kubernetes.io": kube(),
    })
}

fn sign(signer: &Signer, claims: &Value) -> String {
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("k1".to_owned());
    jsonwebtoken::encode(&header, claims, &signer.enc).unwrap()
}

fn with_kube(edit: impl FnOnce(&mut Value)) -> Value {
    let mut c = claims();
    edit(c.get_mut("kubernetes.io").unwrap());
    c
}

fn verifier(signer: &Signer) -> EnrolVerifier<Keys, Fixed> {
    let body = serde_json::to_vec(&json!({ "keys": [&signer.jwk] })).unwrap();
    EnrolVerifier::new(Arc::new(TokenVerifier::new(
        ISS.to_owned(),
        Keys(body),
        Fixed,
    )))
}

async fn verdict(claims: &Value) -> Result<(String, String), Refusal> {
    let s = signer();
    let token = sign(&s, claims);
    verifier(&s)
        .verify_token(token.as_bytes())
        .await
        .map(|pod| (pod.name.as_str().to_owned(), pod.uid.as_str().to_owned()))
}

#[tokio::test]
async fn a_valid_token_yields_its_bound_pod() {
    assert_eq!(
        verdict(&claims()).await,
        Ok(("sbx-1-pod".to_owned(), UID.to_owned()))
    );
    let mut single = claims();
    single["aud"] = json!(ENROL_AUDIENCE);
    assert!(verdict(&single).await.is_ok());
}

#[tokio::test]
async fn the_header_form_is_checked_for_a_missing_and_a_repeated_header() {
    let s = signer();
    let v = verifier(&s);
    let token = sign(&s, &claims());
    let mut headers = HeaderMap::new();
    assert_eq!(v.verify(&headers).await, Err(Refusal::Missing));
    headers.append(CLIENT_HEADER, HeaderValue::from_str(&token).unwrap());
    assert!(v.verify(&headers).await.is_ok());
    headers.append(CLIENT_HEADER, HeaderValue::from_str(&token).unwrap());
    assert_eq!(v.verify(&headers).await, Err(Refusal::Repeated));
}

#[tokio::test]
async fn audience_must_be_exactly_the_enrol_audience() {
    for (aud, expected) in [
        (json!(INTERNAL_AUDIENCE), Refusal::Audience),
        (json!([INTERNAL_AUDIENCE]), Refusal::Audience),
        (json!("other"), Refusal::Audience),
        (
            json!([ENROL_AUDIENCE, INTERNAL_AUDIENCE]),
            Refusal::Audience,
        ),
        (json!([ENROL_AUDIENCE, ENROL_AUDIENCE]), Refusal::Audience),
        (
            json!([ENROL_AUDIENCE, "https://kubernetes.default.svc"]),
            Refusal::Audience,
        ),
    ] {
        let mut c = claims();
        c["aud"] = aud.clone();
        assert_eq!(verdict(&c).await.unwrap_err(), expected, "{aud}");
    }
}

#[tokio::test]
async fn the_subject_is_matched_exactly() {
    for sub in [
        "system:serviceaccount:fleet-boxes:other",
        "system:serviceaccount:other:fleet-box",
        "system:serviceaccount:fleet-boxes:fleet-box ",
        "system:serviceaccount:fleet-boxes:fleet-box\n",
        "system:serviceaccount:fleet-boxes:FLEET-BOX",
        "system:serviceaccount:fleet-boxes:fleet-box:x",
        "",
    ] {
        let mut c = claims();
        c["sub"] = json!(sub);
        assert_eq!(verdict(&c).await.unwrap_err(), Refusal::Subject, "{sub:?}");
    }
}

#[tokio::test]
async fn a_token_without_a_pod_claim_is_refused() {
    let mut no_kube = claims();
    no_kube.as_object_mut().unwrap().remove("kubernetes.io");
    assert_eq!(verdict(&no_kube).await.unwrap_err(), Refusal::PodClaim);
    let edits: Vec<fn(&mut Value)> = vec![
        |k| {
            k.as_object_mut().unwrap().remove("pod");
        },
        |k| k["pod"] = json!({}),
        |k| k["pod"] = json!({ "name": "sbx-1-pod" }),
        |k| k["pod"] = json!({ "uid": UID }),
        |k| k["pod"] = json!("sbx-1-pod"),
        |k| k["pod"] = json!(null),
        |k| k["pod"] = json!({ "name": 7, "uid": UID }),
        |k| k["pod"] = json!({ "name": "sbx-1-pod", "uid": 7 }),
        |k| k["pod"] = json!({ "name": ["a"], "uid": UID }),
        |k| k["pod"] = json!({ "name": "sbx-1-pod", "uid": "" }),
        |k| k["pod"] = json!({ "name": "", "uid": UID }),
        |k| k["pod"] = json!({ "name": "sbx-1-pod", "uid": "a".repeat(65) }),
        |k| k["pod"] = json!({ "name": "a".repeat(254), "uid": UID }),
        |k| k["pod"] = json!({ "name": "sbx-1-pod", "uid": "a\nb" }),
        |k| k["pod"] = json!({ "name": "sbx-1-pod\r\n", "uid": UID }),
        |k| k["pod"] = json!({ "name": "sbx-1-pod", "uid": "a\u{0}b" }),
        |k| k["pod"] = json!({ "name": "sbx-1-pod", "uid": "a\u{2028}b" }),
        |k| k["pod"] = json!({ "name": "Sbx", "uid": UID }),
        |k| k["pod"] = json!({ "name": "sbx-1-pod", "uid": "a b" }),
        |k| k["pod"] = json!({ "name": "sbx-1-pod", "uid": "\u{ff11}" }),
        |k| *k = json!("fleet-boxes"),
        |k| *k = json!([]),
        |k| k["namespace"] = json!(1),
    ];
    for edit in edits {
        let c = with_kube(edit);
        assert_eq!(
            verdict(&c).await.unwrap_err(),
            Refusal::PodClaim,
            "{}",
            c["kubernetes.io"]
        );
    }
}

#[tokio::test]
async fn the_namespace_and_service_account_claims_must_match() {
    let edits: Vec<fn(&mut Value)> = vec![
        |k| k["namespace"] = json!("default"),
        |k| k["namespace"] = json!("fleet-boxes "),
        |k| k["namespace"] = json!("Fleet-Boxes"),
        |k| {
            k.as_object_mut().unwrap().remove("namespace");
        },
        |k| k["serviceaccount"] = json!({ "name": "fleet-ui" }),
        |k| k["serviceaccount"] = json!({}),
        |k| {
            k.as_object_mut().unwrap().remove("serviceaccount");
        },
    ];
    for edit in edits {
        let c = with_kube(edit);
        assert_eq!(
            verdict(&c).await.unwrap_err(),
            Refusal::Workload,
            "{}",
            c["kubernetes.io"]
        );
    }
}

#[tokio::test]
async fn registered_claims_are_still_enforced() {
    let mut expired = claims();
    expired["exp"] = json!(NOW - 31);
    assert_eq!(verdict(&expired).await.unwrap_err(), Refusal::Expired);
    let mut early = claims();
    early["nbf"] = json!(NOW + 31);
    assert_eq!(verdict(&early).await.unwrap_err(), Refusal::NotYetValid);
    let mut issuer = claims();
    issuer["iss"] = json!("https://elsewhere.example");
    assert_eq!(verdict(&issuer).await.unwrap_err(), Refusal::Issuer);
    let s = signer();
    let stranger = signer();
    let token = sign(&stranger, &claims());
    assert_eq!(
        verifier(&s)
            .verify_token(token.as_bytes())
            .await
            .unwrap_err(),
        Refusal::Signature
    );
}

#[tokio::test]
async fn an_internal_token_is_not_an_enrol_token_and_the_reverse() {
    let s = signer();
    let body = serde_json::to_vec(&json!({ "keys": [&s.jwk] })).unwrap();
    let core = Arc::new(TokenVerifier::new(ISS.to_owned(), Keys(body), Fixed));
    let enrol = EnrolVerifier::new(Arc::clone(&core));
    let internal =
        ClientVerifier::with_core(core, vec![ClientSubject::parse(ENROL_SUBJECT).unwrap()]);
    let enrol_token = sign(&s, &claims());
    let mut internal_claims = claims();
    internal_claims["aud"] = json!(INTERNAL_AUDIENCE);
    let internal_token = sign(&s, &internal_claims);
    assert!(enrol.verify_token(enrol_token.as_bytes()).await.is_ok());
    assert_eq!(
        enrol
            .verify_token(internal_token.as_bytes())
            .await
            .unwrap_err(),
        Refusal::Audience
    );
    assert!(
        internal
            .verify_token(internal_token.as_bytes())
            .await
            .is_ok()
    );
    assert_eq!(
        internal
            .verify_token(enrol_token.as_bytes())
            .await
            .unwrap_err(),
        Refusal::Audience
    );
}

#[tokio::test]
async fn refusal_text_names_no_token_part() {
    for refusal in [Refusal::PodClaim, Refusal::Workload] {
        assert!(!refusal.reason().contains(UID));
        assert_eq!(refusal.status().message(), "client identity refused");
    }
}
