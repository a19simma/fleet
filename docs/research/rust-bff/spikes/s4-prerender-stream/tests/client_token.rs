//! Client token file: startup load, the 30 s reread, rotation into the next upstream call, and redaction.

#[expect(dead_code, reason = "this binary uses only part of the shared fake")]
mod fake;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use fake::Fake;
use s4_prerender_stream::{
    CLIENT_TOKEN_REFRESH, ClientToken, ClientTokenError, Credentials, MAX_CLIENT_TOKEN_LEN,
    Refresh, Upstream,
    fleet::v1::{GetSessionRequest, fleet_session_client::FleetSessionClient},
};
use tonic::transport::Channel;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const WAIT: Duration = Duration::from_secs(5);
const MAX_YIELDS: usize = 1000;
const OLD: &str = "old-SECRET-token-0123";
const NEW: &str = "new-SECRET-token-4567";

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> std::io::Result<Self> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "s4-client-token-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn token(&self) -> PathBuf {
        self.0.join("token")
    }

    fn write(&self, contents: &[u8]) -> std::io::Result<()> {
        let staged = self.0.join("token.next");
        std::fs::write(&staged, contents)?;
        std::fs::rename(staged, self.token())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Warnings = Arc<Mutex<Vec<String>>>;

fn start(token: &ClientToken, path: &Path) -> (Refresh, Warnings) {
    let warnings = Warnings::default();
    let sink = Arc::clone(&warnings);
    let refresh = token.spawn_refresh(path.to_owned(), CLIENT_TOKEN_REFRESH, move |error| {
        sink.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(error.to_string());
    });
    (refresh, warnings)
}

fn warning_count(warnings: &Warnings) -> usize {
    warnings
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .len()
}

async fn one_interval() {
    tokio::time::advance(CLIENT_TOKEN_REFRESH + Duration::from_secs(1)).await;
}

async fn until(what: &str, mut done: impl FnMut() -> bool) -> TestResult {
    for _ in 0..MAX_YIELDS {
        if done() {
            return Ok(());
        }
        tokio::task::yield_now().await;
    }
    Err(format!("{what}: not reached after {MAX_YIELDS} yields").into())
}

async fn settle() {
    for _ in 0..MAX_YIELDS {
        tokio::task::yield_now().await;
    }
}

async fn sent_client(
    upstream: &Upstream,
    fake: &Fake,
) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
    let before = fake.calls().len();
    let mut client = FleetSessionClient::new(upstream.intercepted(Credentials::Anonymous));
    tokio::time::timeout(WAIT, client.get_session(GetSessionRequest {})).await??;
    let calls = fake.calls();
    let [call] = calls.get(before..).unwrap_or_default() else {
        return Err("expected exactly one new call".into());
    };
    Ok(call.client.clone())
}

#[test]
fn load_refuses_missing_empty_over_cap_and_illegal_files() -> TestResult {
    let dir = Scratch::new("load")?;
    assert_eq!(
        ClientToken::load(&dir.token()).err(),
        Some(ClientTokenError::Unreadable)
    );
    let cases: [(&str, Vec<u8>, ClientTokenError); 5] = [
        ("empty", Vec::new(), ClientTokenError::Empty),
        (
            "over cap",
            vec![b'a'; MAX_CLIENT_TOKEN_LEN + 1],
            ClientTokenError::TooLong,
        ),
        (
            "far over cap",
            vec![b'a'; MAX_CLIENT_TOKEN_LEN * 4],
            ClientTokenError::TooLong,
        ),
        (
            "trailing newline",
            format!("{OLD}\n").into_bytes(),
            ClientTokenError::IllegalByte,
        ),
        (
            "non-ascii byte",
            [OLD.as_bytes(), b"\xc3\xa9"].concat(),
            ClientTokenError::IllegalByte,
        ),
    ];
    for (name, contents, want) in cases {
        dir.write(&contents)?;
        assert_eq!(ClientToken::load(&dir.token()).err(), Some(want), "{name}");
    }
    dir.write(&vec![b'a'; MAX_CLIENT_TOKEN_LEN])?;
    assert!(
        ClientToken::load(&dir.token()).is_ok(),
        "exactly at the cap"
    );
    dir.write(OLD.as_bytes())?;
    assert!(ClientToken::load(&dir.token())?.holds(OLD));
    Ok(())
}

#[tokio::test]
async fn every_call_carries_the_token_cached_at_call_time() -> TestResult {
    let dir = Scratch::new("per-call")?;
    dir.write(OLD.as_bytes())?;
    let token = ClientToken::load(&dir.token())?;
    let fake = Fake::start().await?;
    let channel = Channel::from_shared(fake.uri())?.connect_lazy();
    let upstream = Upstream::new(channel, WAIT, token.clone());
    assert!(
        sent_client(&upstream, &fake).await? == [OLD],
        "first call header differs"
    );
    dir.write(NEW.as_bytes())?;
    token.reload(&dir.token())?;
    assert!(
        sent_client(&upstream, &fake).await? == [NEW],
        "rotated call header differs"
    );
    Ok(())
}

#[tokio::test]
async fn after_the_refresh_interval_the_next_call_carries_the_rewritten_token() -> TestResult {
    let dir = Scratch::new("rotate")?;
    dir.write(OLD.as_bytes())?;
    let token = ClientToken::load(&dir.token())?;
    let fake = Fake::start().await?;
    let channel = Channel::from_shared(fake.uri())?.connect().await?;
    let upstream = Upstream::new(channel, WAIT, token.clone());
    assert!(
        sent_client(&upstream, &fake).await? == [OLD],
        "first call header differs"
    );
    tokio::time::pause();
    let (_refresh, warnings) = start(&token, &dir.token());
    dir.write(NEW.as_bytes())?;
    settle().await;
    assert!(token.holds(OLD), "reread before the interval elapsed");
    one_interval().await;
    until("rewritten token cached", || token.holds(NEW)).await?;
    tokio::time::resume();
    assert!(
        sent_client(&upstream, &fake).await? == [NEW],
        "next call header differs"
    );
    assert_eq!(warning_count(&warnings), 0);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_failed_reread_keeps_the_last_token_and_warns_without_it() -> TestResult {
    let dir = Scratch::new("keep")?;
    dir.write(OLD.as_bytes())?;
    let token = ClientToken::load(&dir.token())?;
    let (_refresh, warnings) = start(&token, &dir.token());
    let mut over = OLD.as_bytes().to_vec();
    over.resize(MAX_CLIENT_TOKEN_LEN + 1, b'a');
    let rereads: [(&str, Option<Vec<u8>>); 5] = [
        ("removed", None),
        ("empty", Some(Vec::new())),
        ("over cap", Some(over)),
        ("trailing newline", Some(format!("{NEW}\n").into_bytes())),
        ("non-ascii byte", Some([NEW.as_bytes(), b"\xff"].concat())),
    ];
    for (n, (name, contents)) in rereads.into_iter().enumerate() {
        match contents {
            Some(bytes) => dir.write(&bytes)?,
            None => std::fs::remove_file(dir.token())?,
        }
        one_interval().await;
        until(name, || warning_count(&warnings) > n).await?;
        assert!(token.holds(OLD), "{name}: cached token changed");
    }
    let logged = warnings
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        logged,
        [
            "client token file is unreadable",
            "client token file is empty",
            "client token file is too long",
            "client token file holds a byte outside visible ASCII",
            "client token file holds a byte outside visible ASCII",
        ]
    );
    for line in &logged {
        assert!(!line.contains("SECRET"), "a warning leaks the token");
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn dropping_the_refresh_owner_stops_the_reread() -> TestResult {
    let dir = Scratch::new("drop")?;
    dir.write(OLD.as_bytes())?;
    let token = ClientToken::load(&dir.token())?;
    let (refresh, warnings) = start(&token, &dir.token());
    drop(refresh);
    dir.write(NEW.as_bytes())?;
    for _ in 0..3 {
        one_interval().await;
        settle().await;
    }
    assert!(token.holds(OLD), "a dropped refresh still reread the file");
    assert_eq!(warning_count(&warnings), 0);
    Ok(())
}
