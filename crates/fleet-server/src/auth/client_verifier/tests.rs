//! Tests of the client token verifier, its key refresh and the HTTPS key source.

use std::collections::VecDeque;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use hyper::header::HeaderValue;
use jsonwebtoken::{EncodingKey, Header};
use serde_json::{Value, json};

use super::*;

const NOW: u64 = 1_800_000_000;
const ISS: &str = "https://kubernetes.default.svc.cluster.local";
const SUB: &str = "system:serviceaccount:fleet:fleet-poc";

struct Fixed(u64);

impl Clock for Fixed {
    fn now_unix(&self) -> u64 {
        self.0
    }
}

struct StaticKeys {
    replies: StdMutex<VecDeque<Result<Vec<u8>, KeySourceError>>>,
    calls: AtomicUsize,
}

impl StaticKeys {
    fn new(replies: Vec<Result<Vec<u8>, KeySourceError>>) -> Self {
        Self {
            replies: StdMutex::new(replies.into()),
            calls: AtomicUsize::new(0),
        }
    }
}

impl KeySource for Arc<StaticKeys> {
    fn fetch(&self) -> impl Future<Output = Result<Vec<u8>, KeySourceError>> + Send {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut replies = self.replies.lock().unwrap();
        let reply = if replies.len() > 1 {
            replies.pop_front().unwrap()
        } else {
            replies.front().cloned().unwrap()
        };
        std::future::ready(reply)
    }
}

struct Signer {
    alg: Algorithm,
    kid: String,
    enc: EncodingKey,
    jwk: Jwk,
}

fn ec(kid: &str, alg: Algorithm) -> Signer {
    let curve = if alg == Algorithm::ES384 {
        &rcgen::PKCS_ECDSA_P384_SHA384
    } else {
        &rcgen::PKCS_ECDSA_P256_SHA256
    };
    let pair = rcgen::KeyPair::generate_for(curve).unwrap();
    signer(kid, alg, EncodingKey::from_ec_der(&pair.serialize_der()))
}

fn rsa(kid: &str) -> Signer {
    let key = openssl::rsa::Rsa::generate(2048).unwrap();
    let der = key.private_key_to_der().unwrap();
    signer(kid, Algorithm::RS256, EncodingKey::from_rsa_der(&der))
}

fn signer(kid: &str, alg: Algorithm, enc: EncodingKey) -> Signer {
    let mut jwk = Jwk::from_encoding_key(&enc, alg).unwrap();
    jwk.common.key_id = Some(kid.to_owned());
    Signer {
        alg,
        kid: kid.to_owned(),
        enc,
        jwk,
    }
}

fn jwks(keys: &[&Signer]) -> Vec<u8> {
    let keys: Vec<&Jwk> = keys.iter().map(|s| &s.jwk).collect();
    serde_json::to_vec(&json!({ "keys": keys })).unwrap()
}

fn claims() -> Value {
    json!({
        "iss": ISS,
        "aud": INTERNAL_AUDIENCE,
        "sub": SUB,
        "exp": NOW + 600,
        "nbf": NOW,
        "iat": NOW,
    })
}

fn with(field: &str, value: Value) -> Value {
    let mut c = claims();
    c[field] = value;
    c
}

fn without(field: &str) -> Value {
    let mut c = claims();
    c.as_object_mut().unwrap().remove(field);
    c
}

fn sign(s: &Signer, claims: &Value) -> String {
    let mut header = Header::new(s.alg);
    header.kid = Some(s.kid.clone());
    jsonwebtoken::encode(&header, claims, &s.enc).unwrap()
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn raw(header: &str, claims: &Value, sig: &[u8]) -> String {
    format!(
        "{}.{}.{}",
        b64(header.as_bytes()),
        b64(&serde_json::to_vec(claims).unwrap()),
        b64(sig)
    )
}

fn verifier(source: &Arc<StaticKeys>) -> ClientVerifier<Arc<StaticKeys>, Fixed> {
    ClientVerifier::with_clock(
        ISS.to_owned(),
        vec![ClientSubject::parse(SUB).unwrap()],
        Arc::clone(source),
        Fixed(NOW),
    )
}

fn headers(values: &[&str]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for v in values {
        map.append(CLIENT_HEADER, HeaderValue::from_str(v).unwrap());
    }
    map
}

enum Input {
    Headers(HeaderMap),
    Raw(Vec<u8>),
}

fn padded_under_cap(s: &Signer) -> String {
    let mut pad = 5000;
    loop {
        let token = sign(s, &with("pad", json!("a".repeat(pad))));
        if token.len() > MAX_CLIENT_TOKEN_BYTES {
            return sign(s, &with("pad", json!("a".repeat(pad - 4))));
        }
        pad += 4;
    }
}

#[expect(clippy::too_many_lines, reason = "one row per hostile input")]
#[tokio::test(start_paused = true)]
async fn client_token_hostile_table() {
    let es = ec("es256", Algorithm::ES256);
    let es384 = ec("es384", Algorithm::ES384);
    let rs = rsa("rs256");
    let stranger = ec("es256", Algorithm::ES256);
    let source = Arc::new(StaticKeys::new(vec![Ok(jwks(&[&es, &es384, &rs]))]));
    let v = verifier(&source);
    let good = sign(&es, &claims());

    let hs_secret = match &es.jwk.algorithm {
        AlgorithmParameters::EllipticCurve(p) => p.x.clone(),
        _ => unreachable!(),
    };
    let mut hs_header = Header::new(Algorithm::HS256);
    hs_header.kid = Some(es.kid.clone());
    let hs256 = jsonwebtoken::encode(
        &hs_header,
        &claims(),
        &EncodingKey::from_secret(hs_secret.as_bytes()).unwrap(),
    )
    .unwrap();

    let mut rs_header_es_key = Header::new(Algorithm::RS256);
    rs_header_es_key.kid = Some(es.kid.clone());
    let rs_on_es = jsonwebtoken::encode(&rs_header_es_key, &claims(), &rs.enc).unwrap();

    let mut crit_header = Header::new(Algorithm::ES256);
    crit_header.kid = Some(es.kid.clone());
    crit_header.crit = Some(vec!["b64".to_owned()]);
    crit_header.extras.insert("b64", true);
    let crit = jsonwebtoken::encode(&crit_header, &claims(), &es.enc).unwrap();

    let big = padded_under_cap(&es);
    assert!(big.len() > MAX_CLIENT_TOKEN_BYTES - 64 && big.len() <= MAX_CLIENT_TOKEN_BYTES);

    let rows: Vec<(&str, Input, Result<(), Refusal>)> = vec![
        (
            "positive control",
            Input::Headers(headers(&[&good])),
            Ok(()),
        ),
        (
            "es384 control",
            Input::Headers(headers(&[&sign(&es384, &claims())])),
            Ok(()),
        ),
        (
            "rs256 control",
            Input::Headers(headers(&[&sign(&rs, &claims())])),
            Ok(()),
        ),
        ("just under size cap", Input::Raw(big.into_bytes()), Ok(())),
        (
            "expired inside leeway",
            Input::Raw(sign(&es, &with("exp", json!(NOW - LEEWAY_SECS))).into_bytes()),
            Ok(()),
        ),
        (
            "nbf inside leeway",
            Input::Raw(sign(&es, &with("nbf", json!(NOW + LEEWAY_SECS))).into_bytes()),
            Ok(()),
        ),
        (
            "aud array with ours",
            Input::Raw(sign(&es, &with("aud", json!(["other", INTERNAL_AUDIENCE]))).into_bytes()),
            Ok(()),
        ),
        (
            "missing",
            Input::Headers(HeaderMap::new()),
            Err(Refusal::Missing),
        ),
        ("empty", Input::Raw(Vec::new()), Err(Refusal::Missing)),
        (
            "over 8 KiB",
            Input::Raw(vec![b'a'; MAX_CLIENT_TOKEN_BYTES + 1]),
            Err(Refusal::TooLarge),
        ),
        (
            "two parts",
            Input::Raw(good.rsplit_once('.').unwrap().0.as_bytes().to_vec()),
            Err(Refusal::Malformed),
        ),
        (
            "four parts",
            Input::Raw(format!("{good}.x").into_bytes()),
            Err(Refusal::Malformed),
        ),
        (
            "non-base64 header",
            Input::Raw(format!("a{good}").into_bytes()),
            Err(Refusal::Malformed),
        ),
        (
            "padded base64",
            Input::Raw(good.replacen('.', "=.", 1).into_bytes()),
            Err(Refusal::Malformed),
        ),
        (
            "alg none",
            Input::Raw(
                raw(
                    &format!(r#"{{"alg":"none","kid":"{}"}}"#, es.kid),
                    &claims(),
                    b"",
                )
                .into_bytes(),
            ),
            Err(Refusal::Algorithm),
        ),
        (
            "alg ES512",
            Input::Raw(
                raw(
                    &format!(r#"{{"alg":"ES512","kid":"{}"}}"#, es.kid),
                    &claims(),
                    b"sig",
                )
                .into_bytes(),
            ),
            Err(Refusal::Algorithm),
        ),
        (
            "HS256 with pubkey",
            Input::Raw(hs256.into_bytes()),
            Err(Refusal::Algorithm),
        ),
        (
            "RS256 header on EC key",
            Input::Raw(rs_on_es.into_bytes()),
            Err(Refusal::Algorithm),
        ),
        (
            "duplicate alg in header",
            Input::Raw(
                raw(
                    &format!(r#"{{"alg":"ES256","alg":"none","kid":"{}"}}"#, es.kid),
                    &claims(),
                    b"sig",
                )
                .into_bytes(),
            ),
            Err(Refusal::Malformed),
        ),
        (
            "signed crit header",
            Input::Raw(crit.into_bytes()),
            Err(Refusal::Malformed),
        ),
        (
            "no kid",
            Input::Raw(raw(r#"{"alg":"ES256"}"#, &claims(), b"sig").into_bytes()),
            Err(Refusal::UnknownKey),
        ),
        (
            "wrong aud",
            Input::Raw(sign(&es, &with("aud", json!("kubernetes"))).into_bytes()),
            Err(Refusal::Audience),
        ),
        (
            "aud array without ours",
            Input::Raw(sign(&es, &with("aud", json!(["a", "b"]))).into_bytes()),
            Err(Refusal::Audience),
        ),
        (
            "wrong iss",
            Input::Raw(sign(&es, &with("iss", json!("https://evil.example"))).into_bytes()),
            Err(Refusal::Issuer),
        ),
        (
            "iss array",
            Input::Raw(sign(&es, &with("iss", json!([ISS]))).into_bytes()),
            Err(Refusal::Malformed),
        ),
        (
            "expired",
            Input::Raw(sign(&es, &with("exp", json!(NOW - LEEWAY_SECS - 1))).into_bytes()),
            Err(Refusal::Expired),
        ),
        (
            "nbf future",
            Input::Raw(sign(&es, &with("nbf", json!(NOW + LEEWAY_SECS + 1))).into_bytes()),
            Err(Refusal::NotYetValid),
        ),
        (
            "no exp",
            Input::Raw(sign(&es, &without("exp")).into_bytes()),
            Err(Refusal::MissingClaim),
        ),
        (
            "no nbf",
            Input::Raw(sign(&es, &without("nbf")).into_bytes()),
            Err(Refusal::MissingClaim),
        ),
        (
            "no iss",
            Input::Raw(sign(&es, &without("iss")).into_bytes()),
            Err(Refusal::MissingClaim),
        ),
        (
            "no aud",
            Input::Raw(sign(&es, &without("aud")).into_bytes()),
            Err(Refusal::MissingClaim),
        ),
        (
            "no sub",
            Input::Raw(sign(&es, &without("sub")).into_bytes()),
            Err(Refusal::MissingClaim),
        ),
        (
            "unlisted sub",
            Input::Raw(
                sign(
                    &es,
                    &with("sub", json!("system:serviceaccount:fleet:other")),
                )
                .into_bytes(),
            ),
            Err(Refusal::Subject),
        ),
        (
            "case-variant sub",
            Input::Raw(
                sign(
                    &es,
                    &with("sub", json!("system:serviceaccount:fleet:Fleet-poc")),
                )
                .into_bytes(),
            ),
            Err(Refusal::Subject),
        ),
        (
            "other-issuer key with known kid",
            Input::Raw(sign(&stranger, &claims()).into_bytes()),
            Err(Refusal::Signature),
        ),
        (
            "unknown kid",
            Input::Raw(sign(&ec("nope", Algorithm::ES256), &claims()).into_bytes()),
            Err(Refusal::UnknownKey),
        ),
        (
            "CRLF",
            Input::Raw(format!("{good}\r\n").into_bytes()),
            Err(Refusal::Malformed),
        ),
        (
            "CRLF on unknown kid refused before key lookup",
            Input::Raw(
                format!("{}\r\n", sign(&ec("nope", Algorithm::ES256), &claims())).into_bytes(),
            ),
            Err(Refusal::Malformed),
        ),
        (
            "space",
            Input::Raw(format!("{good} ").into_bytes()),
            Err(Refusal::Malformed),
        ),
        (
            "non-ASCII",
            Input::Raw(format!("{good}\u{2028}").into_bytes()),
            Err(Refusal::Malformed),
        ),
        (
            "repeated header",
            Input::Headers(headers(&[&good, &good])),
            Err(Refusal::Repeated),
        ),
    ];
    for (name, input, want) in rows {
        let got = match input {
            Input::Headers(map) => v.verify(&map).await,
            Input::Raw(bytes) => v.verify_token(&bytes).await,
        };
        match (&got, want) {
            (Ok(subject), Ok(())) => assert_eq!(subject.as_str(), SUB, "{name}"),
            (Err(refusal), Err(want)) => assert_eq!(refusal.reason(), want.reason(), "{name}"),
            _ => panic!("{name}: got {got:?}, want {want:?}"),
        }
    }
}

#[test]
fn every_refusal_maps_to_the_fixed_unauthenticated_status() {
    let status = Refusal::Signature.status();
    assert_eq!(status.code(), tonic::Code::Unauthenticated);
    assert_eq!(status.message(), REFUSED_MESSAGE);
}

#[tokio::test(start_paused = true)]
async fn unknown_kid_refreshes_once_then_refuses() {
    let a = ec("a", Algorithm::ES256);
    let b = ec("b", Algorithm::ES256);
    let stray = ec("stray", Algorithm::ES256);
    let source = Arc::new(StaticKeys::new(vec![Ok(jwks(&[&a])), Ok(jwks(&[&a, &b]))]));
    let v = verifier(&source);
    assert!(v.verify_token(sign(&a, &claims()).as_bytes()).await.is_ok());
    assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    tokio::time::advance(REFRESH_INTERVAL + Duration::from_secs(1)).await;
    let unknown = sign(&stray, &claims());
    assert_eq!(
        v.verify_token(unknown.as_bytes()).await.err(),
        Some(Refusal::UnknownKey)
    );
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        v.verify_token(unknown.as_bytes()).await.err(),
        Some(Refusal::UnknownKey)
    );
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    assert!(v.verify_token(sign(&b, &claims()).as_bytes()).await.is_ok());
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn refresh_rate_capped() {
    let a = ec("a", Algorithm::ES256);
    let b = ec("b", Algorithm::ES256);
    let source = Arc::new(StaticKeys::new(vec![Ok(jwks(&[&a])), Ok(jwks(&[&a, &b]))]));
    let v = verifier(&source);
    assert!(v.verify_token(sign(&a, &claims()).as_bytes()).await.is_ok());
    let rotated = sign(&b, &claims());
    assert_eq!(
        v.verify_token(rotated.as_bytes()).await.err(),
        Some(Refusal::UnknownKey)
    );
    assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    tokio::time::advance(
        REFRESH_INTERVAL
            .checked_sub(Duration::from_secs(1))
            .unwrap(),
    )
    .await;
    assert_eq!(
        v.verify_token(rotated.as_bytes()).await.err(),
        Some(Refusal::UnknownKey)
    );
    assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(v.verify_token(rotated.as_bytes()).await.is_ok());
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn failed_refresh_keeps_last_good_keys() {
    let a = ec("a", Algorithm::ES256);
    let stray = ec("stray", Algorithm::ES256);
    let source = Arc::new(StaticKeys::new(vec![
        Ok(jwks(&[&a])),
        Err(KeySourceError::Unavailable),
        Ok(b"{\"keys\":[]}".to_vec()),
    ]));
    let v = verifier(&source);
    let good = sign(&a, &claims());
    assert!(v.verify_token(good.as_bytes()).await.is_ok());
    for calls in [2, 3] {
        tokio::time::advance(REFRESH_INTERVAL).await;
        let unknown = sign(&stray, &claims());
        assert_eq!(
            v.verify_token(unknown.as_bytes()).await.err(),
            Some(Refusal::UnknownKey)
        );
        assert_eq!(source.calls.load(Ordering::SeqCst), calls);
        assert!(v.verify_token(good.as_bytes()).await.is_ok());
    }
}

#[tokio::test(start_paused = true)]
async fn jwks_key_count_capped() {
    let a = ec("a", Algorithm::ES256);
    let filler: Vec<Signer> = (0..MAX_JWKS_KEYS)
        .map(|i| signer(&format!("k{i}"), Algorithm::ES256, a.enc.clone()))
        .collect();
    let at_cap: Vec<&Signer> = filler.iter().collect();
    assert_eq!(
        parse_jwks(&jwks(&at_cap)).map(|s| s.len()),
        Ok(MAX_JWKS_KEYS)
    );
    let mut over: Vec<&Signer> = filler.iter().collect();
    let b = ec("b", Algorithm::ES256);
    over.push(&b);
    assert_eq!(
        parse_jwks(&jwks(&over)).map(|s| s.len()),
        Err(KeySourceError::TooManyKeys)
    );

    let source = Arc::new(StaticKeys::new(vec![Ok(jwks(&[&a])), Ok(jwks(&over))]));
    let v = verifier(&source);
    assert!(v.verify_token(sign(&a, &claims()).as_bytes()).await.is_ok());
    tokio::time::advance(REFRESH_INTERVAL).await;
    assert_eq!(
        v.verify_token(sign(&b, &claims()).as_bytes()).await.err(),
        Some(Refusal::UnknownKey)
    );
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    assert!(v.verify_token(sign(&a, &claims()).as_bytes()).await.is_ok());
}

#[test]
fn jwks_parse_skips_unusable_keys_and_refuses_bad_sets() {
    let a = ec("a", Algorithm::ES256);
    let mut enc_use = ec("enc", Algorithm::ES256).jwk;
    enc_use.common.public_key_use = Some(PublicKeyUse::Encryption);
    let mut wrong_alg = ec("wrong", Algorithm::ES256).jwk;
    wrong_alg.common.key_algorithm = Some(KeyAlgorithm::ES384);
    let mut no_kid = ec("x", Algorithm::ES256).jwk;
    no_kid.common.key_id = None;
    let body = serde_json::to_vec(&json!({ "keys": [a.jwk, enc_use, wrong_alg, no_kid,
        {"kty": "oct", "k": "c2VjcmV0", "kid": "hmac"}] }))
    .unwrap();
    let set = parse_jwks(&body).unwrap();
    assert_eq!(set.len(), 1);
    assert!(set.0.contains_key("a"));

    let dup = jwks(&[&a, &a]);
    assert_eq!(parse_jwks(&dup).err(), Some(KeySourceError::Invalid));
    assert_eq!(
        parse_jwks(b"{\"keys\":[]}").err(),
        Some(KeySourceError::Invalid)
    );
    assert_eq!(parse_jwks(b"[]").err(), Some(KeySourceError::Invalid));
    let mut big = jwks(&[&a]);
    big.resize(MAX_JWKS_BYTES + 1, b' ');
    assert_eq!(parse_jwks(&big).err(), Some(KeySourceError::TooLarge));
    big.truncate(MAX_JWKS_BYTES);
    assert_eq!(parse_jwks(&big).map(|s| s.len()), Ok(1));
}

mod https {
    use std::path::PathBuf;

    use rustls::ServerConfig;
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use url::Url;

    use super::*;

    struct Server {
        url: Url,
        ca_pem: String,
        seen: Arc<StdMutex<Vec<String>>>,
    }

    async fn serve(body: Vec<u8>) -> Server {
        serve_status("200 OK", body).await
    }

    async fn serve_status(status: &'static str, body: Vec<u8>) -> Server {
        serve_with(move |_| status, body).await
    }

    fn admits_jwk_set(request: &str) -> bool {
        let accept = request
            .split("\r\n")
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("accept"))
            .map_or("", |(_, value)| value.trim());
        let accept = if accept.is_empty() { "*/*" } else { accept };
        accept
            .split(',')
            .map(|range| range.split(';').next().unwrap_or("").trim())
            .any(|range| range == "*/*" || range == "application/jwk-set+json")
    }

    fn api_server_status(request: &str) -> &'static str {
        if admits_jwk_set(request) {
            "200 OK"
        } else {
            "406 Not Acceptable"
        }
    }

    async fn serve_with(
        status: impl Fn(&str) -> &'static str + Send + Sync + Clone + 'static,
        body: Vec<u8>,
    ) -> Server {
        let key = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
        let der = key.cert.der().clone();
        let signing =
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()));
        let config =
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![der], signing)
                .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (acceptor, body, log, status) = (
                    acceptor.clone(),
                    body.clone(),
                    Arc::clone(&log),
                    status.clone(),
                );
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = vec![0_u8; 8192];
                    let n = tls.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let status = status(&request);
                    log.lock().unwrap().push(request);
                    let mut reply = format!(
                        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    reply.extend_from_slice(&body);
                    let _ = tls.write_all(&reply).await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        Server {
            url: Url::parse(&format!("https://127.0.0.1:{port}/openid/v1/jwks")).unwrap(),
            ca_pem: key.cert.pem(),
            seen,
        }
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir =
                std::env::temp_dir().join(format!("fleet-jwks-{}-{nanos}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn source(server: &Server, dir: &Scratch, token: &str) -> HttpsJwks {
        let (ca, tok) = (dir.0.join("ca.crt"), dir.0.join("token"));
        std::fs::write(&ca, &server.ca_pem).unwrap();
        std::fs::write(&tok, token).unwrap();
        HttpsJwks::with_paths(server.url.clone(), ca, tok)
    }

    fn padded(len: usize) -> Vec<u8> {
        let mut body = jwks(&[&ec("a", Algorithm::ES256)]);
        body.resize(len, b' ');
        body
    }

    #[tokio::test]
    async fn oversize_jwks_refused() {
        let dir = Scratch::new();
        let over = serve(padded(MAX_JWKS_BYTES + 1)).await;
        assert_eq!(
            source(&over, &dir, "t").fetch().await,
            Err(KeySourceError::TooLarge)
        );
        let at = serve(padded(MAX_JWKS_BYTES)).await;
        let body = source(&at, &dir, "t").fetch().await.unwrap();
        assert_eq!(body.len(), MAX_JWKS_BYTES);
        assert_eq!(parse_jwks(&body).map(|s| s.len()), Ok(1));
    }

    #[tokio::test]
    async fn https_jwks_rereads_its_token_and_trusts_only_the_ca() {
        let dir = Scratch::new();
        let server = serve(padded(100)).await;
        let src = source(&server, &dir, "first\n");
        src.fetch().await.unwrap();
        std::fs::write(dir.0.join("token"), "second").unwrap();
        src.fetch().await.unwrap();
        let seen = server.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].starts_with("GET /openid/v1/jwks HTTP/1.1\r\n"));
        assert!(seen[0].contains("authorization: Bearer first\r\n"));
        assert!(seen[0].contains("accept: application/jwk-set+json, application/json\r\n"));
        assert!(seen[1].contains("authorization: Bearer second\r\n"));

        let other = serve(padded(100)).await;
        let _ = source(&server, &dir, "t");
        let wrong_ca =
            HttpsJwks::with_paths(other.url.clone(), dir.0.join("ca.crt"), dir.0.join("token"));
        assert_eq!(wrong_ca.fetch().await, Err(KeySourceError::Unavailable));

        std::fs::write(dir.0.join("ca.crt"), "not pem").unwrap();
        let no_ca = HttpsJwks::with_paths(
            server.url.clone(),
            dir.0.join("ca.crt"),
            dir.0.join("token"),
        );
        assert_eq!(no_ca.fetch().await, Err(KeySourceError::Ca));
        let no_token = HttpsJwks::with_paths(
            server.url.clone(),
            dir.0.join("ca.crt"),
            dir.0.join("missing"),
        );
        assert_eq!(no_token.fetch().await, Err(KeySourceError::Credential));
    }

    #[test]
    fn api_server_fake_negotiates_like_the_api_server() {
        for accept in [
            "application/jwk-set+json",
            "*/*",
            "",
            "application/jwk-set+json; q=0.9",
            "text/plain, application/jwk-set+json",
        ] {
            let request = format!("GET / HTTP/1.1\r\nAccept: {accept}\r\n\r\n");
            assert_eq!(api_server_status(&request), "200 OK", "{accept}");
        }
        assert_eq!(api_server_status("GET / HTTP/1.1\r\n\r\n"), "200 OK");
        for accept in [
            "application/json",
            "application/*",
            "text/plain",
            "application/jwk+json",
            "Application/JWK-Set+JSON",
        ] {
            let request = format!("GET / HTTP/1.1\r\nAccept: {accept}\r\n\r\n");
            assert_eq!(
                api_server_status(&request),
                "406 Not Acceptable",
                "{accept}"
            );
        }
    }

    #[tokio::test]
    async fn https_jwks_accept_satisfies_the_api_server() {
        let dir = Scratch::new();
        let server = serve_with(api_server_status, padded(100)).await;
        assert_eq!(
            source(&server, &dir, "t").fetch().await.map(|b| b.len()),
            Ok(100)
        );
    }

    #[tokio::test]
    async fn https_jwks_refuses_a_non_200_reply() {
        let dir = Scratch::new();
        let denied = serve_status("403 Forbidden", padded(100)).await;
        assert_eq!(
            source(&denied, &dir, "t").fetch().await,
            Err(KeySourceError::Status)
        );
        let ok = serve(padded(100)).await;
        assert_eq!(
            source(&ok, &dir, "t").fetch().await.map(|b| b.len()),
            Ok(100)
        );
    }
}
