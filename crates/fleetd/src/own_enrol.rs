//! Own-box enrolment (ADR-0105, ADR-0106): the one-time code exchange at first start, the saved
//! box token and the renewal task.
//!
//! An own box has no projected `ServiceAccount` token. The installer writes the one-time code to
//! `enrol-code` in the own-box directory. [`OwnEnrolment::boot`] resumes from the saved token
//! when [`OwnStore`] holds an unexpired one. Otherwise it reads the code, calls
//! `ExchangeOwnBoxCode`, saves the token and name, and deletes the code file.
//! [`OwnEnrolment::renew`] trades the current token for a new one at half of its life and
//! saves the result. The server revokes the old token on renewal and revokes the box when a
//! revoked token comes back, so a renewal is never presented twice by design.
//!
//! The server answers one fixed `PERMISSION_DENIED` message for a code or token it refuses.
//! That maps to [`EnrolFailure::OwnRefused`], which ends fleetd with the terminal exit status:
//! boot and renewal log one fixed line, delete the saved token and stop. Any other failure is
//! retried on the full-jitter schedule of [`crate::backoff`] until the token expires. No token,
//! code, file content or server text reaches an error or a log line.
//!
//! fleetd never reads or uploads a Claude `.credentials.json`. Login status is the exit of
//! `claude auth status` alone (ADR-0094).
//!
//! Inferred, not part of the design: a renewal reply lost after the server rotated the token
//! leaves fleetd holding the revoked token, and the retry then revokes the box.

use std::fmt;
use std::future::Future;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use fleet_core::BoxName;
use fleet_core::box_token::is_token;
use fleet_proto::ERR_OWN_BOX_REFUSED;
use fleet_proto::v1::fleet_own_box_enrol_client::FleetOwnBoxEnrolClient;
use fleet_proto::v1::{ExchangeOwnBoxCodeRequest, RenewOwnBoxTokenRequest};
use tokio::time::Instant;
use tonic::Code;
use tonic::transport::Channel;
use zeroize::Zeroizing;

use crate::Error;
use crate::backoff::{Backoff, Random};
use crate::enrol::{EnrolFailure, Enrolled, MIN_RENEW_WAIT, Timing, unix_now};
use crate::token::Token;
use crate::transport::endpoint;

/// File name of the one-time code in the own-box directory.
pub const CODE_FILE: &str = "enrol-code";

/// File name of the saved box token in the own-box directory.
pub const STATE_FILE: &str = "own-box";

/// Most bytes read from the code file. A longer file is refused.
pub const MAX_CODE_BYTES: usize = 256;

/// Largest reply fleetd decodes from the exchange or the renewal, in bytes.
pub const MAX_REPLY_BYTES: usize = 4 * 1024;

const MAX_STATE_BYTES: usize = 512;

/// Longest wait before a renewal. Half of the 7 day token life (ADR-0106) is 3.5 days.
const MAX_RENEW_WAIT: Duration = Duration::from_hours(7 * 24);

/// Shortest wait before a failed renewal retries, so a retry never fires at once.
const MIN_RENEW_RETRY: Duration = Duration::from_secs(1);

/// The timing of an own box: the managed defaults with the renewal wait capped at the token life.
#[must_use]
pub(crate) fn own_timing() -> Timing {
    Timing {
        max_wait: MAX_RENEW_WAIT,
        ..Timing::default()
    }
}

fn half_wait(timing: &Timing, valid_for: Duration) -> Duration {
    (valid_for / 2)
        .clamp(timing.min_wait, timing.max_wait.max(timing.min_wait))
        .min(valid_for.saturating_mul(9) / 10)
        .max(MIN_RENEW_WAIT)
}

/// A renewed token. The name does not change.
pub struct Renewed {
    /// The new box token.
    pub token: Zeroizing<String>,
    /// How long the token stays valid, measured when the reply arrived.
    pub valid_for: Duration,
}

/// The two anonymous calls of `FleetOwnBoxEnrol`.
pub trait OwnEnroller: Send + Sync {
    /// Trades the one-time `code` for the first box token.
    fn exchange(&self, code: &str) -> impl Future<Output = Result<Enrolled, EnrolFailure>> + Send;

    /// Trades the current box token for a new one.
    fn renew(&self, token: &str) -> impl Future<Output = Result<Renewed, EnrolFailure>> + Send;
}

/// Calls `FleetOwnBoxEnrol` over a lazy channel.
pub struct GrpcOwnEnroller {
    channel: Channel,
}

impl fmt::Debug for GrpcOwnEnroller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrpcOwnEnroller").finish_non_exhaustive()
    }
}

impl GrpcOwnEnroller {
    /// A caller for `url`. The connection opens on the first call. Call this inside a tokio
    /// runtime.
    ///
    /// # Errors
    ///
    /// Fails when `url` is not an endpoint. The error never holds the URL.
    pub fn new(url: &str) -> Result<Self, Error> {
        let endpoint = endpoint(url, None).map_err(|_| Error::InvalidValue {
            name: crate::poller::SERVER_URL_ENV,
            value: String::from("<redacted>"),
        })?;
        Ok(Self {
            channel: endpoint.connect_lazy(),
        })
    }

    fn client(&self) -> FleetOwnBoxEnrolClient<Channel> {
        FleetOwnBoxEnrolClient::new(self.channel.clone()).max_decoding_message_size(MAX_REPLY_BYTES)
    }
}

fn failure(status: &tonic::Status) -> EnrolFailure {
    if status.code() == Code::PermissionDenied && status.message() == ERR_OWN_BOX_REFUSED {
        EnrolFailure::OwnRefused
    } else {
        EnrolFailure::Rpc(status.code())
    }
}

fn valid_for(expires_at_unix: i64, before: i64) -> Option<Duration> {
    u64::try_from(expires_at_unix.saturating_sub(before))
        .ok()
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
}

impl OwnEnroller for GrpcOwnEnroller {
    async fn exchange(&self, code: &str) -> Result<Enrolled, EnrolFailure> {
        let before = unix_now();
        let reply = self
            .client()
            .exchange_own_box_code(ExchangeOwnBoxCodeRequest {
                code: code.to_owned(),
                fleetd_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            })
            .await
            .map_err(|status| failure(&status))?
            .into_inner();
        let token = Zeroizing::new(reply.box_token);
        match (
            BoxName::new(&reply.box_name),
            valid_for(reply.expires_at_unix, before),
        ) {
            (Ok(name), Some(valid_for)) if name.is_own() && is_token(token.as_str()) => {
                Ok(Enrolled {
                    box_name: name.as_str().to_owned(),
                    token,
                    valid_for,
                })
            }
            _ => Err(EnrolFailure::BadReply),
        }
    }

    async fn renew(&self, token: &str) -> Result<Renewed, EnrolFailure> {
        let before = unix_now();
        let reply = self
            .client()
            .renew_own_box_token(RenewOwnBoxTokenRequest {
                box_token: token.to_owned(),
            })
            .await
            .map_err(|status| failure(&status))?
            .into_inner();
        let token = Zeroizing::new(reply.box_token);
        match valid_for(reply.expires_at_unix, before) {
            Some(valid_for) if is_token(token.as_str()) => Ok(Renewed { token, valid_for }),
            _ => Err(EnrolFailure::BadReply),
        }
    }
}

/// A token the store loaded.
pub struct Saved {
    /// The own-box name the exchange allocated.
    pub box_name: String,
    /// The box token.
    pub token: Zeroizing<String>,
    /// Expiry in seconds since the epoch.
    pub expires_unix: i64,
}

/// The saved own-box name, token and expiry: one `0600` file, replaced atomically.
#[derive(Clone)]
pub struct OwnStore {
    path: PathBuf,
}

impl fmt::Debug for OwnStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnStore").finish_non_exhaustive()
    }
}

impl OwnStore {
    /// A store at `path`. The parent directory must exist.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The saved state when the file is private, well formed, names an own box and expires
    /// after `now_unix`. Any other file is removed and gives `None`.
    pub fn load(&self, now_unix: i64) -> Option<Saved> {
        let file = std::fs::File::open(&self.path).ok()?;
        let private = file
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode().trailing_zeros() >= 6);
        let mut raw = Zeroizing::new(Vec::new());
        let read = file
            .take(MAX_STATE_BYTES as u64 + 1)
            .read_to_end(&mut raw)
            .is_ok();
        let parsed = (private && read && raw.len() <= MAX_STATE_BYTES)
            .then(|| parse(&raw))
            .flatten()
            .filter(|saved| saved.expires_unix > now_unix);
        if parsed.is_none() {
            self.remove();
        }
        parsed
    }

    /// Writes the state, replacing the file atomically with mode `0600`.
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be written. The error holds no token.
    pub fn save(&self, box_name: &str, token: &str, expires_unix: i64) -> std::io::Result<()> {
        let tmp = self.path.with_extension("tmp");
        let body = Zeroizing::new(format!("{expires_unix}\n{box_name}\n{token}\n"));
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut file| {
                file.write_all(body.as_bytes())
                    .and_then(|()| file.sync_all())
            })
            .and_then(|()| std::fs::rename(&tmp, &self.path));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }

    /// Removes the file. A missing file is fine.
    pub fn remove(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn parse(raw: &[u8]) -> Option<Saved> {
    let text = std::str::from_utf8(raw).ok()?;
    let mut lines = text.lines();
    let expires_unix = lines.next()?.parse::<i64>().ok()?;
    let name = BoxName::new(lines.next()?).ok().filter(BoxName::is_own)?;
    let token = lines.next()?;
    (lines.next().is_none() && is_token(token)).then(|| Saved {
        box_name: name.as_str().to_owned(),
        token: Zeroizing::new(token.to_owned()),
        expires_unix,
    })
}

/// Reads the one-time code: at most [`MAX_CODE_BYTES`], trimmed, `A-Za-z0-9_-` only, so no byte
/// can reach a message or a log as anything but a code character.
///
/// Blocking: [`attempt_exchange`] runs it on the blocking pool so its deadline holds.
fn read_code(path: &Path) -> Result<Zeroizing<String>, EnrolFailure> {
    let file = std::fs::File::open(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            EnrolFailure::OwnCodeMissing
        } else {
            EnrolFailure::OwnCodeUnusable
        }
    })?;
    let mut raw = Zeroizing::new(Vec::new());
    file.take(MAX_CODE_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|_| EnrolFailure::OwnCodeUnusable)?;
    let text = std::str::from_utf8(&raw)
        .ok()
        .map(str::trim)
        .filter(|text| {
            raw.len() <= MAX_CODE_BYTES
                && !text.is_empty()
                && text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        .ok_or(EnrolFailure::OwnCodeUnusable)?;
    Ok(Zeroizing::new(text.to_owned()))
}

async fn attempt_exchange<E: OwnEnroller>(
    enroller: &E,
    code_file: &Path,
    limit: Duration,
) -> Result<(Enrolled, Instant), EnrolFailure> {
    let started = Instant::now();
    tokio::time::timeout(limit, async {
        let path = code_file.to_owned();
        let code = tokio::task::spawn_blocking(move || read_code(&path))
            .await
            .map_err(|_| EnrolFailure::OwnCodeUnusable)??;
        enroller
            .exchange(code.as_str())
            .await
            .map(|enrolled| (enrolled, started))
    })
    .await
    .unwrap_or(Err(EnrolFailure::TimedOut))
}

fn save(store: &OwnStore, name: &str, token: &str, valid_for: Duration) -> bool {
    let expires = unix_now().saturating_add(i64::try_from(valid_for.as_secs()).unwrap_or(0));
    let saved = store.save(name, token, expires).is_ok();
    if !saved {
        tracing::warn!("own box token could not be saved, a restart will not resume");
    }
    saved
}

/// An own box that holds a token and keeps it fresh.
pub struct OwnEnrolment<E, G> {
    enroller: E,
    store: OwnStore,
    token: Token,
    box_name: String,
    valid_for: Duration,
    expires_at: Instant,
    backoff: Backoff<G>,
    timing: Timing,
}

impl<E, G> fmt::Debug for OwnEnrolment<E, G> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnEnrolment")
            .field("box_name", &self.box_name)
            .finish_non_exhaustive()
    }
}

impl<E: OwnEnroller, G: Random> OwnEnrolment<E, G> {
    /// Resumes from the saved token, or exchanges the code in `dir` for the first one and
    /// deletes the code file.
    ///
    /// The exchange retries on the backoff schedule until [`Timing::boot`] ends. Dropping the
    /// future abandons it with nothing left running.
    ///
    /// # Errors
    ///
    /// [`EnrolFailure::OwnCodeMissing`] with no saved token and no code file,
    /// [`EnrolFailure::OwnCodeUnusable`] for a bad code file, [`EnrolFailure::OwnRefused`] when
    /// the server refuses the code, otherwise the last failure once the boot deadline passed.
    pub async fn boot(
        enroller: E,
        dir: &Path,
        random: G,
        timing: Timing,
    ) -> Result<Self, EnrolFailure> {
        let store = OwnStore::new(dir.join(STATE_FILE));
        let mut backoff = Backoff::standard(random);
        let now = unix_now();
        if let Some(saved) = store.load(now) {
            let left = Duration::from_secs(u64::try_from(saved.expires_unix - now).unwrap_or(0));
            tracing::info!(box_name = %saved.box_name, "own box resumed from its saved token");
            let _ = std::fs::remove_file(dir.join(CODE_FILE));
            return Ok(Self {
                enroller,
                store,
                token: Token::new(saved.token.as_str()),
                box_name: saved.box_name,
                valid_for: left,
                expires_at: Instant::now() + left,
                backoff,
                timing,
            });
        }
        let code_file = dir.join(CODE_FILE);
        let deadline = Instant::now() + timing.boot;
        loop {
            match attempt_exchange(&enroller, &code_file, timing.attempt).await {
                Ok((reply, started)) => {
                    tracing::info!(box_name = %reply.box_name, "own box enrolled");
                    let saved = save(
                        &store,
                        &reply.box_name,
                        reply.token.as_str(),
                        reply.valid_for,
                    );
                    if saved && std::fs::remove_file(&code_file).is_err() {
                        tracing::warn!("the enrol code file could not be deleted");
                    }
                    backoff.reset();
                    return Ok(Self {
                        enroller,
                        store,
                        token: Token::new(reply.token.as_str()),
                        box_name: reply.box_name,
                        valid_for: reply.valid_for,
                        expires_at: timing.expiry(started, reply.valid_for),
                        backoff,
                        timing,
                    });
                }
                Err(failure) => {
                    if failure.is_terminal() {
                        tracing::error!(%failure, "own box enrolment failed, not retrying");
                        return Err(failure);
                    }
                    tracing::warn!(%failure, "own box enrolment failed");
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(failure);
                    }
                    tokio::time::sleep(backoff.next_delay().min(deadline - now)).await;
                }
            }
        }
    }

    /// The own-box name the server allocated.
    pub fn box_name(&self) -> &str {
        &self.box_name
    }

    /// The shared token handle. Clones see every renewal.
    pub fn token(&self) -> Token {
        self.token.clone()
    }

    /// Renews the token until `stop` completes, at half of each token's life.
    ///
    /// A success swaps the new token into the shared handle, saves it and resets the backoff.
    /// A transient failure keeps the current token and retries after the next backoff delay.
    ///
    /// # Errors
    ///
    /// [`EnrolFailure::OwnRefused`] when the server refuses the token (revoked or removed
    /// box), after deleting the saved token. [`EnrolFailure::TokenExpired`] when a renewal
    /// fails after the token's expiry, after deleting the saved token.
    pub async fn renew(mut self, stop: impl Future<Output = ()>) -> Result<(), EnrolFailure> {
        tokio::pin!(stop);
        let mut wait = half_wait(&self.timing, self.valid_for);
        loop {
            let left = self.expires_at.saturating_duration_since(Instant::now());
            tokio::select! {
                () = &mut stop => return Ok(()),
                () = tokio::time::sleep(wait.min(left)) => {}
            }
            let current = self.token.current();
            let started = Instant::now();
            let renewed = tokio::select! {
                () = &mut stop => return Ok(()),
                renewed = tokio::time::timeout(
                    self.timing.attempt,
                    self.enroller.renew(current.as_str()),
                ) => renewed.unwrap_or(Err(EnrolFailure::TimedOut)),
            };
            drop(current);
            match renewed {
                Ok(renewed) => {
                    self.token.set(renewed.token.as_str());
                    save(
                        &self.store,
                        &self.box_name,
                        renewed.token.as_str(),
                        renewed.valid_for,
                    );
                    self.expires_at = self.timing.expiry(started, renewed.valid_for);
                    self.backoff.reset();
                    wait = half_wait(&self.timing, renewed.valid_for);
                    tracing::info!("own box token renewed");
                }
                Err(failure) => {
                    if failure == EnrolFailure::OwnRefused {
                        tracing::error!(%failure, "own box token refused, the box is revoked");
                        self.store.remove();
                        return Err(failure);
                    }
                    if Instant::now() >= self.expires_at {
                        tracing::error!("own box token expired and could not be renewed");
                        self.store.remove();
                        return Err(EnrolFailure::TokenExpired);
                    }
                    wait = self.backoff.next_delay().max(MIN_RENEW_RETRY);
                    tracing::warn!(%failure, "own box token renewal failed, keeping the current token");
                }
            }
        }
    }
}
