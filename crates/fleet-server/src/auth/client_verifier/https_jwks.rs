//! The production [`KeySource`]: a GET of the API server JWKS over HTTPS.

use std::io::Read as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use http_body_util::Empty;
use hyper::body::Bytes;
use hyper::header::{ACCEPT, AUTHORIZATION, HOST};
use hyper::{Request, StatusCode};
use rustls::RootCertStore;
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::{Host, Position, Url};
use zeroize::Zeroizing;

use super::{KeySource, KeySourceError, MAX_JWKS_BYTES};
use crate::config::InternalClientConfig;
use crate::cred::https::{bearer_header, read_capped, send, tls_config_with_roots};

/// Time allowed for one whole fetch: connect, TLS, request and body.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Accept header of the JWKS request. The API server serves only `application/jwk-set+json` and
/// answers 406 to an Accept list that names neither it nor `*/*`.
pub const JWKS_ACCEPT: &str = "application/jwk-set+json, application/json";

/// Longest accepted token file, in bytes.
pub const MAX_TOKEN_FILE_BYTES: usize = 16 * 1024;

/// Longest accepted CA file, in bytes.
pub const MAX_CA_FILE_BYTES: usize = 1024 * 1024;

/// Fetches the JWKS from the configured URL, trusting only the configured CA and sending
/// fleet-server's own `ServiceAccount` token as the bearer. Both files are reread on every fetch.
#[derive(Debug, Clone)]
pub struct HttpsJwks {
    url: Url,
    ca_file: PathBuf,
    token_file: PathBuf,
}

fn read_capped_file(path: &Path, cap: usize) -> Option<Zeroizing<Vec<u8>>> {
    let file = std::fs::File::open(path).ok()?;
    let mut out = Zeroizing::new(Vec::new());
    let limit = u64::try_from(cap).ok()?.saturating_add(1);
    file.take(limit).read_to_end(&mut out).ok()?;
    (out.len() <= cap).then_some(out)
}

fn roots(pem_bytes: &[u8]) -> Result<RootCertStore, KeySourceError> {
    let mut store = RootCertStore::empty();
    for block in pem::parse_many(pem_bytes).map_err(|_| KeySourceError::Ca)? {
        if block.tag() == "CERTIFICATE" {
            store
                .add(CertificateDer::from(block.into_contents()))
                .map_err(|_| KeySourceError::Ca)?;
        }
    }
    if store.is_empty() {
        return Err(KeySourceError::Ca);
    }
    Ok(store)
}

impl HttpsJwks {
    /// The source for `config`'s JWKS URL, CA file and token file.
    pub fn new(config: &InternalClientConfig) -> Self {
        Self::with_paths(
            config.jwks_url().clone(),
            config.ca_file().to_path_buf(),
            config.token_file().to_path_buf(),
        )
    }

    /// The source for an explicit URL and files.
    pub const fn with_paths(url: Url, ca_file: PathBuf, token_file: PathBuf) -> Self {
        Self {
            url,
            ca_file,
            token_file,
        }
    }

    async fn read_files(&self) -> Result<(Zeroizing<Vec<u8>>, Vec<u8>), KeySourceError> {
        let (token_file, ca_file) = (self.token_file.clone(), self.ca_file.clone());
        tokio::task::spawn_blocking(move || {
            let token = read_capped_file(&token_file, MAX_TOKEN_FILE_BYTES)
                .ok_or(KeySourceError::Credential)?;
            let ca = read_capped_file(&ca_file, MAX_CA_FILE_BYTES).ok_or(KeySourceError::Ca)?;
            Ok((token, ca.to_vec()))
        })
        .await
        .map_err(|_| KeySourceError::Unavailable)?
    }

    async fn fetch_once(&self) -> Result<Vec<u8>, KeySourceError> {
        let (token, ca) = self.read_files().await?;
        let auth = bearer_header(token.trim_ascii()).ok_or(KeySourceError::Credential)?;
        let tls = tls_config_with_roots(roots(&ca)?).map_err(|_| KeySourceError::Ca)?;
        let port = self
            .url
            .port_or_known_default()
            .ok_or(KeySourceError::Unavailable)?;
        let (name, tcp) = match self.url.host() {
            Some(Host::Domain(domain)) => (
                ServerName::try_from(domain.to_owned()).map_err(|_| KeySourceError::Unavailable)?,
                TcpStream::connect((domain, port)).await,
            ),
            Some(Host::Ipv4(ip)) => (
                ServerName::from(std::net::IpAddr::V4(ip)),
                TcpStream::connect(SocketAddr::from((ip, port))).await,
            ),
            Some(Host::Ipv6(ip)) => (
                ServerName::from(std::net::IpAddr::V6(ip)),
                TcpStream::connect(SocketAddr::from((ip, port))).await,
            ),
            None => return Err(KeySourceError::Unavailable),
        };
        let tcp = tcp.map_err(|_| KeySourceError::Unavailable)?;
        let stream = TlsConnector::from(tls)
            .connect(name, tcp)
            .await
            .map_err(|_| KeySourceError::Unavailable)?;
        let request = Request::get(&self.url[Position::BeforePath..Position::AfterQuery])
            .header(HOST, self.url.authority())
            .header(AUTHORIZATION, auth)
            .header(ACCEPT, JWKS_ACCEPT)
            .body(Empty::<Bytes>::new())
            .map_err(|_| KeySourceError::Unavailable)?;
        let (response, _driver) = send(stream, request)
            .await
            .map_err(|_| KeySourceError::Unavailable)?;
        if response.status() != StatusCode::OK {
            return Err(KeySourceError::Status);
        }
        let body = read_capped(response.into_body(), MAX_JWKS_BYTES)
            .await
            .map_err(|err| match err {
                crate::cred::https::BodyError::TooLarge => KeySourceError::TooLarge,
                crate::cred::https::BodyError::Stream => KeySourceError::Unavailable,
            })?;
        Ok(body.to_vec())
    }
}

impl KeySource for HttpsJwks {
    async fn fetch(&self) -> Result<Vec<u8>, KeySourceError> {
        tokio::time::timeout(FETCH_TIMEOUT, self.fetch_once())
            .await
            .map_err(|_| KeySourceError::Unavailable)?
    }
}
