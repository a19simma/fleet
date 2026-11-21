//! `PinnedHttps` over real sockets: address vetting before the dial, TLS identity, redirects, and
//! body and header caps, against a local TLS server reached through an injected dialer.

#![expect(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "test code asserts by panicking"
)]

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleet_server::cred::https::{
    FetchError, ForgeGet, ForgeReply, ForgeTransport, MAX_LOCATION_BYTES,
};
use fleet_server::cred::pinned::{
    CONNECT_TIMEOUT, Dial, MAX_ADDRESSES, MAX_BODY_BYTES, PinnedHttps, Resolve,
};
use hyper::header::HeaderValue;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;

const PUBLIC: Ipv4Addr = Ipv4Addr::new(93, 184, 216, 34);
const HOST_NAME: &str = "forge.test";

fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(a, b, c, d))
}

fn v6(text: &str) -> IpAddr {
    text.parse().unwrap()
}

fn public() -> IpAddr {
    IpAddr::V4(PUBLIC)
}

struct Listed(
    Mutex<Vec<Vec<IpAddr>>>,
    Option<io::ErrorKind>,
    Arc<AtomicUsize>,
);

impl Listed {
    fn one(list: Vec<IpAddr>) -> Self {
        Self::many(vec![list])
    }

    fn many(lists: Vec<Vec<IpAddr>>) -> Self {
        Self(Mutex::new(lists), None, Arc::new(AtomicUsize::new(0)))
    }

    fn failing() -> Self {
        Self(
            Mutex::new(Vec::new()),
            Some(io::ErrorKind::TimedOut),
            Arc::new(AtomicUsize::new(0)),
        )
    }
}

#[tonic::async_trait]
impl Resolve for Listed {
    async fn resolve(&self, _: &str) -> io::Result<Vec<IpAddr>> {
        self.2.fetch_add(1, Ordering::SeqCst);
        if let Some(kind) = self.1 {
            return Err(io::Error::new(kind, "lookup failed"));
        }
        let mut lists = self.0.lock().unwrap();
        if lists.len() > 1 {
            Ok(lists.remove(0))
        } else {
            Ok(lists.first().cloned().unwrap_or_default())
        }
    }
}

#[derive(Clone)]
struct Aim {
    local: SocketAddr,
    dialled: Arc<Mutex<Vec<SocketAddr>>>,
}

#[tonic::async_trait]
impl Dial for Aim {
    async fn dial(&self, addr: SocketAddr) -> io::Result<TcpStream> {
        self.dialled.lock().unwrap().push(addr);
        TcpStream::connect(self.local).await
    }
}

struct Forge {
    aim: Aim,
    roots: RootCertStore,
    seen: Arc<Mutex<Vec<String>>>,
    accepted: Arc<AtomicUsize>,
}

impl Forge {
    fn dialled(&self) -> Vec<SocketAddr> {
        self.aim.dialled.lock().unwrap().clone()
    }

    fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    fn client(&self, resolver: Listed) -> PinnedHttps<Listed, Aim> {
        PinnedHttps::new(
            resolver,
            self.aim.clone(),
            client_config(self.roots.clone()),
        )
    }

    fn over(&self, list: Vec<IpAddr>) -> PinnedHttps<Listed, Aim> {
        self.client(Listed::one(list))
    }
}

fn client_config(roots: RootCertStore) -> Arc<ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

async fn forge(cert_name: &str, reply: Vec<u8>, only_tls12: bool) -> Forge {
    let key = rcgen::generate_simple_self_signed(vec![cert_name.to_owned()]).unwrap();
    let der = key.cert.der().clone();
    let mut roots = RootCertStore::empty();
    roots.add(der.clone()).unwrap();
    let signing = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ServerConfig::builder_with_provider(provider);
    let builder = if only_tls12 {
        builder
            .with_protocol_versions(&[&rustls::version::TLS12])
            .unwrap()
    } else {
        builder.with_safe_default_protocol_versions().unwrap()
    };
    let config = builder
        .with_no_client_auth()
        .with_single_cert(vec![der], signing)
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let accepted = Arc::new(AtomicUsize::new(0));
    let (log, count) = (Arc::clone(&seen), Arc::clone(&accepted));
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            count.fetch_add(1, Ordering::SeqCst);
            let (acceptor, reply, log) = (acceptor.clone(), reply.clone(), Arc::clone(&log));
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut buf = vec![0_u8; 8192];
                let n = tls.read(&mut buf).await.unwrap_or(0);
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = tls.write_all(&reply).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    Forge {
        aim: Aim {
            local,
            dialled: Arc::new(Mutex::new(Vec::new())),
        },
        roots,
        seen,
        accepted,
    }
}

fn http(status: &str, extra: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n{extra}\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn ok() -> Vec<u8> {
    http("200 OK", "", b"{}")
}

async fn get_with<R: Resolve, D: Dial>(
    transport: &PinnedHttps<R, D>,
    host: &str,
    private: bool,
    approved: &[IpAddr],
) -> Result<ForgeReply, FetchError> {
    let mut auth = HeaderValue::from_static("Bearer s3cret-token");
    auth.set_sensitive(true);
    transport
        .get(&ForgeGet {
            host,
            path: "/repos/acme/widget",
            allow_private: private,
            approved_ips: approved,
            authorization: Some(&auth),
            accept: "application/json",
        })
        .await
}

async fn get(
    transport: &PinnedHttps<Listed, Aim>,
    private: bool,
    approved: &[IpAddr],
) -> Result<ForgeReply, FetchError> {
    get_with(transport, HOST_NAME, private, approved).await
}

async fn status_of(
    transport: &PinnedHttps<Listed, Aim>,
    private: bool,
    approved: &[IpAddr],
) -> Result<u16, FetchError> {
    get(transport, private, approved)
        .await
        .map(|reply| reply.status.as_u16())
}

#[tokio::test]
async fn the_vetted_address_is_dialled_and_the_request_carries_its_headers() {
    let f = forge(HOST_NAME, ok(), false).await;
    let reply = get(&f.over(vec![public()]), false, &[]).await.unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, b"{}");
    assert_eq!(f.dialled(), vec![SocketAddr::new(public(), 443)]);
    let request = f.requests().join("");
    assert!(
        request.starts_with("GET /repos/acme/widget HTTP/1.1\r\n"),
        "{request}"
    );
    assert!(request.contains("host: forge.test\r\n"), "{request}");
    assert!(
        request.contains("authorization: Bearer s3cret-token\r\n"),
        "{request}"
    );

    let f = forge(HOST_NAME, ok(), false).await;
    f.over(vec![public()])
        .get(&ForgeGet {
            host: HOST_NAME,
            path: "/x",
            allow_private: false,
            approved_ips: &[],
            authorization: None,
            accept: "application/octet-stream",
        })
        .await
        .unwrap();
    let request = f.requests().join("").to_ascii_lowercase();
    assert!(!request.contains("authorization"), "{request}");
    assert!(
        request.contains("accept: application/octet-stream\r\n"),
        "{request}"
    );

    let f = forge(HOST_NAME, ok(), true).await;
    assert_eq!(
        status_of(&f.over(vec![public()]), false, &[]).await,
        Ok(200)
    );
}

#[tokio::test]
async fn a_certificate_for_another_name_or_from_an_unknown_root_is_refused_before_any_request() {
    let f = forge("other.test", ok(), false).await;
    assert_eq!(
        get(&f.over(vec![public()]), false, &[]).await,
        Err(FetchError::Unavailable)
    );
    assert_eq!(f.requests().len(), 0);

    let f = forge(HOST_NAME, ok(), false).await;
    let untrusted = PinnedHttps::new(
        Listed::one(vec![public()]),
        f.aim.clone(),
        client_config(RootCertStore::empty()),
    );
    assert_eq!(
        get(&untrusted, false, &[]).await,
        Err(FetchError::Unavailable)
    );
    assert_eq!(f.requests().len(), 0);
}

#[tokio::test]
#[expect(clippy::too_many_lines, reason = "one table of address lists")]
async fn every_address_of_the_answer_is_vetted_before_the_first_dial() {
    type Case = (
        &'static str,
        Vec<IpAddr>,
        bool,
        Vec<IpAddr>,
        Option<FetchError>,
    );
    let table: Vec<Case> = vec![
        (
            "loopback",
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            false,
            vec![],
            Some(FetchError::Blocked),
        ),
        (
            "mapped metadata",
            vec![v6("::ffff:169.254.169.254")],
            false,
            vec![],
            Some(FetchError::Blocked),
        ),
        (
            "private without a grant",
            vec![v4(10, 0, 0, 1)],
            false,
            vec![],
            Some(FetchError::Blocked),
        ),
        (
            "cgnat",
            vec![v4(100, 64, 0, 1)],
            false,
            vec![],
            Some(FetchError::Blocked),
        ),
        (
            "bad after good",
            vec![public(), v4(127, 0, 0, 1)],
            false,
            vec![],
            Some(FetchError::Blocked),
        ),
        (
            "bad before good",
            vec![v4(127, 0, 0, 1), public()],
            false,
            vec![],
            Some(FetchError::Blocked),
        ),
        (
            "allow private but loopback",
            vec![v4(127, 0, 0, 1)],
            true,
            vec![v4(127, 0, 0, 1)],
            Some(FetchError::Blocked),
        ),
        (
            "allow private but metadata",
            vec![v4(169, 254, 169, 254)],
            true,
            vec![v4(169, 254, 169, 254)],
            Some(FetchError::Blocked),
        ),
        (
            "allow private but alibaba metadata",
            vec![v4(100, 100, 100, 200)],
            true,
            vec![v4(100, 100, 100, 200)],
            Some(FetchError::Blocked),
        ),
        (
            "grant without the flag",
            vec![v4(10, 1, 2, 3)],
            false,
            vec![v4(10, 1, 2, 3)],
            Some(FetchError::Blocked),
        ),
        (
            "flag without a grant",
            vec![v4(10, 1, 2, 3)],
            true,
            vec![],
            Some(FetchError::Blocked),
        ),
        (
            "public host with an unlisted private record",
            vec![public(), v4(10, 0, 0, 6)],
            true,
            vec![v4(10, 0, 0, 5)],
            Some(FetchError::Blocked),
        ),
        (
            "unlisted private before public",
            vec![v4(10, 0, 0, 6), public()],
            true,
            vec![v4(10, 0, 0, 5)],
            Some(FetchError::Blocked),
        ),
        (
            "listed private beside unlisted private",
            vec![v4(10, 0, 0, 5), v4(10, 0, 0, 6)],
            true,
            vec![v4(10, 0, 0, 5)],
            Some(FetchError::Blocked),
        ),
        (
            "listed private beside loopback",
            vec![v4(10, 0, 0, 5), v4(127, 0, 0, 1)],
            true,
            vec![v4(10, 0, 0, 5)],
            Some(FetchError::Blocked),
        ),
        (
            "listed private beside v6 loopback",
            vec![v4(10, 0, 0, 5), v6("::1")],
            true,
            vec![v4(10, 0, 0, 5)],
            Some(FetchError::Blocked),
        ),
        (
            "listed private on a public host",
            vec![public(), v4(10, 0, 0, 5)],
            false,
            vec![v4(10, 0, 0, 5)],
            Some(FetchError::Blocked),
        ),
        (
            "answer over the cap",
            vec![public(); MAX_ADDRESSES + 1],
            false,
            vec![],
            Some(FetchError::Blocked),
        ),
    ];
    let f = forge(HOST_NAME, ok(), false).await;
    for (name, list, private, approved, expected) in table {
        assert_eq!(
            get(&f.over(list), private, &approved).await.err(),
            expected,
            "{name}"
        );
    }
    assert_eq!(f.dialled().len(), 0);
    assert_eq!(f.accepted.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_approved_private_address_is_dialled_in_either_notation() {
    let f = forge(HOST_NAME, ok(), false).await;
    let cases = [
        (vec![v4(10, 1, 2, 3)], vec![v4(10, 1, 2, 3)]),
        (vec![v4(10, 0, 0, 5)], vec![v6("::ffff:10.0.0.5")]),
        (vec![v6("::ffff:10.0.0.5")], vec![v4(10, 0, 0, 5)]),
        (vec![public(), v4(10, 0, 0, 5)], vec![v4(10, 0, 0, 5)]),
        (vec![public(); MAX_ADDRESSES], vec![]),
    ];
    for (list, approved) in cases {
        let private = !approved.is_empty();
        assert_eq!(
            status_of(&f.over(list.clone()), private, &approved).await,
            Ok(200),
            "{list:?}"
        );
    }
    assert_eq!(f.dialled().len(), 5);
}

#[tokio::test]
async fn lookup_failure_and_an_empty_answer_are_unavailable_and_dial_nothing() {
    let f = forge(HOST_NAME, ok(), false).await;
    assert_eq!(
        get(&f.client(Listed::failing()), false, &[]).await.err(),
        Some(FetchError::Unavailable)
    );
    assert_eq!(
        get(&f.over(Vec::new()), false, &[]).await.err(),
        Some(FetchError::Unavailable)
    );
    assert_eq!(f.dialled().len(), 0);
}

#[tokio::test]
async fn a_hostile_host_is_refused_without_a_lookup() {
    let f = forge(HOST_NAME, Vec::new(), false).await;
    let resolver = Listed::one(vec![public()]);
    let lookups = Arc::clone(&resolver.2);
    let transport = f.client(resolver);
    for host in [
        "127.0.0.1",
        "forge.test:443",
        "user@forge.test",
        "FORGE.test",
        "",
    ] {
        assert_eq!(
            get_with(&transport, host, false, &[]).await.err(),
            Some(FetchError::Blocked),
            "{host:?}"
        );
    }
    assert_eq!(lookups.load(Ordering::SeqCst), 0);
    assert_eq!(f.dialled().len(), 0);
}

#[tokio::test]
async fn vetting_reruns_on_every_call_and_a_moved_host_is_refused() {
    let f = forge(HOST_NAME, ok(), false).await;
    let resolver = Listed::many(vec![
        vec![public()],
        vec![v4(169, 254, 169, 254)],
        vec![public()],
    ]);
    let lookups = Arc::clone(&resolver.2);
    let transport = f.client(resolver);
    assert_eq!(status_of(&transport, false, &[]).await, Ok(200));
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    assert_eq!(
        get(&transport, false, &[]).await.err(),
        Some(FetchError::Blocked)
    );
    assert_eq!(lookups.load(Ordering::SeqCst), 2);
    assert_eq!(status_of(&transport, false, &[]).await, Ok(200));
    assert_eq!(lookups.load(Ordering::SeqCst), 3);
    assert_eq!(f.dialled(), vec![SocketAddr::new(public(), 443); 2]);

    let f = forge(HOST_NAME, ok(), false).await;
    let approved = [v4(192, 168, 3, 1)];
    let transport = f.client(Listed::many(vec![
        vec![v4(192, 168, 3, 1)],
        vec![v4(192, 168, 3, 2)],
    ]));
    assert_eq!(status_of(&transport, true, &approved).await, Ok(200));
    assert_eq!(
        get(&transport, true, &approved).await.err(),
        Some(FetchError::Blocked)
    );
    assert_eq!(f.dialled().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_dial_that_never_connects_is_unavailable_within_the_connect_timeout() {
    struct Stall;

    #[tonic::async_trait]
    impl Dial for Stall {
        async fn dial(&self, _: SocketAddr) -> io::Result<TcpStream> {
            std::future::pending().await
        }
    }

    let transport = PinnedHttps::new(
        Listed::one(vec![public()]),
        Stall,
        client_config(RootCertStore::empty()),
    );
    let started = tokio::time::Instant::now();
    let got = timeout(
        Duration::from_secs(30),
        get_with(&transport, HOST_NAME, false, &[]),
    )
    .await;
    assert_eq!(
        got.ok().map(Result::err),
        Some(Some(FetchError::Unavailable))
    );
    assert!(started.elapsed() < CONNECT_TIMEOUT * 4);
}

#[tokio::test]
async fn a_redirect_is_returned_with_its_location_and_never_followed() {
    for status in [
        "301 Moved Permanently",
        "302 Found",
        "307 Temporary Redirect",
        "308 Permanent Redirect",
    ] {
        for target in [
            "http://169.254.169.254/latest/meta-data/",
            "https://127.0.0.1/admin",
            "https://[::1]/",
            "https://internal.test/x",
        ] {
            let f = forge(
                HOST_NAME,
                http(
                    status,
                    &format!("location: {target}\r\n"),
                    &vec![b'x'; 1024],
                ),
                false,
            )
            .await;
            let reply = get(&f.over(vec![public()]), false, &[]).await.unwrap();
            assert!(reply.status.is_redirection(), "{status}");
            assert_eq!(reply.location.as_deref(), Some(target));
            assert_eq!(reply.body.len(), 0);
            sleep(Duration::from_millis(100)).await;
            assert_eq!(f.accepted.load(Ordering::SeqCst), 1, "{status} {target}");
            assert_eq!(f.requests().len(), 1);
            assert_eq!(f.dialled().len(), 1);
        }
    }

    let f = forge(
        HOST_NAME,
        http(
            "307 Temporary Redirect",
            "location: https://other.test/x\r\n",
            b"",
        ),
        false,
    )
    .await;
    let approved = [v4(10, 0, 0, 5)];
    let reply = get(&f.over(vec![v4(10, 0, 0, 5)]), true, &approved)
        .await
        .unwrap();
    assert_eq!(reply.status, 307);
    sleep(Duration::from_millis(100)).await;
    let seen = f.requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen.iter()
            .filter(|r| r.contains("authorization: Bearer"))
            .count(),
        1
    );
    assert_eq!(f.dialled().len(), 1);
}

fn location_of(len: usize) -> Vec<u8> {
    let value = format!(
        "https://a.test/{}",
        "p".repeat(len - "https://a.test/".len())
    );
    http("302 Found", &format!("location: {value}\r\n"), b"")
}

async fn reply_to(wire: Vec<u8>) -> Result<ForgeReply, FetchError> {
    let f = forge(HOST_NAME, wire, false).await;
    get(&f.over(vec![public()]), false, &[]).await
}

#[tokio::test]
async fn the_location_header_is_read_only_when_it_is_one_bounded_utf8_value_on_a_redirect() {
    let on_ok = reply_to(http("200 OK", "location: https://a.test/\r\n", b"{}")).await;
    assert_eq!(on_ok.unwrap().location, None);
    let bare = reply_to(http("302 Found", "", b"")).await.unwrap();
    assert_eq!(bare.location, None);
    let at = reply_to(location_of(MAX_LOCATION_BYTES)).await.unwrap();
    assert_eq!(at.location.map(|l| l.len()), Some(MAX_LOCATION_BYTES));
    assert_eq!(
        reply_to(location_of(MAX_LOCATION_BYTES + 1)).await.err(),
        Some(FetchError::Unavailable)
    );
    let mut non_utf8 = b"HTTP/1.1 302 Found\r\ncontent-length: 0\r\nconnection: close\r\nlocation: https://a.test/".to_vec();
    non_utf8.extend_from_slice(&[0xff, 0xfe]);
    non_utf8.extend_from_slice(b"\r\n\r\n");
    assert_eq!(
        reply_to(non_utf8).await.err(),
        Some(FetchError::Unavailable)
    );
    let several = http(
        "302 Found",
        "location: https://a.test/1\r\nlocation: https://a.test/2\r\n",
        b"",
    );
    assert_eq!(reply_to(several).await.err(), Some(FetchError::Unavailable));
}

#[tokio::test]
async fn a_body_over_the_cap_fails_whole_or_chunked_and_one_at_the_cap_reads() {
    let over = reply_to(http("200 OK", "", &vec![b'a'; MAX_BODY_BYTES + 1])).await;
    assert_eq!(over.err(), Some(FetchError::TooLarge));
    let at = reply_to(http("200 OK", "", &vec![b'a'; MAX_BODY_BYTES])).await;
    assert_eq!(at.unwrap().body.len(), MAX_BODY_BYTES);

    let mut chunked =
        b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n".to_vec();
    let chunk = vec![b'a'; MAX_BODY_BYTES / 2 + 1];
    for _ in 0..2 {
        chunked.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        chunked.extend_from_slice(&chunk);
        chunked.extend_from_slice(b"\r\n");
    }
    chunked.extend_from_slice(b"0\r\n\r\n");
    assert_eq!(reply_to(chunked).await.err(), Some(FetchError::TooLarge));
}
