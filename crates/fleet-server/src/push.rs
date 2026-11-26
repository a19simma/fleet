//! Web Push for Asks (ADR-0129, ADR-0104).
//!
//! A person subscribes a browser through `FleetPush`. The endpoint and keys are sealed with the
//! credential key ring, bound to the user and to the endpoint hash. When a Job raises a top-level
//! Ask or submits a reroll version, [`PushSender::notify`] posts one empty push to each of the
//! owner's subscriptions. The push carries no payload: the service worker asks the signed-in
//! page what waits, so no Ask text reaches the push service.
//!
//! An endpoint is a capability URL chosen by the client, so it is the one outbound target a
//! client controls. [`PushEndpoint::parse`] accepts only a canonical `https` URL on a known push
//! service host, and [`PinnedPush`] resolves the host, refuses any address that is not global
//! unicast, dials port 443 only and follows no redirect. Every refusal is fixed text: no client
//! value reaches a message or a log line.

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::Empty;
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, CONTENT_LENGTH, HOST, HeaderName, HeaderValue, USER_AGENT};
use hyper::{Method, Request, StatusCode};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use url::{Host, Url};

use crate::cred::https::{TlsError, send, tls_config};
use crate::cred::pinned::{
    CONNECT_TIMEOUT, Dial, FORGE_PORT, Resolve, SystemResolver, TcpDial, is_dns_host, vet_all,
};
use crate::cred::seal::{Aad, Sealer};

/// Subscriptions one user may hold, one per browser.
pub const MAX_SUBSCRIPTIONS_PER_USER: i64 = 10;

/// Longest accepted endpoint, in bytes.
pub const MAX_ENDPOINT_BYTES: usize = 2048;

/// Bytes of a browser public key: an uncompressed P-256 point.
pub const P256DH_BYTES: usize = 65;

/// Bytes of a browser auth secret.
pub const AUTH_BYTES: usize = 16;

/// Window in which a second notification for one user is dropped.
pub const DEDUPE_WINDOW: Duration = Duration::from_secs(30);

/// Seconds a push service holds an undelivered push.
pub const PUSH_TTL_S: u32 = 3600;

/// Lifetime of a VAPID token, under the 24 hours RFC 8292 allows.
pub const VAPID_LIFETIME: Duration = Duration::from_hours(12);

/// Posts per subscription, the first try included.
pub const MAX_ATTEMPTS: u32 = 3;

/// Pause before a retry, doubled each time. The server's `Retry-After` is never read.
pub const RETRY_DELAY: Duration = Duration::from_secs(2);

/// Time allowed for one post, connect included.
pub const POST_TIMEOUT: Duration = Duration::from_secs(10);

/// Notification tasks that may run at once. A notification past the cap is dropped.
pub const MAX_CONCURRENT_NOTIFICATIONS: usize = 8;

const TOPIC: &str = "fleet-ask";
const URGENCY: &str = "normal";
const MAX_SUBJECT_BYTES: usize = 255;
const MAX_DEDUPE_ENTRIES: usize = 4096;
const EXACT_HOSTS: [&str; 2] = ["fcm.googleapis.com", "updates.push.services.mozilla.com"];
const HOST_SUFFIXES: [&str; 2] = [".push.apple.com", ".notify.windows.com"];

const LOCK_ENDPOINT: &str = "SELECT pg_advisory_xact_lock(('x' || encode(substring($1 from 1 for 8), 'hex'))::bit(64)::bigint)";
const LOCK_USER: &str = "SELECT id FROM users WHERE id = $1 FOR NO KEY UPDATE";
const COUNT_FOR_USER: &str = "SELECT count(*) FROM push_subscription WHERE user_id = $1";
const EXISTS_FOR_USER: &str =
    "SELECT EXISTS (SELECT 1 FROM push_subscription WHERE user_id = $1 AND endpoint_hash = $2)";
const DROP_OTHER_OWNERS: &str =
    "DELETE FROM push_subscription WHERE endpoint_hash = $1 AND user_id <> $2";
const UPSERT: &str = "\
INSERT INTO push_subscription (user_id, endpoint_hash, key_id, endpoint_sealed, p256dh_sealed, auth_sealed) \
VALUES ($1, $2, $3, $4, $5, $6) \
ON CONFLICT (user_id, endpoint_hash) DO UPDATE SET key_id = EXCLUDED.key_id, \
endpoint_sealed = EXCLUDED.endpoint_sealed, p256dh_sealed = EXCLUDED.p256dh_sealed, \
auth_sealed = EXCLUDED.auth_sealed";
const DELETE_ONE: &str = "DELETE FROM push_subscription WHERE user_id = $1 AND endpoint_hash = $2";
const SELECT_FOR_USER: &str = "\
SELECT endpoint_hash, key_id, endpoint_sealed, extract(epoch FROM created_at)::bigint \
FROM push_subscription WHERE user_id = $1 ORDER BY id";

/// Why a subscription was refused or could not be stored. Each text is fixed.
#[derive(Debug)]
pub enum PushError {
    /// The endpoint is not a canonical `https` URL on a known push service host.
    Endpoint,
    /// A key is not URL-safe base64 of the right length.
    Keys,
    /// The user holds [`MAX_SUBSCRIPTIONS_PER_USER`] subscriptions already.
    Limit,
    /// Sealing or opening failed.
    Seal,
    /// The database failed.
    Db(sqlx::Error),
}

impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Endpoint => "push endpoint is not accepted",
            Self::Keys => "push keys are not valid",
            Self::Limit => "too many push subscriptions",
            Self::Seal => "push subscription could not be sealed",
            Self::Db(_) => "push storage failed",
        })
    }
}

impl std::error::Error for PushError {}

impl From<sqlx::Error> for PushError {
    fn from(err: sqlx::Error) -> Self {
        Self::Db(err)
    }
}

fn host_allowed(host: &str) -> bool {
    is_dns_host(host)
        && (EXACT_HOSTS.contains(&host)
            || HOST_SUFFIXES.iter().any(|suffix| {
                host.strip_suffix(suffix)
                    .is_some_and(|label| !label.is_empty())
            }))
}

/// A push service URL that passed the allowlist.
///
/// Parsing is the only constructor. It takes a canonical `https` URL: printable ASCII, no
/// userinfo, no fragment, no port other than the default, a lowercase DNS host from the
/// allowlist, and text that equals the URL's own serialisation.
#[derive(Clone, PartialEq, Eq)]
pub struct PushEndpoint {
    text: String,
    host: String,
}

impl fmt::Debug for PushEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PushEndpoint")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl PushEndpoint {
    /// Checks `raw` once and keeps it.
    ///
    /// # Errors
    ///
    /// Returns [`PushError::Endpoint`] for anything outside the grammar above.
    pub fn parse(raw: &str) -> Result<Self, PushError> {
        if raw.len() > MAX_ENDPOINT_BYTES || !raw.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
            return Err(PushError::Endpoint);
        }
        let url = Url::parse(raw).map_err(|_| PushError::Endpoint)?;
        let Some(Host::Domain(host)) = url.host() else {
            return Err(PushError::Endpoint);
        };
        let plain = url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.fragment().is_none()
            && url.as_str() == raw
            && host_allowed(host);
        if plain {
            Ok(Self {
                text: raw.to_owned(),
                host: host.to_owned(),
            })
        } else {
            Err(PushError::Endpoint)
        }
    }

    /// The lowercase host, always on the allowlist.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The path and query for the request line.
    fn path_and_query(&self) -> &str {
        let after_scheme = &self.text["https://".len()..];
        after_scheme.find('/').map_or("/", |at| &after_scheme[at..])
    }

    fn hash(&self) -> [u8; 32] {
        Sha256::digest(self.text.as_bytes()).into()
    }
}

/// The browser keys of one subscription, checked for encoding and length.
#[derive(Clone, PartialEq, Eq)]
pub struct PushKeys {
    p256dh: Vec<u8>,
    auth: Vec<u8>,
}

impl fmt::Debug for PushKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PushKeys(..)")
    }
}

impl PushKeys {
    /// Decodes both keys once.
    ///
    /// # Errors
    ///
    /// Returns [`PushError::Keys`] when a key is not unpadded URL-safe base64, when the public
    /// key is not 65 bytes starting with `0x04`, or when the auth secret is not 16 bytes.
    pub fn parse(p256dh: &str, auth: &str) -> Result<Self, PushError> {
        let p256dh = URL_SAFE_NO_PAD
            .decode(p256dh)
            .map_err(|_| PushError::Keys)?;
        let auth = URL_SAFE_NO_PAD.decode(auth).map_err(|_| PushError::Keys)?;
        if p256dh.len() == P256DH_BYTES && p256dh.first() == Some(&4) && auth.len() == AUTH_BYTES {
            Ok(Self { p256dh, auth })
        } else {
            Err(PushError::Keys)
        }
    }
}

/// One subscribed device as the owner lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// Hex SHA-256 of the endpoint.
    pub device_id: String,
    /// The push service host.
    pub service_host: String,
    /// When the subscription was first stored, in Unix seconds.
    pub created_at_unix: i64,
}

/// A stored subscription, opened for sending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSubscription {
    hash: [u8; 32],
    endpoint: PushEndpoint,
}

impl OpenSubscription {
    /// The push service URL.
    pub const fn endpoint(&self) -> &PushEndpoint {
        &self.endpoint
    }
}

fn hex(bytes: &[u8]) -> String {
    use fmt::Write;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// The `push_subscription` table with sealed columns.
#[derive(Clone)]
pub struct PushStore {
    pool: PgPool,
    sealer: Arc<dyn Sealer>,
}

impl fmt::Debug for PushStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PushStore(..)")
    }
}

impl PushStore {
    /// A store over `pool` that seals with `sealer`.
    pub fn new(pool: PgPool, sealer: Arc<dyn Sealer>) -> Self {
        Self { pool, sealer }
    }

    fn seal(
        &self,
        user_id: i64,
        hash_hex: &str,
        field: &str,
        plain: &[u8],
    ) -> Result<crate::cred::seal::Sealed, PushError> {
        self.sealer
            .seal(&Aad::for_push_subscription(user_id, hash_hex, field), plain)
            .map_err(|_| PushError::Seal)
    }

    /// Stores or replaces the subscription of `endpoint` for `user_id`. Another user's row for
    /// the same endpoint goes: a browser subscription belongs to one person at a time.
    ///
    /// # Errors
    ///
    /// [`PushError::Limit`] past [`MAX_SUBSCRIPTIONS_PER_USER`] for a new endpoint,
    /// [`PushError::Seal`] or [`PushError::Db`].
    pub async fn subscribe(
        &self,
        user_id: i64,
        endpoint: &PushEndpoint,
        keys: &PushKeys,
    ) -> Result<(), PushError> {
        let hash = endpoint.hash();
        let hash_hex = hex(&hash);
        let sealed_endpoint =
            self.seal(user_id, &hash_hex, "endpoint", endpoint.text.as_bytes())?;
        let sealed_p256dh = self.seal(user_id, &hash_hex, "p256dh", &keys.p256dh)?;
        let sealed_auth = self.seal(user_id, &hash_hex, "auth", &keys.auth)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query(LOCK_ENDPOINT)
            .bind(hash.as_slice())
            .execute(&mut *tx)
            .await?;
        sqlx::query(LOCK_USER)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        let existing: bool = sqlx::query_scalar(EXISTS_FOR_USER)
            .bind(user_id)
            .bind(hash.as_slice())
            .fetch_one(&mut *tx)
            .await?;
        let held: i64 = sqlx::query_scalar(COUNT_FOR_USER)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
        if !existing && held >= MAX_SUBSCRIPTIONS_PER_USER {
            return Err(PushError::Limit);
        }
        sqlx::query(DROP_OTHER_OWNERS)
            .bind(hash.as_slice())
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(UPSERT)
            .bind(user_id)
            .bind(hash.as_slice())
            .bind(&sealed_endpoint.key_id)
            .bind(&sealed_endpoint.ciphertext)
            .bind(&sealed_p256dh.ciphertext)
            .bind(&sealed_auth.ciphertext)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Removes the subscription of `endpoint` held by `user_id`. A missing row is not an error.
    ///
    /// # Errors
    ///
    /// [`PushError::Db`].
    pub async fn unsubscribe(
        &self,
        user_id: i64,
        endpoint: &PushEndpoint,
    ) -> Result<(), PushError> {
        self.delete(user_id, &endpoint.hash()).await
    }

    async fn delete(&self, user_id: i64, hash: &[u8; 32]) -> Result<(), PushError> {
        sqlx::query(DELETE_ONE)
            .bind(user_id)
            .bind(hash.as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn rows(&self, user_id: i64) -> Result<Vec<(Vec<u8>, String, Vec<u8>, i64)>, PushError> {
        Ok(sqlx::query_as(SELECT_FOR_USER)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?)
    }

    /// The devices of `user_id`. A row that does not open or no longer passes the allowlist is
    /// left out.
    ///
    /// # Errors
    ///
    /// [`PushError::Db`].
    pub async fn devices(&self, user_id: i64) -> Result<Vec<Device>, PushError> {
        let mut devices = Vec::new();
        for (hash, key_id, sealed, created) in self.rows(user_id).await? {
            if let Some(open) = self.open_row(user_id, &hash, &key_id, &sealed) {
                devices.push(Device {
                    device_id: hex(&open.hash),
                    service_host: open.endpoint.host.clone(),
                    created_at_unix: created,
                });
            }
        }
        Ok(devices)
    }

    /// The subscriptions of `user_id`, opened. Unreadable rows are skipped.
    ///
    /// # Errors
    ///
    /// [`PushError::Db`].
    pub async fn open_all(&self, user_id: i64) -> Result<Vec<OpenSubscription>, PushError> {
        Ok(self
            .rows(user_id)
            .await?
            .iter()
            .filter_map(|(hash, key_id, sealed, _)| self.open_row(user_id, hash, key_id, sealed))
            .collect())
    }

    fn open_row(
        &self,
        user_id: i64,
        hash: &[u8],
        key_id: &str,
        sealed: &[u8],
    ) -> Option<OpenSubscription> {
        let hash: [u8; 32] = hash.try_into().ok()?;
        let plain = self
            .sealer
            .open(
                &Aad::for_push_subscription(user_id, &hex(&hash), "endpoint"),
                key_id,
                sealed,
            )
            .inspect_err(|_| tracing::warn!("a push subscription could not be opened"))
            .ok()?;
        let endpoint = PushEndpoint::parse(std::str::from_utf8(&plain).ok()?)
            .inspect_err(|_| {
                tracing::warn!("a stored push endpoint no longer passes the allowlist");
            })
            .ok()?;
        Some(OpenSubscription { hash, endpoint })
    }
}

/// A `mailto:` or `https:` contact for the VAPID `sub` claim, checked once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VapidSubject(String);

impl VapidSubject {
    /// The grammar is printable ASCII of at most 255 bytes that is either `mailto:` with one
    /// `@` between non-empty parts or an `https://` URL that parses.
    ///
    /// # Errors
    ///
    /// Returns [`VapidError::Subject`] otherwise.
    pub fn parse(raw: &str) -> Result<Self, VapidError> {
        let printable =
            raw.len() <= MAX_SUBJECT_BYTES && raw.bytes().all(|b| (0x21..=0x7e).contains(&b));
        let mailto = raw.strip_prefix("mailto:").is_some_and(|rest| {
            rest.split_once('@').is_some_and(|(local, domain)| {
                !local.is_empty() && !domain.is_empty() && !domain.contains('@')
            })
        });
        let https = raw.starts_with("https://") && Url::parse(raw).is_ok();
        if printable && (mailto || https) {
            Ok(Self(raw.to_owned()))
        } else {
            Err(VapidError::Subject)
        }
    }
}

/// Why VAPID setup or signing failed. Each text is fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VapidError {
    /// The subject is not a `mailto:` or `https:` contact.
    Subject,
    /// The key is not a PKCS#8 P-256 private key in PEM.
    Key,
    /// Signing failed or the clock is before the epoch.
    Sign,
}

impl fmt::Display for VapidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Subject => "vapid subject must be a mailto: or https: contact",
            Self::Key => "vapid key is not a PKCS#8 P-256 private key in PEM",
            Self::Sign => "vapid token could not be signed",
        })
    }
}

impl std::error::Error for VapidError {}

#[derive(Serialize)]
struct Claims<'a> {
    aud: &'a str,
    exp: u64,
    sub: &'a str,
}

/// The server's VAPID identity: an ES256 key and the contact claim.
pub struct VapidKey {
    signing: EncodingKey,
    public: String,
    subject: VapidSubject,
}

impl fmt::Debug for VapidKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VapidKey")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

impl VapidKey {
    /// Reads a PKCS#8 PEM P-256 private key.
    ///
    /// # Errors
    ///
    /// Returns [`VapidError::Key`] for any other input.
    pub fn from_pem(pem_text: &str, subject: VapidSubject) -> Result<Self, VapidError> {
        let parsed = pem::parse(pem_text).map_err(|_| VapidError::Key)?;
        if parsed.tag() != "PRIVATE KEY" {
            return Err(VapidError::Key);
        }
        let pair = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            parsed.contents(),
            &SystemRandom::new(),
        )
        .map_err(|_| VapidError::Key)?;
        Ok(Self {
            signing: EncodingKey::from_ec_der(parsed.contents()),
            public: URL_SAFE_NO_PAD.encode(pair.public_key().as_ref()),
            subject,
        })
    }

    /// The public key in the form `applicationServerKey` takes: URL-safe base64 of the 65 byte
    /// point.
    pub fn public_key(&self) -> &str {
        &self.public
    }

    /// The `Authorization` value for a push to `audience`, marked sensitive.
    ///
    /// # Errors
    ///
    /// Returns [`VapidError::Sign`] when signing fails.
    pub fn authorization(
        &self,
        audience: &str,
        now: SystemTime,
    ) -> Result<HeaderValue, VapidError> {
        let exp = now
            .duration_since(UNIX_EPOCH)
            .map_err(|_| VapidError::Sign)?
            .saturating_add(VAPID_LIFETIME)
            .as_secs();
        let claims = Claims {
            aud: audience,
            exp,
            sub: &self.subject.0,
        };
        let token = jsonwebtoken::encode(&Header::new(Algorithm::ES256), &claims, &self.signing)
            .map_err(|_| VapidError::Sign)?;
        let mut value = HeaderValue::from_str(&format!("vapid t={token}, k={}", self.public))
            .map_err(|_| VapidError::Sign)?;
        value.set_sensitive(true);
        Ok(value)
    }
}

/// One push to send.
#[derive(Debug)]
pub struct PushPost<'a> {
    /// The target.
    pub endpoint: &'a PushEndpoint,
    /// The sensitive `Authorization` value.
    pub authorization: &'a HeaderValue,
    /// The `TTL` header, in seconds.
    pub ttl_s: u32,
    /// The `Topic` header.
    pub topic: &'a str,
    /// The `Urgency` header.
    pub urgency: &'a str,
}

/// Why a post gave no status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportError {
    /// The host resolved to an address that is not global unicast, or the list was empty or too
    /// long. Nothing was dialled.
    Blocked,
    /// The push service could not be reached or timed out.
    Unavailable,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Blocked => "push address refused",
            Self::Unavailable => "push service unavailable",
        })
    }
}

impl std::error::Error for TransportError {}

/// Sends one empty POST. The real implementation is [`PinnedPush`]; tests inject a fake.
#[tonic::async_trait]
pub trait PushTransport: Send + Sync {
    /// Posts without following redirects and returns the status. The body is never read.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] when the address is refused or the service is unreachable.
    async fn post(&self, post: &PushPost<'_>) -> Result<StatusCode, TransportError>;
}

/// The real [`PushTransport`]: resolve once, vet every address, dial one on port 443, verify the
/// certificate for the host, follow nothing.
pub struct PinnedPush<R, D> {
    resolver: R,
    dialer: D,
    tls: Arc<ClientConfig>,
}

impl<R, D> fmt::Debug for PinnedPush<R, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PinnedPush(..)")
    }
}

impl PinnedPush<SystemResolver, TcpDial> {
    /// The production transport: system DNS, plain TCP and the bundled web roots.
    ///
    /// # Errors
    ///
    /// Returns [`TlsError`] when the TLS stack cannot be set up.
    pub fn system() -> Result<Self, TlsError> {
        Ok(Self::new(SystemResolver, TcpDial, tls_config()?))
    }
}

impl<R: Resolve, D: Dial> PinnedPush<R, D> {
    /// A transport over the given resolver, dialer and TLS config.
    pub const fn new(resolver: R, dialer: D, tls: Arc<ClientConfig>) -> Self {
        Self {
            resolver,
            dialer,
            tls,
        }
    }

    async fn exchange(&self, post: &PushPost<'_>) -> Result<StatusCode, TransportError> {
        let host = post.endpoint.host();
        let addrs = self
            .resolver
            .resolve(host)
            .await
            .map_err(|_| TransportError::Unavailable)?;
        let ip = vet_all(&addrs, false, &[]).map_err(|_| {
            tracing::warn!(host, "push address refused");
            TransportError::Blocked
        })?;
        let name = ServerName::try_from(host.to_owned()).map_err(|_| TransportError::Blocked)?;
        let request = Request::builder()
            .method(Method::POST)
            .uri(post.endpoint.path_and_query())
            .header(HOST, host)
            .header(USER_AGENT, "fleet-server")
            .header(CONTENT_LENGTH, "0")
            .header(AUTHORIZATION, post.authorization.clone())
            .header(HeaderName::from_static("ttl"), post.ttl_s.to_string())
            .header(HeaderName::from_static("topic"), post.topic)
            .header(HeaderName::from_static("urgency"), post.urgency)
            .body(Empty::<Bytes>::new())
            .map_err(|_| TransportError::Unavailable)?;
        let connected = async {
            let tcp = self.dialer.dial(SocketAddr::new(ip, FORGE_PORT)).await?;
            TlsConnector::from(Arc::clone(&self.tls))
                .connect(name, tcp)
                .await
        };
        let tls = timeout(CONNECT_TIMEOUT, connected)
            .await
            .map_err(|_| TransportError::Unavailable)?
            .map_err(|_| TransportError::Unavailable)?;
        let (response, _guard) = send(tls, request)
            .await
            .map_err(|_| TransportError::Unavailable)?;
        Ok(response.status())
    }
}

#[tonic::async_trait]
impl<R: Resolve, D: Dial> PushTransport for PinnedPush<R, D> {
    async fn post(&self, post: &PushPost<'_>) -> Result<StatusCode, TransportError> {
        timeout(POST_TIMEOUT, self.exchange(post))
            .await
            .map_err(|_| TransportError::Unavailable)?
    }
}

/// What became of one subscription's push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// The push service accepted it.
    Sent,
    /// The push service said the subscription is gone (404 or 410).
    Gone,
    /// It was refused, failed after [`MAX_ATTEMPTS`] or hit a status that a retry cannot fix.
    Failed,
}

#[derive(Debug, Default)]
struct Dedupe {
    last: HashMap<i64, Instant>,
}

impl Dedupe {
    fn admit(&mut self, user_id: i64, now: Instant, window: Duration) -> bool {
        if self.last.len() >= MAX_DEDUPE_ENTRIES {
            self.last
                .retain(|_, at| now.saturating_duration_since(*at) < window);
        }
        match self.last.get(&user_id) {
            Some(at) if now.saturating_duration_since(*at) < window => false,
            _ => {
                self.last.insert(user_id, now);
                true
            }
        }
    }
}

struct Inner {
    store: PushStore,
    key: VapidKey,
    transport: Arc<dyn PushTransport>,
    dedupe: Mutex<Dedupe>,
    permits: Arc<Semaphore>,
    retry_delay: Duration,
    dedupe_window: Duration,
}

/// Sends the empty push to a user's devices without blocking the caller.
#[derive(Clone)]
pub struct PushSender {
    inner: Arc<Inner>,
}

impl fmt::Debug for PushSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PushSender(..)")
    }
}

impl PushSender {
    /// A sender that reads subscriptions from `store`, signs with `key` and posts through
    /// `transport`.
    pub fn new(store: PushStore, key: VapidKey, transport: Arc<dyn PushTransport>) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                key,
                transport,
                dedupe: Mutex::new(Dedupe::default()),
                permits: Arc::new(Semaphore::new(MAX_CONCURRENT_NOTIFICATIONS)),
                retry_delay: RETRY_DELAY,
                dedupe_window: DEDUPE_WINDOW,
            }),
        }
    }

    /// Replaces the pause between retries. Tests use a short one.
    #[must_use]
    pub fn with_retry_delay(self, retry_delay: Duration) -> Self {
        self.rebuild(|inner| inner.retry_delay = retry_delay)
    }

    /// Replaces the dedupe window. Tests use a long one.
    #[must_use]
    pub fn with_dedupe_window(self, window: Duration) -> Self {
        self.rebuild(|inner| inner.dedupe_window = window)
    }

    fn rebuild(self, change: impl FnOnce(&mut Inner)) -> Self {
        let mut inner = Arc::into_inner(self.inner).unwrap_or_else(|| {
            unreachable!("a sender is configured before it is cloned");
        });
        change(&mut inner);
        Self {
            inner: Arc::new(inner),
        }
    }

    /// The public key subscribers must use.
    pub fn public_key(&self) -> &str {
        self.inner.key.public_key()
    }

    /// Queues one push round for `user_id` and returns at once. A second call inside the dedupe
    /// window, or one past [`MAX_CONCURRENT_NOTIFICATIONS`] running rounds, is dropped. Must run
    /// inside a Tokio runtime.
    pub fn notify(&self, user_id: i64) {
        let Ok(permit) = Arc::clone(&self.inner.permits).try_acquire_owned() else {
            tracing::warn!("push round dropped: too many in flight");
            return;
        };
        let admitted = self.inner.dedupe.lock().is_ok_and(|mut dedupe| {
            dedupe.admit(user_id, Instant::now(), self.inner.dedupe_window)
        });
        if !admitted {
            return;
        }
        let sender = self.clone();
        tokio::spawn(async move {
            sender.deliver(user_id).await;
            drop(permit);
        });
    }

    /// Posts to every subscription of `user_id` in turn and drops the ones the push service
    /// reports gone.
    pub async fn deliver(&self, user_id: i64) {
        let subscriptions = match self.inner.store.open_all(user_id).await {
            Ok(found) => found,
            Err(err) => {
                tracing::error!(%err, "push subscriptions could not be read");
                return;
            }
        };
        for subscription in subscriptions {
            if self.send_one(subscription.endpoint()).await == Fate::Gone
                && let Err(err) = self.inner.store.delete(user_id, &subscription.hash).await
            {
                tracing::error!(%err, "a gone push subscription could not be removed");
            }
        }
    }

    /// Posts to one endpoint with up to [`MAX_ATTEMPTS`] tries.
    pub async fn send_one(&self, endpoint: &PushEndpoint) -> Fate {
        let audience = format!("https://{}", endpoint.host());
        let Ok(authorization) = self.inner.key.authorization(&audience, SystemTime::now()) else {
            tracing::error!("vapid token could not be signed");
            return Fate::Failed;
        };
        let post = PushPost {
            endpoint,
            authorization: &authorization,
            ttl_s: PUSH_TTL_S,
            topic: TOPIC,
            urgency: URGENCY,
        };
        let mut delay = self.inner.retry_delay;
        for attempt in 1..=MAX_ATTEMPTS {
            let retry = match self.inner.transport.post(&post).await {
                Ok(status) if status.is_success() => return Fate::Sent,
                Ok(StatusCode::NOT_FOUND | StatusCode::GONE) => return Fate::Gone,
                Ok(StatusCode::TOO_MANY_REQUESTS) | Err(TransportError::Unavailable) => true,
                Ok(status) if status.is_server_error() => true,
                Ok(status) => {
                    tracing::warn!(
                        status = status.as_u16(),
                        host = endpoint.host(),
                        "push refused"
                    );
                    return Fate::Failed;
                }
                Err(TransportError::Blocked) => return Fate::Failed,
            };
            if retry && attempt < MAX_ATTEMPTS {
                tokio::time::sleep(delay).await;
                delay = delay.saturating_mul(2);
            }
        }
        tracing::warn!(host = endpoint.host(), "push failed after retries");
        Fate::Failed
    }
}

/// Everything the `FleetPush` RPCs and the Ask submit path need.
#[derive(Debug, Clone)]
pub struct Push {
    store: PushStore,
    sender: PushSender,
}

impl Push {
    /// Pairs the store with the sender that reads it.
    pub const fn new(store: PushStore, sender: PushSender) -> Self {
        Self { store, sender }
    }

    /// The subscription store.
    pub const fn store(&self) -> &PushStore {
        &self.store
    }

    /// The sender.
    pub const fn sender(&self) -> &PushSender {
        &self.sender
    }
}
