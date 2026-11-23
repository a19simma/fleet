//! Managed-box enrolment (ADR-0089): the first `EnrolBox` call at boot and the renewal task.
//!
//! [`Enrolment::boot`] reads the projected `ServiceAccount` token, calls `EnrolBox` and returns
//! the box name and a shared [`Token`] that every gRPC client reads at call time.
//! [`Enrolment::renew`] re-enrols at two thirds of the token's remaining life with a fresh
//! projected token and the current box token, and swaps the new value into the shared handle.
//!
//! A failed renewal keeps the last good token and retries on the full-jitter schedule of
//! [`crate::backoff`], reset only after a success. A refusal that carries an [`EnrolRefusal`]
//! marker is the exception: no retry changes it, so boot and renewal log one fixed error line
//! and return [`EnrolFailure::Refused`] at once. A bare `Unauthenticated`, which a proxy or a
//! restarting server also answers, and a reply from a server that sends no marker, are retried.
//! The retries end when the token expires:
//! [`Enrolment::renew`] logs once at error level and returns [`EnrolFailure::TokenExpired`], so
//! fleetd exits non-zero and systemd restarts the unit. Each attempt, the file read included, has a
//! deadline. The wait before a renewal comes from the server's expiry, so it is clamped to
//! [`Timing::min_wait`] and [`Timing::max_wait`]. The renewal task arms its timers inside its own
//! future: dropping it, or completing `stop`, leaves nothing running.
//!
//! No token, file content or server text reaches an error or a log line. A failure is a
//! [`EnrolFailure`] with a fixed text, and a gRPC failure keeps its status code only.
//!
//! [`Enrolment::boot_with_store`] saves each token through [`TokenStore`] and presents the saved,
//! unexpired token as the current one on the next boot, so a fleetd restart inside a live pod
//! enrols again. The server refuses a `ready` box that presents no token. A saved token the
//! server refuses is deleted and the boot continues without it.
//!
//! Inferred, not part of the design: a token that expired while the server was unreachable
//! leaves a `ready` box that no restart can enrol again, and only an admin delete frees it.

use std::fmt;
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_core::BoxName;
use fleet_core::box_token::is_token;
use fleet_proto::EnrolRefusal;
use fleet_proto::v1::EnrolBoxRequest;
use fleet_proto::v1::enrol_service_client::EnrolServiceClient;
use tokio::time::Instant;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;
use tonic::{Code, Request};
use zeroize::Zeroizing;

use crate::Error;
use crate::backoff::{Backoff, Random, SystemRandom};
use crate::enrol_store::TokenStore;
use crate::token::Token;
use crate::transport::endpoint;

/// Metadata header that carries the projected token. Never `authorization`.
pub const CLIENT_HEADER: &str = "x-fleet-client";

/// Most bytes read from the projected token file. A longer file is refused.
pub const MAX_TOKEN_FILE_BYTES: usize = 8 * 1024;

/// Largest `EnrolBox` reply fleetd decodes, in bytes.
pub const MAX_REPLY_BYTES: usize = 4 * 1024;

/// `TimeoutStartSec` of `deploy/fleetd-systemd.service`, in seconds.
///
/// It must exceed [`Timing::boot`] plus one [`Timing::attempt`], or systemd kills fleetd before
/// the boot deadline reports. A test reads the unit file and compares.
pub const UNIT_START_TIMEOUT_SECS: u64 = 180;

/// The exit status fleetd ends with when a restart cannot help.
///
/// That is an expired box token with every renewal failed, or a refusal the server marked as one
/// no retry changes ([`EnrolFailure::Refused`]). `RestartPreventExitStatus` of
/// `deploy/fleetd-systemd.service` names the same number, and a test reads the unit file and
/// compares.
pub const TERMINAL_EXIT_STATUS: u8 = 78;

/// Shortest wait [`Timing::renew_wait`] returns, so a reply that expires at once cannot spin.
pub const MIN_RENEW_WAIT: Duration = Duration::from_secs(1);

/// Waits and deadlines of the enrolment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Longest one attempt may take, the file read and the call together.
    pub attempt: Duration,
    /// Longest the first enrolment keeps retrying before startup fails.
    pub boot: Duration,
    /// Shortest wait before a renewal, whatever the server's expiry says.
    pub min_wait: Duration,
    /// Longest wait before a renewal, whatever the server's expiry says.
    pub max_wait: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            attempt: Duration::from_secs(30),
            boot: Duration::from_secs(120),
            min_wait: Duration::from_secs(30),
            max_wait: Duration::from_hours(24),
        }
    }
}

impl Timing {
    /// The wait before the next renewal: two thirds of `valid_for`, clamped to
    /// [`Timing::min_wait`] and [`Timing::max_wait`], and never past nine tenths of `valid_for`,
    /// but never under [`MIN_RENEW_WAIT`]. Arithmetic saturates for a huge `valid_for`.
    pub fn renew_wait(&self, valid_for: Duration) -> Duration {
        (valid_for / 3)
            .saturating_mul(2)
            .clamp(self.min_wait, self.max_wait.max(self.min_wait))
            .min(valid_for.saturating_mul(9) / 10)
            .max(MIN_RENEW_WAIT)
    }

    pub(crate) fn expiry(&self, started: Instant, valid_for: Duration) -> Instant {
        started
            .checked_add(valid_for)
            .unwrap_or_else(|| started + self.max_wait)
    }
}

/// Why one enrolment attempt failed. Every text is fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EnrolFailure {
    /// The projected token file does not exist.
    TokenFileMissing,
    /// The projected token file could not be read.
    TokenFileUnreadable,
    /// The projected token file is longer than [`MAX_TOKEN_FILE_BYTES`].
    TokenFileTooLarge,
    /// The projected token file is empty after trimming.
    TokenFileEmpty,
    /// The projected token file holds a byte outside the compact JWT alphabet.
    TokenFileInvalid,
    /// The server answered with this gRPC status code. The server's text is dropped.
    Rpc(Code),
    /// The attempt outlived its deadline.
    TimedOut,
    /// The reply did not hold a usable box name, token and expiry, or named another box.
    BadReply,
    /// The server refused for a reason no retry changes, marked with this [`EnrolRefusal`].
    Refused(EnrolRefusal),
    /// The box token expired and every renewal failed.
    TokenExpired,
    /// An own box has neither a saved token nor an enrol code file (ADR-0106).
    OwnCodeMissing,
    /// The own-box enrol code file is unreadable, too large or holds a byte outside the code
    /// alphabet.
    OwnCodeUnusable,
    /// The server refused an own-box code or token: unknown, used, expired or revoked.
    OwnRefused,
}

impl EnrolFailure {
    /// Whether no restart can change this failure, so fleetd exits with [`TERMINAL_EXIT_STATUS`].
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::TokenExpired
                | Self::Refused(_)
                | Self::OwnCodeMissing
                | Self::OwnCodeUnusable
                | Self::OwnRefused
        )
    }
}

impl fmt::Display for EnrolFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TokenFileMissing => f.write_str("projected token file is missing"),
            Self::TokenFileUnreadable => f.write_str("projected token file is unreadable"),
            Self::TokenFileTooLarge => f.write_str("projected token file is too large"),
            Self::TokenFileEmpty => f.write_str("projected token file is empty"),
            Self::TokenFileInvalid => f.write_str("projected token file is not a token"),
            Self::Rpc(code) => write!(f, "enrolment failed with status {code:?}"),
            Self::TimedOut => f.write_str("enrolment timed out"),
            Self::BadReply => f.write_str("enrolment reply is not usable"),
            Self::Refused(marker) => {
                write!(f, "enrolment refused by the server: {}", marker.as_str())
            }
            Self::TokenExpired => f.write_str("box token expired and could not be renewed"),
            Self::OwnCodeMissing => f.write_str("own box has no saved token and no enrol code"),
            Self::OwnCodeUnusable => f.write_str("own box enrol code file is not usable"),
            Self::OwnRefused => f.write_str("own box enrolment refused by the server"),
        }
    }
}

impl std::error::Error for EnrolFailure {}

/// One successful exchange.
pub struct Enrolled {
    /// The box name the server bound the token to.
    pub box_name: String,
    /// The new box token.
    pub token: Zeroizing<String>,
    /// How long the token stays valid, measured when the reply arrived.
    pub valid_for: Duration,
}

impl fmt::Debug for Enrolled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Enrolled")
            .field("box_name", &self.box_name)
            .field("valid_for", &self.valid_for)
            .finish_non_exhaustive()
    }
}

/// The `EnrolBox` call.
pub trait Enroller: Send + Sync {
    /// Exchanges `projected` for a box token. `current` is the box token being renewed, `None`
    /// on the first enrolment.
    fn enrol(
        &self,
        projected: &str,
        current: Option<&str>,
    ) -> impl Future<Output = Result<Enrolled, EnrolFailure>> + Send;
}

/// Calls `EnrolService.EnrolBox` over a lazy channel.
pub struct GrpcEnroller {
    channel: Channel,
}

impl fmt::Debug for GrpcEnroller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrpcEnroller").finish_non_exhaustive()
    }
}

impl GrpcEnroller {
    /// A caller for `url`. The connection opens on the first call. Call this inside a tokio
    /// runtime.
    ///
    /// # Errors
    ///
    /// Fails when `url` is not an endpoint. The error never holds the URL.
    pub fn new(url: &str) -> Result<Self, Error> {
        let endpoint = endpoint(url, None).map_err(|_| Error::InvalidValue {
            name: crate::enrol_config::ENROL_URL_ENV,
            value: String::from("<redacted>"),
        })?;
        Ok(Self {
            channel: endpoint.connect_lazy(),
        })
    }
}

pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .unwrap_or(0)
}

impl Enroller for GrpcEnroller {
    async fn enrol(
        &self,
        projected: &str,
        current: Option<&str>,
    ) -> Result<Enrolled, EnrolFailure> {
        let before = unix_now();
        let mut projected =
            MetadataValue::try_from(projected).map_err(|_| EnrolFailure::TokenFileInvalid)?;
        projected.set_sensitive(true);
        let mut request = Request::new(EnrolBoxRequest {
            box_token: current.map(str::to_owned),
        });
        request.metadata_mut().insert(CLIENT_HEADER, projected);
        let mut client = EnrolServiceClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_REPLY_BYTES);
        let reply = client
            .enrol_box(request)
            .await
            .map_err(|status| {
                EnrolRefusal::from_status(&status)
                    .map_or_else(|| EnrolFailure::Rpc(status.code()), EnrolFailure::Refused)
            })?
            .into_inner();
        let token = Zeroizing::new(reply.box_token);
        let valid_for = u64::try_from(reply.expires_at_unix.saturating_sub(before))
            .ok()
            .filter(|secs| *secs > 0)
            .map(Duration::from_secs);
        match (BoxName::new(&reply.box_name), valid_for) {
            (Ok(name), Some(valid_for)) if is_token(token.as_str()) => Ok(Enrolled {
                box_name: name.as_str().to_owned(),
                token,
                valid_for,
            }),
            _ => Err(EnrolFailure::BadReply),
        }
    }
}

/// Reads the projected token: at most [`MAX_TOKEN_FILE_BYTES`], trimmed, compact JWT alphabet
/// only, so no byte can reach a header or a log as anything but a token character.
///
/// Blocking: [`attempt`] runs it on the blocking pool so its deadline holds.
fn read_projected(path: &Path) -> Result<Zeroizing<String>, EnrolFailure> {
    let file = std::fs::File::open(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            EnrolFailure::TokenFileMissing
        } else {
            EnrolFailure::TokenFileUnreadable
        }
    })?;
    let mut raw = Zeroizing::new(Vec::new());
    file.take(MAX_TOKEN_FILE_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|_| EnrolFailure::TokenFileUnreadable)?;
    if raw.len() > MAX_TOKEN_FILE_BYTES {
        return Err(EnrolFailure::TokenFileTooLarge);
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|_| EnrolFailure::TokenFileInvalid)?
        .trim();
    if text.is_empty() {
        return Err(EnrolFailure::TokenFileEmpty);
    }
    if !text
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(EnrolFailure::TokenFileInvalid);
    }
    Ok(Zeroizing::new(text.to_owned()))
}

async fn attempt<E: Enroller>(
    enroller: &E,
    file: &Path,
    current: Option<&str>,
    limit: Duration,
) -> Result<(Enrolled, Instant), EnrolFailure> {
    let started = Instant::now();
    tokio::time::timeout(limit, async {
        let path = file.to_owned();
        let projected = tokio::task::spawn_blocking(move || read_projected(&path))
            .await
            .map_err(|_| EnrolFailure::TokenFileUnreadable)??;
        enroller
            .enrol(projected.as_str(), current)
            .await
            .map(|enrolled| (enrolled, started))
    })
    .await
    .unwrap_or(Err(EnrolFailure::TimedOut))
}

/// A box that enrolled and keeps its token fresh.
pub struct Enrolment<E, G = SystemRandom> {
    enroller: E,
    token_file: PathBuf,
    token: Token,
    box_name: String,
    valid_for: Duration,
    expires_at: Instant,
    store: Option<TokenStore>,
    backoff: Backoff<G>,
    timing: Timing,
}

fn save(store: Option<&TokenStore>, token: &str, valid_for: Duration) {
    let Some(store) = store else { return };
    let expires = unix_now().saturating_add(i64::try_from(valid_for.as_secs()).unwrap_or(0));
    if store.save(token, expires).is_err() {
        tracing::warn!("box token could not be saved, a restart will not re-enrol");
    }
}

impl<E, G> fmt::Debug for Enrolment<E, G> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Enrolment")
            .field("box_name", &self.box_name)
            .finish_non_exhaustive()
    }
}

impl<E: Enroller, G: Random> Enrolment<E, G> {
    /// Enrols for the first time, retrying on the backoff schedule until [`Timing::boot`] ends.
    ///
    /// Dropping the future abandons the enrolment with nothing left running.
    ///
    /// # Errors
    ///
    /// Returns the last [`EnrolFailure`] once the boot deadline passed.
    pub async fn boot(
        enroller: E,
        token_file: PathBuf,
        random: G,
        timing: Timing,
    ) -> Result<Self, EnrolFailure> {
        Self::boot_with_store(enroller, token_file, None, random, timing).await
    }

    /// Enrols like [`Enrolment::boot`], presenting the token saved in `store` as the current
    /// one when it is unexpired, and saving every token it receives. The server also answers
    /// `Unauthenticated` for a transient identity failure, so a refused saved token stays in
    /// memory and on disk: the attempt after the first refusal presents it again, and only the
    /// attempt after a second refusal in a row presents none. A success replaces the saved file.
    ///
    /// # Errors
    ///
    /// Returns the last [`EnrolFailure`] once the boot deadline passed.
    pub async fn boot_with_store(
        enroller: E,
        token_file: PathBuf,
        store: Option<TokenStore>,
        random: G,
        timing: Timing,
    ) -> Result<Self, EnrolFailure> {
        let mut backoff = Backoff::standard(random);
        let deadline = Instant::now() + timing.boot;
        let saved = store.as_ref().and_then(|store| store.load(unix_now()));
        let mut refused = 0_u32;
        loop {
            let current = saved
                .as_ref()
                .filter(|_| refused < 2)
                .map(|token| token.as_str());
            tracing::info!(renewing = current.is_some(), "enrol started");
            let attempted = Instant::now();
            match attempt(&enroller, &token_file, current, timing.attempt).await {
                Ok((reply, started)) => {
                    tracing::info!(
                        box_name = %reply.box_name,
                        duration_ms = u64::try_from(attempted.elapsed().as_millis())
                            .unwrap_or(u64::MAX),
                        "enrol finished"
                    );
                    save(store.as_ref(), reply.token.as_str(), reply.valid_for);
                    backoff.reset();
                    return Ok(Self {
                        enroller,
                        token_file,
                        token: Token::new(reply.token.as_str()),
                        box_name: reply.box_name,
                        valid_for: reply.valid_for,
                        expires_at: timing.expiry(started, reply.valid_for),
                        store,
                        backoff,
                        timing,
                    });
                }
                Err(failure) => {
                    if matches!(failure, EnrolFailure::Refused(_)) {
                        tracing::error!(%failure, "enrolment refused, not retrying");
                        return Err(failure);
                    }
                    tracing::warn!(%failure, "enrolment failed");
                    if saved.is_some() {
                        refused = if failure == EnrolFailure::Rpc(Code::Unauthenticated) {
                            (refused + 1) % 3
                        } else {
                            0
                        };
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(failure);
                    }
                    tokio::time::sleep(backoff.next_delay().min(deadline - now)).await;
                }
            }
        }
    }

    /// The box name the server assigned.
    pub fn box_name(&self) -> &str {
        &self.box_name
    }

    /// The shared token handle. Clones see every renewal.
    pub fn token(&self) -> Token {
        self.token.clone()
    }

    /// Renews the token until `stop` completes.
    ///
    /// Waits [`Timing::renew_wait`] of the last reply, then re-enrols with a fresh projected
    /// token and the current box token. A success swaps the new token into the shared handle and
    /// resets the backoff. A failure keeps the current token, logs the fixed failure and retries
    /// after the next backoff delay. A reply that names another box counts as a failure.
    ///
    /// # Errors
    ///
    /// Returns [`EnrolFailure::TokenExpired`] when a renewal fails after the token's expiry,
    /// after one error log line and removing the saved token.
    pub async fn renew(mut self, stop: impl Future<Output = ()>) -> Result<(), EnrolFailure> {
        tokio::pin!(stop);
        let mut wait = self.timing.renew_wait(self.valid_for);
        loop {
            let left = self.expires_at.saturating_duration_since(Instant::now());
            tokio::select! {
                () = &mut stop => return Ok(()),
                () = tokio::time::sleep(wait.min(left)) => {}
            }
            let current = self.token.current();
            let renewed = tokio::select! {
                () = &mut stop => return Ok(()),
                renewed = attempt(
                    &self.enroller,
                    &self.token_file,
                    Some(current.as_str()),
                    self.timing.attempt,
                ) => renewed,
            };
            drop(current);
            match renewed {
                Ok((enrolled, started)) if enrolled.box_name == self.box_name => {
                    self.token.set(enrolled.token.as_str());
                    save(
                        self.store.as_ref(),
                        enrolled.token.as_str(),
                        enrolled.valid_for,
                    );
                    self.expires_at = self.timing.expiry(started, enrolled.valid_for);
                    self.backoff.reset();
                    wait = self.timing.renew_wait(enrolled.valid_for);
                    tracing::info!("box token renewed");
                }
                other => {
                    let failure = other.err().unwrap_or(EnrolFailure::BadReply);
                    if matches!(failure, EnrolFailure::Refused(_)) {
                        tracing::error!(%failure, "renewal refused, not retrying");
                        return Err(failure);
                    }
                    if Instant::now() >= self.expires_at {
                        tracing::error!("box token expired and could not be renewed");
                        if let Some(store) = &self.store {
                            store.remove();
                        }
                        return Err(EnrolFailure::TokenExpired);
                    }
                    wait = self.backoff.next_delay();
                    tracing::warn!(%failure, "box token renewal failed, keeping the current token");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::*;

    struct Fixed(f64);

    impl Random for Fixed {
        fn next_unit(&mut self) -> f64 {
            self.0
        }
    }

    type Call = (String, Option<String>, Instant);

    #[derive(Clone, Default)]
    struct Fake {
        replies: Arc<Mutex<VecDeque<Result<Enrolled, EnrolFailure>>>>,
        calls: Arc<Mutex<Vec<Call>>>,
        hang: bool,
    }

    impl Fake {
        fn push(&self, reply: Result<Enrolled, EnrolFailure>) {
            self.replies.lock().expect("lock").push_back(reply);
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.lock().expect("lock").clone()
        }
    }

    impl Enroller for Fake {
        fn enrol(
            &self,
            projected: &str,
            current: Option<&str>,
        ) -> impl Future<Output = Result<Enrolled, EnrolFailure>> + Send {
            self.calls.lock().expect("lock").push((
                projected.to_owned(),
                current.map(str::to_owned),
                Instant::now(),
            ));
            let reply = self.replies.lock().expect("lock").pop_front();
            let hang = self.hang;
            async move {
                if hang {
                    std::future::pending::<()>().await;
                }
                reply.unwrap_or(Err(EnrolFailure::Rpc(Code::Unavailable)))
            }
        }
    }

    fn reply(name: &str, token: &str, secs: u64) -> Enrolled {
        Enrolled {
            box_name: name.to_owned(),
            token: Zeroizing::new(token.to_owned()),
            valid_for: Duration::from_secs(secs),
        }
    }

    fn file(content: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("token");
        std::fs::write(&path, content).expect("write");
        (dir, path)
    }

    async fn booted(fake: &Fake, path: &Path) -> Enrolment<Fake, Fixed> {
        Enrolment::boot(fake.clone(), path.to_owned(), Fixed(0.5), Timing::default())
            .await
            .expect("boot")
    }

    #[test]
    fn renew_wait_is_two_thirds_clamped() {
        let timing = Timing::default();
        assert_eq!(
            timing.renew_wait(Duration::from_hours(24)),
            Duration::from_hours(16)
        );
        assert_eq!(
            timing.renew_wait(Duration::from_secs(3)),
            Duration::from_millis(2_700)
        );
        assert_eq!(
            timing.renew_wait(Duration::from_secs(20)),
            Duration::from_secs(18)
        );
        assert_eq!(
            timing.renew_wait(Duration::from_hours(10 * 24)),
            Duration::from_hours(24)
        );
        let odd = Timing {
            min_wait: Duration::from_secs(50),
            max_wait: Duration::from_secs(10),
            ..Timing::default()
        };
        assert_eq!(
            odd.renew_wait(Duration::from_secs(600)),
            Duration::from_secs(50)
        );
    }

    #[test]
    fn token_file_failures_have_fixed_text() {
        let dir = tempfile::tempdir().expect("dir");
        assert_eq!(
            read_projected(&dir.path().join("none")).err(),
            Some(EnrolFailure::TokenFileMissing)
        );
        assert_eq!(
            read_projected(dir.path()).err(),
            Some(EnrolFailure::TokenFileUnreadable)
        );
        let secret = "SECRETSECRET";
        for (content, want) in [
            (String::new(), EnrolFailure::TokenFileEmpty),
            ("  \n\r\n ".to_owned(), EnrolFailure::TokenFileEmpty),
            (format!("{secret}\nsecond"), EnrolFailure::TokenFileInvalid),
            (
                format!("{secret}\r\nX-Evil: 1"),
                EnrolFailure::TokenFileInvalid,
            ),
            (format!("{secret}\u{85}x"), EnrolFailure::TokenFileInvalid),
            (format!("{secret}\u{2028}x"), EnrolFailure::TokenFileInvalid),
            (format!("{secret} b"), EnrolFailure::TokenFileInvalid),
            (format!("{secret}\0"), EnrolFailure::TokenFileInvalid),
            (format!("{secret}é"), EnrolFailure::TokenFileInvalid),
            (format!("Bearer {secret}"), EnrolFailure::TokenFileInvalid),
            (
                "a".repeat(MAX_TOKEN_FILE_BYTES + 1),
                EnrolFailure::TokenFileTooLarge,
            ),
            (
                format!("{secret}{}", "a".repeat(MAX_TOKEN_FILE_BYTES)),
                EnrolFailure::TokenFileTooLarge,
            ),
        ] {
            let (_dir, path) = file(&content);
            let got = read_projected(&path).err();
            assert_eq!(got, Some(want), "{content:?}");
            assert!(!format!("{want}").contains(secret));
        }
        let (_dir, bytes) = file("");
        std::fs::write(&bytes, [0xff, 0xfe]).expect("write");
        assert_eq!(
            read_projected(&bytes).err(),
            Some(EnrolFailure::TokenFileInvalid)
        );
    }

    #[test]
    fn token_file_is_trimmed_and_the_cap_is_inclusive() {
        let (_dir, path) = file("  aa.bb-cc_dd\n");
        assert_eq!(read_projected(&path).expect("read").as_str(), "aa.bb-cc_dd");
        let (_dir, exact) = file(&"a".repeat(MAX_TOKEN_FILE_BYTES));
        assert_eq!(
            read_projected(&exact).expect("read").len(),
            MAX_TOKEN_FILE_BYTES
        );
        let padded = format!("tok{}", " ".repeat(MAX_TOKEN_FILE_BYTES - 3));
        let (_dir, padded) = file(&padded);
        assert_eq!(read_projected(&padded).expect("read").as_str(), "tok");
    }

    #[tokio::test(start_paused = true)]
    async fn boot_enrols_without_a_box_token() {
        let (_dir, path) = file("proj1\n");
        let fake = Fake::default();
        fake.push(Ok(reply("alpha", "bt-1", 86_400)));
        let enrolment = booted(&fake, &path).await;
        assert_eq!(enrolment.box_name(), "alpha");
        assert_eq!(enrolment.token().current().as_str(), "bt-1");
        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "proj1");
        assert_eq!(calls[0].1, None);
    }

    #[tokio::test(start_paused = true)]
    async fn boot_retries_refusals_on_the_backoff_schedule() {
        let (_dir, path) = file("proj1");
        let fake = Fake::default();
        fake.push(Err(EnrolFailure::Rpc(Code::Unauthenticated)));
        fake.push(Err(EnrolFailure::Rpc(Code::Unauthenticated)));
        fake.push(Err(EnrolFailure::Rpc(Code::Unauthenticated)));
        fake.push(Ok(reply("alpha", "bt-1", 86_400)));
        let _ = booted(&fake, &path).await;
        let calls = fake.calls();
        assert_eq!(calls.len(), 4);
        let gaps: Vec<Duration> = calls.windows(2).map(|w| w[1].2 - w[0].2).collect();
        assert_eq!(
            gaps,
            [
                Duration::from_millis(500),
                Duration::from_secs(1),
                Duration::from_secs(2)
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn boot_gives_up_at_the_deadline_with_the_last_failure() {
        let (_dir, path) = file("proj1");
        let fake = Fake::default();
        let timing = Timing {
            boot: Duration::from_secs(20),
            ..Timing::default()
        };
        let start = Instant::now();
        let got = Enrolment::boot(fake.clone(), path, Fixed(0.5), timing).await;
        assert_eq!(got.err(), Some(EnrolFailure::Rpc(Code::Unavailable)));
        assert_eq!(start.elapsed(), Duration::from_secs(20));
        assert!(fake.calls().len() > 2);
    }

    #[tokio::test(start_paused = true)]
    async fn boot_reports_each_unreadable_file_state_and_recovers() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("token");
        let fake = Fake::default();
        fake.push(Ok(reply("alpha", "bt-1", 86_400)));
        let timing = Timing {
            boot: Duration::from_secs(5),
            ..Timing::default()
        };
        let missing = Enrolment::boot(fake.clone(), path.clone(), Fixed(0.5), timing).await;
        assert_eq!(missing.err(), Some(EnrolFailure::TokenFileMissing));
        assert_eq!(fake.calls().len(), 0);
        std::fs::write(&path, "proj2").expect("write");
        let _ = booted(&fake, &path).await;
        assert_eq!(fake.calls()[0].0, "proj2");
    }

    #[tokio::test(start_paused = true)]
    async fn an_attempt_has_a_deadline() {
        let (_dir, path) = file("proj1");
        let fake = Fake {
            hang: true,
            ..Fake::default()
        };
        let start = Instant::now();
        let got = attempt(&fake, &path, None, Duration::from_secs(30)).await;
        assert_eq!(got.err(), Some(EnrolFailure::TimedOut));
        assert_eq!(start.elapsed(), Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_presents_the_current_box_token_and_a_fresh_projected_one() {
        let (_dir, path) = file("proj1");
        let fake = Fake::default();
        fake.push(Ok(reply("alpha", "bt-1", 3_000)));
        fake.push(Ok(reply("alpha", "bt-2", 3_000)));
        fake.push(Ok(reply("alpha", "bt-3", 3_000)));
        let enrolment = booted(&fake, &path).await;
        let token = enrolment.token();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(enrolment.renew(async {
            let _ = stopped.await;
        }));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(fake.calls().len(), 1);
        std::fs::write(&path, "proj2").expect("write");
        tokio::time::sleep(Duration::from_secs(2_000)).await;
        assert_eq!(fake.calls().len(), 2);
        assert_eq!(token.current().as_str(), "bt-2");
        std::fs::write(&path, "proj3").expect("write");
        tokio::time::sleep(Duration::from_secs(2_000)).await;
        let calls = fake.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[1].0, "proj2");
        assert_eq!(calls[1].1.as_deref(), Some("bt-1"));
        assert_eq!(calls[2].0, "proj3");
        assert_eq!(calls[2].1.as_deref(), Some("bt-2"));
        assert_eq!(calls[2].2 - calls[1].2, Duration::from_secs(2_000));
        assert_eq!(token.current().as_str(), "bt-3");
        let _ = stop.send(());
        task.await.expect("renew ends").expect("renewed until stop");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_renewal_keeps_the_last_good_token_and_backs_off() {
        let (_dir, path) = file("proj1");
        let fake = Fake::default();
        fake.push(Ok(reply("alpha", "bt-1", 3_000)));
        fake.push(Err(EnrolFailure::Rpc(Code::Unauthenticated)));
        fake.push(Err(EnrolFailure::Rpc(Code::Unauthenticated)));
        fake.push(Ok(reply("alpha", "bt-2", 3_000)));
        let enrolment = booted(&fake, &path).await;
        let token = enrolment.token();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(enrolment.renew(async {
            let _ = stopped.await;
        }));
        tokio::time::sleep(Duration::from_millis(2_000_100)).await;
        assert_eq!(fake.calls().len(), 2);
        assert_eq!(token.current().as_str(), "bt-1");
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(fake.calls().len(), 4);
        assert_eq!(token.current().as_str(), "bt-2");
        let calls = fake.calls();
        assert_eq!(calls[2].2 - calls[1].2, Duration::from_millis(500));
        assert_eq!(calls[3].2 - calls[2].2, Duration::from_secs(1));
        assert_eq!(calls[3].1.as_deref(), Some("bt-1"));
        let _ = stop.send(());
        task.await.expect("renew ends").expect("renewed until stop");
    }

    #[tokio::test(start_paused = true)]
    async fn a_success_resets_the_backoff() {
        let (_dir, path) = file("proj1");
        let fake = Fake::default();
        fake.push(Ok(reply("alpha", "bt-1", 300)));
        fake.push(Err(EnrolFailure::TimedOut));
        fake.push(Err(EnrolFailure::TimedOut));
        fake.push(Ok(reply("alpha", "bt-2", 300)));
        fake.push(Err(EnrolFailure::TimedOut));
        fake.push(Ok(reply("alpha", "bt-3", 300)));
        let enrolment = booted(&fake, &path).await;
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(enrolment.renew(async {
            let _ = stopped.await;
        }));
        tokio::time::sleep(Duration::from_secs(410)).await;
        let calls = fake.calls();
        assert_eq!(calls.len(), 6);
        assert_eq!(calls[2].2 - calls[1].2, Duration::from_millis(500));
        assert_eq!(calls[3].2 - calls[2].2, Duration::from_secs(1));
        assert_eq!(calls[4].2 - calls[3].2, Duration::from_secs(200));
        assert_eq!(calls[5].2 - calls[4].2, Duration::from_millis(500));
        let _ = stop.send(());
        task.await.expect("renew ends").expect("renewed until stop");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reply_naming_another_box_is_rejected() {
        let (_dir, path) = file("proj1");
        let fake = Fake::default();
        fake.push(Ok(reply("alpha", "bt-1", 300)));
        fake.push(Ok(reply("beta", "bt-evil", 300)));
        let enrolment = booted(&fake, &path).await;
        let token = enrolment.token();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(enrolment.renew(async {
            let _ = stopped.await;
        }));
        tokio::time::sleep(Duration::from_secs(201)).await;
        assert!(fake.calls().len() >= 2);
        assert_eq!(token.current().as_str(), "bt-1");
        let _ = stop.send(());
        task.await.expect("renew ends").expect("renewed until stop");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_while_sleeping_arms_nothing() {
        let (_dir, path) = file("proj1");
        let fake = Fake::default();
        fake.push(Ok(reply("alpha", "bt-1", 300)));
        let enrolment = booted(&fake, &path).await;
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(enrolment.renew(async {
            let _ = stopped.await;
        }));
        tokio::time::sleep(Duration::from_secs(10)).await;
        let _ = stop.send(());
        task.await.expect("renew ends").expect("renewed until stop");
        tokio::time::sleep(Duration::from_secs(100_000)).await;
        assert_eq!(fake.calls().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_mid_renewal_ends_the_attempt() {
        let (_dir, path) = file("proj1");
        let fake = Fake::default();
        fake.push(Ok(reply("alpha", "bt-1", 300)));
        let enrolment = booted(&fake, &path).await;
        let hanging = Fake {
            hang: true,
            replies: fake.replies.clone(),
            calls: fake.calls.clone(),
        };
        let enrolment = Enrolment {
            enroller: hanging,
            token_file: enrolment.token_file,
            token: enrolment.token,
            box_name: enrolment.box_name,
            valid_for: enrolment.valid_for,
            expires_at: enrolment.expires_at,
            store: None,
            backoff: enrolment.backoff,
            timing: enrolment.timing,
        };
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(enrolment.renew(async {
            let _ = stopped.await;
        }));
        tokio::time::sleep(Duration::from_secs(205)).await;
        assert_eq!(fake.calls().len(), 2);
        let _ = stop.send(());
        task.await.expect("renew ends").expect("renewed until stop");
        tokio::time::sleep(Duration::from_secs(100_000)).await;
        assert_eq!(fake.calls().len(), 2);
    }

    #[test]
    fn the_unit_start_timeout_covers_the_boot_deadline_and_one_attempt() {
        let unit = include_str!("../../../deploy/fleetd-systemd.service");
        let secs: u64 = unit
            .lines()
            .find_map(|line| line.strip_prefix("TimeoutStartSec="))
            .and_then(|value| value.trim().parse().ok())
            .expect("TimeoutStartSec in seconds");
        assert_eq!(secs, UNIT_START_TIMEOUT_SECS);
        let timing = Timing::default();
        assert!(Duration::from_secs(secs) > timing.boot + timing.attempt);
    }

    fn real(n: u64) -> String {
        format!("fbx_{n:064x}")
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_saved_token_stays_until_an_attempt_without_it_succeeds() {
        let (_dir, path) = file("proj1");
        let store_dir = tempfile::tempdir().expect("dir");
        let store_path = store_dir.path().join("box-token");
        let store = TokenStore::new(&store_path);
        store.save(&real(1), unix_now() + 1_000).expect("save");
        let fake = Fake::default();
        fake.push(Err(EnrolFailure::Rpc(Code::Unauthenticated)));
        fake.push(Ok(reply("alpha", &real(2), 86_400)));
        Enrolment::boot_with_store(
            fake.clone(),
            path.clone(),
            Some(store.clone()),
            Fixed(0.5),
            Timing::default(),
        )
        .await
        .expect("boot");
        assert_eq!(fake.calls()[1].1.as_deref(), Some(real(1).as_str()));

        store.save(&real(1), unix_now() + 1_000).expect("save");
        let refusing = Fake::default();
        for _ in 0..3 {
            refusing.push(Err(EnrolFailure::Rpc(Code::Unauthenticated)));
        }
        refusing.push(Ok(reply("alpha", &real(3), 86_400)));
        let enrolment = Enrolment::boot_with_store(
            refusing.clone(),
            path,
            Some(store.clone()),
            Fixed(0.5),
            Timing::default(),
        )
        .await
        .expect("boot");
        let calls = refusing.calls();
        assert_eq!(calls[2].1, None);
        assert_eq!(calls[3].1.as_deref(), Some(real(1).as_str()));
        assert_eq!(enrolment.token().current().as_str(), real(3));
        assert_eq!(store.load(unix_now()).expect("saved").as_str(), real(3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_boot_that_never_succeeds_keeps_the_saved_token_file() {
        let (_dir, path) = file("proj1");
        let store_dir = tempfile::tempdir().expect("dir");
        let store = TokenStore::new(store_dir.path().join("box-token"));
        store.save(&real(1), unix_now() + 1_000).expect("save");
        let fake = Fake::default();
        for _ in 0..40 {
            fake.push(Err(EnrolFailure::Rpc(Code::Unauthenticated)));
        }
        let got = Enrolment::boot_with_store(
            fake,
            path,
            Some(store.clone()),
            Fixed(0.5),
            Timing::default(),
        )
        .await;
        assert_eq!(got.err(), Some(EnrolFailure::Rpc(Code::Unauthenticated)));
        assert_eq!(store.load(unix_now()).expect("kept").as_str(), real(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_huge_expiry_does_not_panic() {
        let (_dir, path) = file("proj1");
        let fake = Fake::default();
        fake.push(Ok(reply("alpha", "bt-1", u64::MAX)));
        let _ = booted(&fake, &path).await;
        let timing = Timing::default();
        assert!(timing.renew_wait(Duration::MAX) <= timing.max_wait);
    }

    #[test]
    fn a_zero_valid_for_does_not_make_the_renewal_spin() {
        assert!(Timing::default().renew_wait(Duration::ZERO) >= MIN_RENEW_WAIT);
    }

    #[tokio::test(start_paused = true)]
    async fn no_renewal_sleep_runs_past_the_expiry() {
        let (_dir, path) = file("proj1");
        let fake = Fake::default();
        fake.push(Ok(reply("alpha", "bt-1", 300)));
        let enrolment = booted(&fake, &path).await;
        let start = Instant::now();
        let got = enrolment.renew(std::future::pending()).await;
        assert_eq!(got, Err(EnrolFailure::TokenExpired));
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_secs(300), "{elapsed:?}");
        assert!(
            elapsed <= Duration::from_secs(300) + Duration::from_millis(1),
            "{elapsed:?}"
        );
    }

    #[test]
    fn the_unit_stops_restarting_on_the_terminal_exit_status() {
        let unit = include_str!("../../../deploy/fleetd-systemd.service");
        let status: u8 = unit
            .lines()
            .find_map(|line| line.strip_prefix("RestartPreventExitStatus="))
            .and_then(|value| value.trim().parse().ok())
            .expect("RestartPreventExitStatus in one number");
        assert_eq!(status, TERMINAL_EXIT_STATUS);
        for failure in [
            EnrolFailure::TokenExpired,
            EnrolFailure::Refused(EnrolRefusal::WrongState),
        ] {
            assert_eq!(Error::Enrol(failure).exit_status(), TERMINAL_EXIT_STATUS);
        }
        for failure in [
            EnrolFailure::TimedOut,
            EnrolFailure::Rpc(Code::Unauthenticated),
        ] {
            assert_eq!(Error::Enrol(failure).exit_status(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_ends_with_a_terminal_failure_once_the_token_expired() {
        let (_dir, path) = file("proj1");
        let fake = Fake::default();
        fake.push(Ok(reply("alpha", "bt-1", 300)));
        let enrolment = booted(&fake, &path).await;
        let start = Instant::now();
        let got = enrolment.renew(std::future::pending()).await;
        assert_eq!(got, Err(EnrolFailure::TokenExpired));
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_secs(300), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(300 + 400), "{elapsed:?}");
        assert!(fake.calls().len() > 2);
    }

    #[test]
    fn debug_hides_tokens() {
        let enrolled = Enrolled {
            box_name: "alpha".to_owned(),
            token: Zeroizing::new("SECRETSECRET".to_owned()),
            valid_for: Duration::from_secs(1),
        };
        assert!(!format!("{enrolled:?}").contains("SECRETSECRET"));
    }
}
