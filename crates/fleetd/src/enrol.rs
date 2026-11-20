//! Managed-box enrolment (ADR-0089): the first `EnrolBox` call at boot and the renewal task.
//!
//! [`Enrolment::boot`] reads the projected `ServiceAccount` token, calls `EnrolBox` and returns
//! the box name and a shared [`Token`] that every gRPC client reads at call time.
//! [`Enrolment::renew`] re-enrols at two thirds of the token's remaining life with a fresh
//! projected token and the current box token, and swaps the new value into the shared handle.
//!
//! A failed renewal keeps the last good token and retries on the full-jitter schedule of
//! [`crate::backoff`], reset only after a success. Each attempt, the file read included, has a
//! deadline. The wait before a renewal comes from the server's expiry, so it is clamped to
//! [`Timing::min_wait`] and [`Timing::max_wait`]. The renewal task arms its timers inside its own
//! future: dropping it, or completing `stop`, leaves nothing running.
//!
//! No token, file content or server text reaches an error or a log line. A failure is a
//! [`EnrolFailure`] with a fixed text, and a gRPC failure keeps its status code only.
//!
//! Inferred, not part of the design: a restarted fleetd holds no box token, and the server
//! refuses an enrol of a `ready` box that presents none, so a restart inside a live pod cannot
//! enrol again.

use std::fmt;
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fleet_core::BoxName;
use fleet_core::box_token::is_token;
use fleet_proto::v1::EnrolBoxRequest;
use fleet_proto::v1::enrol_service_client::EnrolServiceClient;
use tokio::time::Instant;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;
use tonic::{Code, Request};
use zeroize::Zeroizing;

use crate::Error;
use crate::backoff::{Backoff, Random, SystemRandom};
use crate::token::Token;
use crate::transport::endpoint;

/// Metadata header that carries the projected token. Never `authorization`.
pub const CLIENT_HEADER: &str = "x-fleet-client";

/// Most bytes read from the projected token file. A longer file is refused.
pub const MAX_TOKEN_FILE_BYTES: usize = 8 * 1024;

/// Largest `EnrolBox` reply fleetd decodes, in bytes.
pub const MAX_REPLY_BYTES: usize = 4 * 1024;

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
            max_wait: Duration::from_secs(24 * 60 * 60),
        }
    }
}

impl Timing {
    /// The wait before the next renewal: two thirds of `valid_for`, clamped.
    pub fn renew_wait(&self, valid_for: Duration) -> Duration {
        (valid_for / 3 * 2).clamp(self.min_wait, self.max_wait.max(self.min_wait))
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

fn unix_now() -> i64 {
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
            .map_err(|status| EnrolFailure::Rpc(status.code()))?
            .into_inner();
        let token = Zeroizing::new(reply.box_token);
        let valid_for = u64::try_from(reply.expires_at_unix.saturating_sub(unix_now()))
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
/// The read is a plain blocking read of a small file on a memory-backed volume.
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
) -> Result<Enrolled, EnrolFailure> {
    tokio::time::timeout(limit, async {
        let projected = read_projected(file)?;
        enroller.enrol(projected.as_str(), current).await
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
    backoff: Backoff<G>,
    timing: Timing,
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
        let mut backoff = Backoff::standard(random);
        let deadline = Instant::now() + timing.boot;
        loop {
            match attempt(&enroller, &token_file, None, timing.attempt).await {
                Ok(reply) => {
                    tracing::info!(box_name = %reply.box_name, "box enrolled");
                    backoff.reset();
                    return Ok(Self {
                        enroller,
                        token_file,
                        token: Token::new(reply.token.as_str()),
                        box_name: reply.box_name,
                        valid_for: reply.valid_for,
                        backoff,
                        timing,
                    });
                }
                Err(failure) => {
                    tracing::warn!(%failure, "enrolment failed");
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
    pub async fn renew(mut self, stop: impl Future<Output = ()>) {
        tokio::pin!(stop);
        let mut wait = self.timing.renew_wait(self.valid_for);
        loop {
            tokio::select! {
                () = &mut stop => return,
                () = tokio::time::sleep(wait) => {}
            }
            let current = self.token.current();
            let renewed = tokio::select! {
                () = &mut stop => return,
                renewed = attempt(
                    &self.enroller,
                    &self.token_file,
                    Some(current.as_str()),
                    self.timing.attempt,
                ) => renewed,
            };
            drop(current);
            match renewed {
                Ok(enrolled) if enrolled.box_name == self.box_name => {
                    self.token.set(enrolled.token.as_str());
                    self.backoff.reset();
                    wait = self.timing.renew_wait(enrolled.valid_for);
                    tracing::info!("box token renewed");
                }
                other => {
                    let failure = other.err().unwrap_or(EnrolFailure::BadReply);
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
            timing.renew_wait(Duration::from_secs(86_400)),
            Duration::from_secs(57_600)
        );
        assert_eq!(
            timing.renew_wait(Duration::from_secs(3)),
            Duration::from_secs(30)
        );
        assert_eq!(
            timing.renew_wait(Duration::from_secs(10 * 86_400)),
            Duration::from_secs(86_400)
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
        task.await.expect("renew ends");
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
        task.await.expect("renew ends");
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
        task.await.expect("renew ends");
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
        task.await.expect("renew ends");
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
        task.await.expect("renew ends");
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
        task.await.expect("renew ends");
        tokio::time::sleep(Duration::from_secs(100_000)).await;
        assert_eq!(fake.calls().len(), 2);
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
