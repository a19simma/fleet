//! Verifies the Kubernetes projected `ServiceAccount` token a caller of the internal listener
//! sends in [`CLIENT_HEADER`].
//!
//! [`TokenVerifier`] checks the token locally against the API server JWKS: size and character
//! set, the JOSE header, the key by `kid`, the signature, `iss`, `aud`, `exp` and `nbf`.
//! [`ClientVerifier::verify`] adds the `sub` allowlist of the internal listener and
//! [`super::enrol_verifier::EnrolVerifier`] adds the subject and pod claims of the enrolment
//! listener. Keys come from an injected [`KeySource`]: [`HttpsJwks`] in production.
//! An unknown `kid` refreshes the keys at most once per [`REFRESH_INTERVAL`], and a failed refresh
//! keeps the last good keys.
//!
//! Every refusal maps to `UNAUTHENTICATED` with the fixed [`REFUSED_MESSAGE`]. No error, log line
//! or [`Refusal`] carries the token or any part of it.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hyper::header::HeaderMap;
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, KeyAlgorithm, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::config::{ClientSubject, INTERNAL_AUDIENCE, InternalClientConfig};

pub mod https_jwks;

pub use https_jwks::HttpsJwks;

/// Metadata header that carries the caller's token. Never `authorization`.
pub const CLIENT_HEADER: &str = "x-fleet-client";

/// Longest accepted [`CLIENT_HEADER`] value, in bytes, checked before any parsing.
pub const MAX_CLIENT_TOKEN_BYTES: usize = 8 * 1024;

/// Longest accepted JWKS body, in bytes.
pub const MAX_JWKS_BYTES: usize = 64 * 1024;

/// Most keys a JWKS may list; a longer set is refused whole.
pub const MAX_JWKS_KEYS: usize = 16;

/// Clock skew allowed on `exp` and `nbf`, in seconds.
pub const LEEWAY_SECS: u64 = 30;

/// Shortest gap between two JWKS fetches, counted from the start of the previous attempt.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// The only message a refused caller sees.
pub const REFUSED_MESSAGE: &str = "client identity refused";

/// Why a client token was refused. Logged by [`Refusal::reason`]; the caller sees only
/// [`REFUSED_MESSAGE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// No [`CLIENT_HEADER`], or an empty one.
    Missing,
    /// More than one [`CLIENT_HEADER`] value.
    Repeated,
    /// The value is longer than [`MAX_CLIENT_TOKEN_BYTES`].
    TooLarge,
    /// Not a compact JWS of base64url parts, or a part does not decode.
    Malformed,
    /// The header `alg` is not RS256, ES256 or ES384, or does not match the key.
    Algorithm,
    /// No key with the header `kid`, after the allowed refresh.
    UnknownKey,
    /// The signature does not verify.
    Signature,
    /// `exp`, `nbf`, `iss`, `aud` or `sub` is absent.
    MissingClaim,
    /// `iss` is not the configured issuer.
    Issuer,
    /// `aud` does not contain [`INTERNAL_AUDIENCE`].
    Audience,
    /// `exp` is more than [`LEEWAY_SECS`] in the past.
    Expired,
    /// `nbf` is more than [`LEEWAY_SECS`] in the future.
    NotYetValid,
    /// `sub` is not on the allowlist, by exact match.
    Subject,
    /// The `kubernetes.io` pod claims are absent, of the wrong type, empty, too long or hold a
    /// character outside the pod name and UID grammar.
    PodClaim,
    /// The token is bound to another namespace or `ServiceAccount` than the listener serves.
    Workload,
}

impl Refusal {
    /// A fixed, token-free reason for logs and tests.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Missing => "client token missing",
            Self::Repeated => "client token repeated",
            Self::TooLarge => "client token too large",
            Self::Malformed => "client token malformed",
            Self::Algorithm => "client token algorithm refused",
            Self::UnknownKey => "client token key unknown",
            Self::Signature => "client token signature invalid",
            Self::MissingClaim => "client token claim missing",
            Self::Issuer => "client token issuer refused",
            Self::Audience => "client token audience refused",
            Self::Expired => "client token expired",
            Self::NotYetValid => "client token not yet valid",
            Self::Subject => "client token subject not allowed",
            Self::PodClaim => "client token pod claim refused",
            Self::Workload => "client token workload refused",
        }
    }

    /// The gRPC status for every refusal: `UNAUTHENTICATED` with [`REFUSED_MESSAGE`].
    pub fn status(self) -> tonic::Status {
        tonic::Status::unauthenticated(REFUSED_MESSAGE)
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for Refusal {}

/// Why a JWKS fetch or parse failed. Carries no text from the network or the files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySourceError {
    /// fleet-server's own token file could not be read or is not a header value.
    Credential,
    /// The CA file could not be read or holds no certificate.
    Ca,
    /// Connect, TLS, the exchange or the body stream failed or timed out.
    Unavailable,
    /// The JWKS endpoint answered with a status other than 200.
    Status,
    /// The body is longer than [`MAX_JWKS_BYTES`].
    TooLarge,
    /// The set lists more than [`MAX_JWKS_KEYS`] keys.
    TooManyKeys,
    /// The body is not a JWKS, two keys share a `kid`, or no key is usable.
    Invalid,
}

impl KeySourceError {
    /// A fixed reason for logs and tests.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Credential => "jwks credential unreadable",
            Self::Ca => "jwks ca unreadable",
            Self::Unavailable => "jwks endpoint unavailable",
            Self::Status => "jwks endpoint refused",
            Self::TooLarge => "jwks body too large",
            Self::TooManyKeys => "jwks has too many keys",
            Self::Invalid => "jwks invalid",
        }
    }
}

impl std::fmt::Display for KeySourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}

impl std::error::Error for KeySourceError {}

/// Where the verifier gets the raw JWKS body. [`HttpsJwks`] in production; tests inject a fake.
pub trait KeySource: Send + Sync {
    /// Fetches the JWKS body, at most [`MAX_JWKS_BYTES`] long.
    fn fetch(&self) -> impl Future<Output = Result<Vec<u8>, KeySourceError>> + Send;
}

/// Unix time in seconds for the `exp` and `nbf` checks.
pub trait Clock: Send + Sync {
    /// Seconds since the Unix epoch.
    fn now_unix(&self) -> u64;
}

/// The system clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
}

struct VerifyKey {
    alg: Algorithm,
    key: DecodingKey,
}

/// A parsed JWKS: usable signing keys by `kid`.
#[derive(Default)]
pub(crate) struct KeySet(HashMap<String, Arc<VerifyKey>>);

#[cfg(test)]
impl KeySet {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

#[derive(Deserialize)]
struct RawSet {
    keys: Vec<serde_json::Value>,
}

fn key_alg(jwk: &Jwk) -> Option<Algorithm> {
    let alg = match &jwk.algorithm {
        AlgorithmParameters::RSA(_) => Algorithm::RS256,
        AlgorithmParameters::EllipticCurve(p) => match p.curve {
            EllipticCurve::P256 => Algorithm::ES256,
            EllipticCurve::P384 => Algorithm::ES384,
            _ => return None,
        },
        _ => return None,
    };
    let declared = match jwk.common.key_algorithm {
        None => alg,
        Some(KeyAlgorithm::RS256) => Algorithm::RS256,
        Some(KeyAlgorithm::ES256) => Algorithm::ES256,
        Some(KeyAlgorithm::ES384) => Algorithm::ES384,
        Some(_) => return None,
    };
    let for_signing = matches!(
        jwk.common.public_key_use,
        None | Some(PublicKeyUse::Signature)
    );
    (declared == alg && for_signing).then_some(alg)
}

/// Parses a JWKS body into the usable RS256, ES256 and ES384 keys.
///
/// Refuses the whole set when it is longer than [`MAX_JWKS_BYTES`], lists more than
/// [`MAX_JWKS_KEYS`] keys, repeats a `kid`, or has no usable key. A key without `kid`, of
/// another type or curve, or for encryption is skipped.
pub(crate) fn parse_jwks(body: &[u8]) -> Result<KeySet, KeySourceError> {
    if body.len() > MAX_JWKS_BYTES {
        return Err(KeySourceError::TooLarge);
    }
    let raw: RawSet = serde_json::from_slice(body).map_err(|_| KeySourceError::Invalid)?;
    if raw.keys.len() > MAX_JWKS_KEYS {
        return Err(KeySourceError::TooManyKeys);
    }
    let mut set = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    for value in raw.keys {
        let Ok(jwk) = serde_json::from_value::<Jwk>(value) else {
            continue;
        };
        let Some(kid) = jwk.common.key_id.clone() else {
            continue;
        };
        if !seen.insert(kid.clone()) {
            return Err(KeySourceError::Invalid);
        }
        let Some(alg) = key_alg(&jwk) else {
            continue;
        };
        let Ok(key) = DecodingKey::from_jwk(&jwk) else {
            continue;
        };
        set.insert(kid, Arc::new(VerifyKey { alg, key }));
    }
    if set.is_empty() {
        return Err(KeySourceError::Invalid);
    }
    Ok(KeySet(set))
}

#[derive(Deserialize)]
struct JoseHeader {
    alg: String,
    kid: Option<String>,
    crit: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Claims {
    exp: Option<u64>,
    nbf: Option<u64>,
    iss: Option<String>,
    sub: Option<String>,
    aud: Option<serde_json::Value>,
    #[serde(rename = "kubernetes.io")]
    kubernetes: Option<serde_json::Value>,
}

const fn token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
}

fn header_of(token: &str) -> Result<(Algorithm, String), Refusal> {
    let mut parts = token.split('.');
    let (Some(head), Some(_), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Refusal::Malformed);
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(head)
        .map_err(|_| Refusal::Malformed)?;
    let header: JoseHeader = serde_json::from_slice(&bytes).map_err(|_| Refusal::Malformed)?;
    if header.crit.is_some() {
        return Err(Refusal::Malformed);
    }
    let alg = match header.alg.as_str() {
        "RS256" => Algorithm::RS256,
        "ES256" => Algorithm::ES256,
        "ES384" => Algorithm::ES384,
        _ => return Err(Refusal::Algorithm),
    };
    let kid = header.kid.ok_or(Refusal::UnknownKey)?;
    Ok((alg, kid))
}

const fn refusal_of(kind: &ErrorKind) -> Refusal {
    match kind {
        ErrorKind::InvalidSignature => Refusal::Signature,
        ErrorKind::InvalidIssuer => Refusal::Issuer,
        ErrorKind::InvalidAudience => Refusal::Audience,
        ErrorKind::MissingRequiredClaim(_) => Refusal::MissingClaim,
        ErrorKind::InvalidAlgorithm
        | ErrorKind::InvalidAlgorithmName
        | ErrorKind::UnsupportedAlgorithm => Refusal::Algorithm,
        _ => Refusal::Malformed,
    }
}

/// What a token that passed every JOSE and registered-claim check carries.
#[derive(Debug, Clone)]
pub struct Verified {
    /// The `sub` claim.
    pub sub: String,
    /// How many audiences the `aud` claim lists. A string counts as one.
    pub audiences: usize,
    /// The `kubernetes.io` claim, when present, unparsed.
    pub kubernetes: Option<serde_json::Value>,
}

/// Verifies projected tokens against the keys from a [`KeySource`]: everything except which
/// audience and subject a listener accepts, which [`ClientVerifier`] and
/// [`super::enrol_verifier::EnrolVerifier`] add.
pub struct TokenVerifier<S, C = SystemClock> {
    source: S,
    clock: C,
    issuer: String,
    keys: RwLock<Arc<KeySet>>,
    last_fetch: Mutex<Option<Instant>>,
}

impl<S: KeySource, C: Clock> TokenVerifier<S, C> {
    /// A verifier for tokens issued by `issuer`.
    pub fn new(issuer: String, source: S, clock: C) -> Self {
        Self {
            source,
            clock,
            issuer,
            keys: RwLock::new(Arc::new(KeySet::default())),
            last_fetch: Mutex::new(None),
        }
    }

    /// Verifies the single [`CLIENT_HEADER`] in `headers` for `audience`.
    ///
    /// # Errors
    ///
    /// Returns the [`Refusal`]; map it with [`Refusal::status`].
    pub async fn verify_headers(
        &self,
        headers: &HeaderMap,
        audience: &str,
    ) -> Result<Verified, Refusal> {
        let mut values = headers.get_all(CLIENT_HEADER).iter();
        let Some(value) = values.next() else {
            return Err(Refusal::Missing);
        };
        if values.next().is_some() {
            return Err(Refusal::Repeated);
        }
        self.verify_raw(value.as_bytes(), audience).await
    }

    /// Verifies one raw token value: size, character set, JOSE header, key, signature, `iss`,
    /// that `aud` contains `audience`, `exp` and `nbf`. The caller checks `sub`.
    ///
    /// # Errors
    ///
    /// Returns the [`Refusal`].
    pub async fn verify_raw(&self, raw: &[u8], audience: &str) -> Result<Verified, Refusal> {
        if raw.is_empty() {
            return Err(Refusal::Missing);
        }
        if raw.len() > MAX_CLIENT_TOKEN_BYTES {
            return Err(Refusal::TooLarge);
        }
        if !raw.iter().copied().all(token_byte) {
            return Err(Refusal::Malformed);
        }
        let token = std::str::from_utf8(raw).map_err(|_| Refusal::Malformed)?;
        let (alg, kid) = header_of(token)?;
        let key = self.key(&kid).await.ok_or(Refusal::UnknownKey)?;
        if key.alg != alg {
            return Err(Refusal::Algorithm);
        }
        let mut validation = Validation::new(alg);
        validation.validate_exp = false;
        validation.validate_nbf = false;
        validation.leeway = 0;
        validation.set_required_spec_claims(&["exp", "nbf", "iss", "aud", "sub"]);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[audience]);
        let claims = jsonwebtoken::decode::<Claims>(token, &key.key, &validation)
            .map_err(|err| refusal_of(err.kind()))?
            .claims;
        let (Some(exp), Some(nbf), Some(_), Some(sub)) =
            (claims.exp, claims.nbf, claims.iss, claims.sub)
        else {
            return Err(Refusal::MissingClaim);
        };
        let now = self.clock.now_unix();
        if now > exp.saturating_add(LEEWAY_SECS) {
            return Err(Refusal::Expired);
        }
        if nbf > now.saturating_add(LEEWAY_SECS) {
            return Err(Refusal::NotYetValid);
        }
        let audiences = match claims.aud {
            Some(serde_json::Value::String(_)) => 1,
            Some(serde_json::Value::Array(list)) => list.len(),
            _ => 0,
        };
        Ok(Verified {
            sub,
            audiences,
            kubernetes: claims.kubernetes,
        })
    }

    fn lookup(&self, kid: &str) -> Option<Arc<VerifyKey>> {
        self.keys
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .get(kid)
            .cloned()
    }

    async fn key(&self, kid: &str) -> Option<Arc<VerifyKey>> {
        if let Some(key) = self.lookup(kid) {
            return Some(key);
        }
        let mut last = self.last_fetch.lock().await;
        if let Some(key) = self.lookup(kid) {
            return Some(key);
        }
        let now = Instant::now();
        if last.is_some_and(|at| now.duration_since(at) < REFRESH_INTERVAL) {
            return None;
        }
        *last = Some(now);
        match self.source.fetch().await.and_then(|body| parse_jwks(&body)) {
            Ok(set) => {
                *self.keys.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(set);
            }
            Err(err) => tracing::warn!(reason = err.reason(), "jwks refresh failed"),
        }
        drop(last);
        self.lookup(kid)
    }
}

/// Checks [`CLIENT_HEADER`] tokens against the allowlist and the keys from a [`KeySource`].
pub struct ClientVerifier<S, C = SystemClock> {
    core: Arc<TokenVerifier<S, C>>,
    clients: Vec<ClientSubject>,
}

impl<S: KeySource> ClientVerifier<S> {
    /// A verifier for `config`'s issuer and allowlist over `source`, on the system clock.
    pub fn new(config: &InternalClientConfig, source: S) -> Self {
        Self::with_clock(
            config.issuer().to_owned(),
            config.clients().to_vec(),
            source,
            SystemClock,
        )
    }
}

impl<S: KeySource, C: Clock> ClientVerifier<S, C> {
    /// A verifier with an explicit issuer, allowlist and clock.
    pub fn with_clock(issuer: String, clients: Vec<ClientSubject>, source: S, clock: C) -> Self {
        Self::with_core(Arc::new(TokenVerifier::new(issuer, source, clock)), clients)
    }

    /// A verifier over a [`TokenVerifier`] that another listener shares, so both use one key
    /// cache and one refresh limit.
    pub const fn with_core(core: Arc<TokenVerifier<S, C>>, clients: Vec<ClientSubject>) -> Self {
        Self { core, clients }
    }

    /// Verifies the single [`CLIENT_HEADER`] in `headers` and returns the allowlisted subject.
    ///
    /// # Errors
    ///
    /// Returns the [`Refusal`]; map it with [`Refusal::status`].
    pub async fn verify(&self, headers: &HeaderMap) -> Result<ClientSubject, Refusal> {
        let verified = self.core.verify_headers(headers, INTERNAL_AUDIENCE).await?;
        self.allowed(&verified.sub)
    }

    /// Verifies one raw token value.
    ///
    /// # Errors
    ///
    /// Returns the [`Refusal`].
    pub async fn verify_token(&self, raw: &[u8]) -> Result<ClientSubject, Refusal> {
        let verified = self.core.verify_raw(raw, INTERNAL_AUDIENCE).await?;
        self.allowed(&verified.sub)
    }

    fn allowed(&self, sub: &str) -> Result<ClientSubject, Refusal> {
        self.clients
            .iter()
            .find(|c| c.as_str() == sub)
            .cloned()
            .ok_or(Refusal::Subject)
    }
}

#[cfg(test)]
mod tests;
