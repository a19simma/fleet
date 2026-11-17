//! The production [`ArchiveFetcher`]: archive downloads through the egress policy.
//!
//! [`PolicyArchiveFetcher`] drives the async [`Fetcher`] from the blocking [`Stager`]. Each
//! download gets its own fetch policy: an allow-list of exactly the host the caller passes, the
//! host of the signed `Target.url` (ADR-0085). The fetch core checks it on the first URL and on
//! every redirect hop before it resolves or connects, so a redirect to any other host, or to an
//! IP literal, ends the download without a connection. The fetch core takes
//! `https` on port 443 only and caps the redirect hops at [`MAX_ARCHIVE_REDIRECTS`].
//!
//! [`ArchiveFetcher::get`] blocks on the runtime handle, so call it from a blocking thread
//! (`spawn_blocking`), never from an async task. Extraction of the archive is a later step.
//!
//! [`Stager`]: super::Stager

use std::io::{self, Read};
use std::sync::Arc;
use std::time::Duration;

use rustls::ClientConfig;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::{ArchiveFetcher, ArchiveResponse, MAX_ARCHIVE_BYTES};
use crate::fetch::{
    Dialer, FetchError, FetchStream, Fetcher, Resolver, SystemResolver, TcpDialer,
    webpki_tls_config,
};
use crate::fetch_policy::{FetchCaps, FetchPolicy, HostPattern};

/// Most redirect hops one archive download follows.
pub const MAX_ARCHIVE_REDIRECTS: u8 = 5;

/// Longest time for one archive download, redirects and body included.
pub const ARCHIVE_TOTAL_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Longest time to open one connection.
pub const ARCHIVE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const CHUNK_QUEUE: usize = 4;

/// The caps of an archive download: [`MAX_ARCHIVE_BYTES`] on the wire, [`ARCHIVE_TOTAL_TIMEOUT`]
/// for the whole download and [`MAX_ARCHIVE_REDIRECTS`] hops.
#[must_use]
pub fn archive_caps() -> FetchCaps {
    FetchCaps {
        max_body_bytes: MAX_ARCHIVE_BYTES,
        max_decoded_bytes: MAX_ARCHIVE_BYTES,
        connect_timeout: ARCHIVE_CONNECT_TIMEOUT,
        total_timeout: ARCHIVE_TOTAL_TIMEOUT,
        max_redirects: MAX_ARCHIVE_REDIRECTS,
        ..FetchCaps::default()
    }
}

/// An [`ArchiveFetcher`] over the egress-policy [`Fetcher`].
#[derive(Debug)]
pub struct PolicyArchiveFetcher<R, D> {
    caps: FetchCaps,
    resolver: R,
    dialer: D,
    tls: Arc<ClientConfig>,
    handle: Handle,
}

impl PolicyArchiveFetcher<SystemResolver, TcpDialer> {
    /// The production fetcher: system DNS, plain TCP and webpki roots. Each download reaches
    /// only the host passed to [`ArchiveFetcher::get`].
    #[must_use]
    pub fn system(handle: Handle) -> Self {
        Self::with_parts(
            handle,
            archive_caps(),
            SystemResolver,
            TcpDialer,
            webpki_tls_config(),
        )
    }
}

impl<R: Resolver + Clone + 'static, D: Dialer + Clone + 'static> PolicyArchiveFetcher<R, D> {
    /// A fetcher over explicit caps, resolver, dialer and TLS config. Tests inject a loopback
    /// dialer and their own roots here; nothing reads the environment.
    #[must_use]
    pub const fn with_parts(
        handle: Handle,
        caps: FetchCaps,
        resolver: R,
        dialer: D,
        tls: Arc<ClientConfig>,
    ) -> Self {
        Self {
            caps,
            resolver,
            dialer,
            tls,
            handle,
        }
    }
}

type Chunk = io::Result<Vec<u8>>;

struct ChunkReader {
    rx: mpsc::Receiver<Chunk>,
    pump: JoinHandle<()>,
    current: io::Cursor<Vec<u8>>,
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.current.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            match self.rx.blocking_recv() {
                Some(Ok(chunk)) => self.current = io::Cursor::new(chunk),
                Some(Err(err)) => return Err(err),
                None => return Ok(0),
            }
        }
    }
}

impl Drop for ChunkReader {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

/// Moves chunks from `stream` into `tx`. A full queue blocks it with no timeout of its own, and
/// dropping the reader aborts it.
async fn pump(mut stream: FetchStream, tx: mpsc::Sender<Chunk>) {
    loop {
        match stream.next_chunk().await {
            Ok(Some(chunk)) => {
                if tx.send(Ok(chunk.to_vec())).await.is_err() {
                    return;
                }
            }
            Ok(None) => return,
            Err(err) => {
                let _ = tx.send(Err(io::Error::other(err))).await;
                return;
            }
        }
    }
}

impl<R: Resolver + Clone + 'static, D: Dialer + Clone + 'static> ArchiveFetcher
    for PolicyArchiveFetcher<R, D>
{
    /// Fetches under a fresh policy that allows `host` alone. A `host` that is not one exact
    /// host name is refused before any lookup. The returned `final_url` is `https://<host>/` of
    /// the connected host. The path and query of the request are not kept.
    fn get(&self, url: &str, host: &str) -> io::Result<ArchiveResponse> {
        let Ok(allow @ HostPattern::Exact(_)) = HostPattern::parse(host) else {
            return Err(io::Error::other(FetchError::HostNotPermitted));
        };
        let fetcher = Fetcher::new(
            FetchPolicy::Allowlist(vec![allow]),
            self.caps,
            self.resolver.clone(),
            self.dialer.clone(),
            Arc::clone(&self.tls),
        );
        let stream = self
            .handle
            .block_on(fetcher.open(url))
            .map_err(io::Error::other)?;
        let final_url = format!("https://{}/", stream.host());
        let (tx, rx) = mpsc::channel(CHUNK_QUEUE);
        let pump = self.handle.spawn(pump(stream, tx));
        Ok(ArchiveResponse {
            final_url,
            body: Box::new(ChunkReader {
                rx,
                pump,
                current: io::Cursor::new(Vec::new()),
            }),
        })
    }
}
