//! The redirect-following fetcher of the release feed (ADR-0060, ADR-0061).
//!
//! [`ReleaseFetcher`] calls a [`ForgeTransport`] once per hop and decides whether to follow a
//! redirect. The configured release host (ADR-0083) is the first-hop host and the only host a
//! redirect may name. Every `Location` is untrusted: it is scanned, parsed with the `url` crate
//! and matched against that host before any request is made for it. No `Authorization` header is ever
//! sent. A refusal is a [`ReleaseRefusal`], a closed enum that echoes none of the input, and a
//! signed asset URL query never reaches an error or a log line.
//!
//! An admin grant in `git_hosts` for the release host lets its hops reach the approved private
//! addresses. [`ReleaseGrants`] reads the grant at the start of every fetch, so a revoke takes
//! effect on the next poll, and a failed read refuses the fetch.

use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use fleet_core::host::HostName;
use fleet_proto::UpdateHost;
use hyper::StatusCode;
use tokio::time::timeout;
use url::{Host, ParseError, Url};

use super::https::{FetchError, ForgeGet, ForgeTransport, MAX_LOCATION_BYTES};
use crate::hosts::HostStore;

/// Most redirects one download follows. A further redirect is [`ReleaseRefusal::TooManyHops`].
pub const MAX_RELEASE_HOPS: usize = 3;

/// The time one whole fetch, every hop included, may take.
pub const RELEASE_CYCLE_TIMEOUT: Duration = Duration::from_secs(30);

const ACCEPT: &str = "application/octet-stream";

/// Why a release fetch failed. No variant carries input from the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseRefusal {
    /// The redirect had no `Location`.
    MissingLocation,
    /// The `Location` is over [`MAX_LOCATION_BYTES`].
    LocationTooLong,
    /// The `Location` holds a control character, NEL included.
    ControlCharacter,
    /// The `Location` holds whitespace, U+2028 included.
    Whitespace,
    /// The `Location` holds a backslash.
    Backslash,
    /// The `Location` is a relative reference, or the first-hop path does not start with a
    /// single `/`.
    Relative,
    /// The `Location` is a protocol-relative `//host/path`.
    ProtocolRelative,
    /// The `Location` is not parseable as a URL.
    Unparseable,
    /// The scheme is not `https`.
    Scheme,
    /// The URL carries userinfo.
    Userinfo,
    /// The host is empty.
    EmptyHost,
    /// The host is an IPv4 or IPv6 literal.
    IpLiteral,
    /// The host ends with a dot.
    TrailingDot,
    /// The `Location` holds a non-ASCII character.
    NonAscii,
    /// The URL names a port other than the default.
    Port,
    /// The URL carries a fragment.
    Fragment,
    /// The host is not the configured release host.
    HostNotAllowed,
    /// The URL was visited earlier in the chain.
    Loop,
    /// More redirects than the hop cap.
    TooManyHops,
    /// The final status is not 200.
    BadStatus,
    /// The body is over the cap.
    TooLarge,
    /// The cycle outran its timeout.
    Timeout,
    /// The transport refused the address.
    Blocked,
    /// The transport could not reach the host.
    Unavailable,
    /// The admin grant of the release host could not be read.
    GrantUnavailable,
}

impl ReleaseRefusal {
    /// Every variant, so tests can enumerate the closed set.
    pub const ALL: [Self; 25] = [
        Self::MissingLocation,
        Self::LocationTooLong,
        Self::ControlCharacter,
        Self::Whitespace,
        Self::Backslash,
        Self::Relative,
        Self::ProtocolRelative,
        Self::Unparseable,
        Self::Scheme,
        Self::Userinfo,
        Self::EmptyHost,
        Self::IpLiteral,
        Self::TrailingDot,
        Self::NonAscii,
        Self::Port,
        Self::Fragment,
        Self::HostNotAllowed,
        Self::Loop,
        Self::TooManyHops,
        Self::BadStatus,
        Self::TooLarge,
        Self::Timeout,
        Self::Blocked,
        Self::Unavailable,
        Self::GrantUnavailable,
    ];
}

impl std::fmt::Display for ReleaseRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MissingLocation => "redirect without location",
            Self::LocationTooLong => "location over the cap",
            Self::ControlCharacter => "location holds a control character",
            Self::Whitespace => "location holds whitespace",
            Self::Backslash => "location holds a backslash",
            Self::Relative => "location is relative",
            Self::ProtocolRelative => "location is protocol-relative",
            Self::Unparseable => "location is not a url",
            Self::Scheme => "location scheme is not https",
            Self::Userinfo => "location holds userinfo",
            Self::EmptyHost => "location host is empty",
            Self::IpLiteral => "location host is an ip literal",
            Self::TrailingDot => "location host ends with a dot",
            Self::NonAscii => "location holds a non-ascii character",
            Self::Port => "location port is not the default",
            Self::Fragment => "location holds a fragment",
            Self::HostNotAllowed => "location host is not allowed",
            Self::Loop => "redirect loop",
            Self::TooManyHops => "too many redirects",
            Self::BadStatus => "final status is not 200",
            Self::TooLarge => "body over the cap",
            Self::Timeout => "release fetch timed out",
            Self::Blocked => "release address refused",
            Self::Unavailable => "release host unavailable",
            Self::GrantUnavailable => "release host grant unavailable",
        })
    }
}

impl std::error::Error for ReleaseRefusal {}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Target {
    host: String,
    path: String,
}

fn scan(raw: &str) -> Result<(), ReleaseRefusal> {
    if raw.len() > MAX_LOCATION_BYTES {
        return Err(ReleaseRefusal::LocationTooLong);
    }
    if raw.chars().any(char::is_control) {
        return Err(ReleaseRefusal::ControlCharacter);
    }
    if raw.chars().any(char::is_whitespace) {
        return Err(ReleaseRefusal::Whitespace);
    }
    if raw.contains('\\') {
        return Err(ReleaseRefusal::Backslash);
    }
    if !raw.is_ascii() {
        return Err(ReleaseRefusal::NonAscii);
    }
    if raw.starts_with("//") {
        return Err(ReleaseRefusal::ProtocolRelative);
    }
    Ok(())
}

fn vet_location(raw: &str) -> Result<Target, ReleaseRefusal> {
    scan(raw)?;
    let url = Url::parse(raw).map_err(|err| match err {
        ParseError::RelativeUrlWithoutBase => ReleaseRefusal::Relative,
        ParseError::EmptyHost => ReleaseRefusal::EmptyHost,
        ParseError::InvalidIpv4Address | ParseError::InvalidIpv6Address => {
            ReleaseRefusal::IpLiteral
        }
        _ => ReleaseRefusal::Unparseable,
    })?;
    if url.scheme() != "https" {
        return Err(ReleaseRefusal::Scheme);
    }
    if !url.username().is_empty() || url.password().is_some() || raw.contains('@') {
        return Err(ReleaseRefusal::Userinfo);
    }
    let host = match url.host() {
        None => return Err(ReleaseRefusal::EmptyHost),
        Some(Host::Ipv4(_) | Host::Ipv6(_)) => return Err(ReleaseRefusal::IpLiteral),
        Some(Host::Domain(name)) => name,
    };
    if host.is_empty() {
        return Err(ReleaseRefusal::EmptyHost);
    }
    if host.ends_with('.') {
        return Err(ReleaseRefusal::TrailingDot);
    }
    if url.port().is_some() {
        return Err(ReleaseRefusal::Port);
    }
    if url.fragment().is_some() {
        return Err(ReleaseRefusal::Fragment);
    }
    let path = url.query().map_or_else(
        || url.path().to_owned(),
        |query| format!("{}?{query}", url.path()),
    );
    Ok(Target {
        host: host.to_owned(),
        path,
    })
}

/// The admin grant lookup failed. It carries no input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrantLookupFailed;

impl std::fmt::Display for GrantLookupFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("grant lookup failed")
    }
}

impl std::error::Error for GrantLookupFailed {}

/// Reads the private addresses an admin approved for the release host.
#[tonic::async_trait]
pub trait ReleaseGrants: Send + Sync {
    /// The approved private addresses of `host`, empty when there is no grant.
    ///
    /// # Errors
    ///
    /// Returns [`GrantLookupFailed`] when the grant cannot be read. The fetch then fails closed.
    async fn approved(&self, host: &UpdateHost) -> Result<Vec<IpAddr>, GrantLookupFailed>;
}

/// No grant for any host: every private address is refused.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoGrants;

#[tonic::async_trait]
impl ReleaseGrants for NoGrants {
    async fn approved(&self, _host: &UpdateHost) -> Result<Vec<IpAddr>, GrantLookupFailed> {
        Ok(Vec::new())
    }
}

#[tonic::async_trait]
impl ReleaseGrants for HostStore {
    async fn approved(&self, host: &UpdateHost) -> Result<Vec<IpAddr>, GrantLookupFailed> {
        let name = HostName::normalise(host.as_str()).map_err(|_| GrantLookupFailed)?;
        let row = self.find(&name).await.map_err(|_| GrantLookupFailed)?;
        match row {
            Some(row) if row.allow_private => row
                .approved_ips
                .iter()
                .map(|ip| ip.parse::<IpAddr>().map_err(|_| GrantLookupFailed))
                .collect(),
            _ => Ok(Vec::new()),
        }
    }
}

/// Downloads a release asset from one release host through redirects, with every hop vetted.
pub struct ReleaseFetcher {
    transport: Arc<dyn ForgeTransport>,
    host: UpdateHost,
    grants: Arc<dyn ReleaseGrants>,
    max_hops: usize,
    cycle_timeout: Duration,
}

impl ReleaseFetcher {
    /// A fetcher for `host` with the ADR limits.
    pub fn new(transport: Arc<dyn ForgeTransport>, host: UpdateHost) -> Self {
        Self::with_limits(transport, host, MAX_RELEASE_HOPS, RELEASE_CYCLE_TIMEOUT)
    }

    /// A fetcher for `host` with explicit limits, so tests can shrink them.
    pub fn with_limits(
        transport: Arc<dyn ForgeTransport>,
        host: UpdateHost,
        max_hops: usize,
        cycle_timeout: Duration,
    ) -> Self {
        Self {
            transport,
            host,
            grants: Arc::new(NoGrants),
            max_hops,
            cycle_timeout,
        }
    }

    /// The fetcher with `grants` as the source of the release host's admin grant. Without it
    /// the fetcher holds [`NoGrants`].
    #[must_use]
    pub fn with_grants(mut self, grants: Arc<dyn ReleaseGrants>) -> Self {
        self.grants = grants;
        self
    }

    /// The release host every hop must name.
    pub const fn host(&self) -> &UpdateHost {
        &self.host
    }

    /// Fetches `path` on the release host, following redirects on that host only, and returns
    /// the body of the final 200 reply when it is at most `cap` bytes. At most `cap + 1` bytes of
    /// the reply are kept, and a longer body fails closed with no prefix returned. The release
    /// host's grant is read once per call, and only hops on that host carry it.
    ///
    /// # Errors
    ///
    /// Returns [`ReleaseRefusal`] when the grant cannot be read, a hop is refused, the chain is
    /// too long or loops, the final status is not 200, the body is over `cap` or the cycle times
    /// out.
    pub async fn fetch(&self, path: &str, cap: usize) -> Result<Vec<u8>, ReleaseRefusal> {
        timeout(self.cycle_timeout, self.run(path, cap))
            .await
            .map_err(|_| ReleaseRefusal::Timeout)?
    }

    /// Fetches the manifest, capped at [`fleet_proto::MAX_MANIFEST_BYTES`].
    ///
    /// # Errors
    ///
    /// As [`Self::fetch`].
    pub async fn fetch_manifest(&self, path: &str) -> Result<Vec<u8>, ReleaseRefusal> {
        self.fetch(path, fleet_proto::MAX_MANIFEST_BYTES).await
    }

    /// Fetches the signature, capped at [`fleet_proto::MAX_SIGNATURE_BYTES`].
    ///
    /// # Errors
    ///
    /// As [`Self::fetch`].
    pub async fn fetch_signature(&self, path: &str) -> Result<Vec<u8>, ReleaseRefusal> {
        self.fetch(path, fleet_proto::MAX_SIGNATURE_BYTES).await
    }

    async fn run(&self, path: &str, cap: usize) -> Result<Vec<u8>, ReleaseRefusal> {
        if !path.starts_with('/') || path.starts_with("//") {
            return Err(ReleaseRefusal::Relative);
        }
        scan(path)?;
        if path.contains('#') {
            return Err(ReleaseRefusal::Fragment);
        }
        let approved = self
            .grants
            .approved(&self.host)
            .await
            .map_err(|_| ReleaseRefusal::GrantUnavailable)?;
        let mut target = Target {
            host: self.host.as_str().to_owned(),
            path: path.to_owned(),
        };
        let mut visited = HashSet::new();
        visited.insert(target.clone());
        let mut hops = 0;
        loop {
            let granted: &[IpAddr] = if target.host == self.host.as_str() {
                &approved
            } else {
                &[]
            };
            let request = ForgeGet {
                host: &target.host,
                path: &target.path,
                allow_private: !granted.is_empty(),
                approved_ips: granted,
                authorization: None,
                accept: ACCEPT,
            };
            let reply = self
                .transport
                .get(&request)
                .await
                .map_err(|err| match err {
                    FetchError::Blocked => ReleaseRefusal::Blocked,
                    FetchError::Unavailable => ReleaseRefusal::Unavailable,
                    FetchError::TooLarge => ReleaseRefusal::TooLarge,
                })?;
            tracing::debug!(
                hop = hops,
                status = reply.status.as_u16(),
                host = %target.host,
                "release hop"
            );
            if reply.status == StatusCode::OK {
                let body: Vec<u8> = reply.body.into_iter().take(cap.saturating_add(1)).collect();
                if body.len() > cap {
                    return Err(ReleaseRefusal::TooLarge);
                }
                return Ok(body);
            }
            if !matches!(reply.status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Err(ReleaseRefusal::BadStatus);
            }
            if hops >= self.max_hops {
                return Err(ReleaseRefusal::TooManyHops);
            }
            let location = reply.location.ok_or(ReleaseRefusal::MissingLocation)?;
            let next = vet_location(&location)?;
            if next.host != self.host.as_str() {
                return Err(ReleaseRefusal::HostNotAllowed);
            }
            if !visited.insert(next.clone()) {
                return Err(ReleaseRefusal::Loop);
            }
            hops += 1;
            target = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;
    use crate::cred::https::ForgeReply;

    const OBJ: &str = "https://forge.example";
    const HOST: &str = "forge.example";
    const FIRST: &str = "/o/r/releases/download/latest/manifest.json";

    fn host() -> UpdateHost {
        UpdateHost::parse(HOST).unwrap()
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Seen {
        host: String,
        path: String,
        authorization: bool,
        accept: String,
        allow_private: bool,
    }

    struct Fake {
        replies: Mutex<VecDeque<Result<ForgeReply, FetchError>>>,
        seen: Mutex<Vec<Seen>>,
        delay: Duration,
    }

    impl Fake {
        fn new(replies: Vec<ForgeReply>) -> Arc<Self> {
            Self::slow(replies, Duration::ZERO)
        }

        fn failing(error: FetchError) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(VecDeque::from([Err(error)])),
                seen: Mutex::new(Vec::new()),
                delay: Duration::ZERO,
            })
        }

        fn slow(replies: Vec<ForgeReply>, delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into_iter().map(Ok).collect()),
                seen: Mutex::new(Vec::new()),
                delay,
            })
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[tonic::async_trait]
    impl ForgeTransport for Fake {
        async fn get(&self, request: &ForgeGet<'_>) -> Result<ForgeReply, FetchError> {
            self.seen.lock().unwrap().push(Seen {
                host: request.host.to_owned(),
                path: request.path.to_owned(),
                authorization: request.authorization.is_some(),
                accept: request.accept.to_owned(),
                allow_private: request.allow_private,
            });
            tokio::time::sleep(self.delay).await;
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(FetchError::Unavailable))
        }
    }

    fn redirect(status: u16, location: &str) -> ForgeReply {
        ForgeReply {
            status: StatusCode::from_u16(status).unwrap(),
            body: Vec::new(),
            location: Some(location.to_owned()),
        }
    }

    fn ok(body: &[u8]) -> ForgeReply {
        ForgeReply {
            status: StatusCode::OK,
            body: body.to_vec(),
            location: None,
        }
    }

    async fn run(fake: &Arc<Fake>) -> Result<Vec<u8>, ReleaseRefusal> {
        ReleaseFetcher::new(fake.clone(), host())
            .fetch(FIRST, 1024)
            .await
    }

    #[tokio::test]
    async fn release_hostile_locations_are_refused_with_no_request() {
        let long = format!("{OBJ}/{}", "a".repeat(MAX_LOCATION_BYTES));
        let table: Vec<(String, ReleaseRefusal)> = vec![
            ("/relative/path".into(), ReleaseRefusal::Relative),
            ("relative".into(), ReleaseRefusal::Relative),
            ("//forge.example/x".into(), ReleaseRefusal::ProtocolRelative),
            ("http://forge.example/x".into(), ReleaseRefusal::Scheme),
            (
                "https://github.com@evil.example/".into(),
                ReleaseRefusal::Userinfo,
            ),
            (
                "https://u:p@forge.example/x".into(),
                ReleaseRefusal::Userinfo,
            ),
            (
                "https:\\\\forge.example\\x".into(),
                ReleaseRefusal::Backslash,
            ),
            (format!("{OBJ}/x\r"), ReleaseRefusal::ControlCharacter),
            (
                format!("{OBJ}/x\r\nHost: evil"),
                ReleaseRefusal::ControlCharacter,
            ),
            (format!("{OBJ}/x\u{85}"), ReleaseRefusal::ControlCharacter),
            (format!("{OBJ}/x\u{2028}"), ReleaseRefusal::Whitespace),
            (format!(" {OBJ}/x"), ReleaseRefusal::Whitespace),
            (format!("{OBJ}/a b"), ReleaseRefusal::Whitespace),
            ("https://[::1]/x".into(), ReleaseRefusal::IpLiteral),
            (
                "https://[2606:50c0:8000::154]/x".into(),
                ReleaseRefusal::IpLiteral,
            ),
            ("https://127.0.0.1/x".into(), ReleaseRefusal::IpLiteral),
            (
                "https://185.199.108.154/x".into(),
                ReleaseRefusal::IpLiteral,
            ),
            (
                "https://forge.example./x".into(),
                ReleaseRefusal::TrailingDot,
            ),
            ("https://forge.example:444/x".into(), ReleaseRefusal::Port),
            (
                "https://obj\u{e9}cts.githubusercontent.com/x".into(),
                ReleaseRefusal::NonAscii,
            ),
            ("https://".into(), ReleaseRefusal::EmptyHost),
            ("https://:443/x".into(), ReleaseRefusal::EmptyHost),
            (long, ReleaseRefusal::LocationTooLong),
            (format!("{OBJ}/x#frag"), ReleaseRefusal::Fragment),
            (format!("{OBJ}/x?sig=SECRET#frag"), ReleaseRefusal::Fragment),
            (
                "https://evil.example/x".into(),
                ReleaseRefusal::HostNotAllowed,
            ),
            (
                "https://evil.forge.example/x".into(),
                ReleaseRefusal::HostNotAllowed,
            ),
            (
                "https://githubusercontent.com/x".into(),
                ReleaseRefusal::HostNotAllowed,
            ),
        ];
        for (location, reason) in table {
            let fake = Fake::new(vec![redirect(302, &location), ok(b"never")]);
            let got = run(&fake).await;
            assert_eq!(got, Err(reason), "location {location:?}");
            let seen = fake.seen();
            assert_eq!(seen.len(), 1, "location {location:?} was requested");
            assert_eq!(seen[0].host, HOST);
        }
    }

    #[tokio::test]
    async fn release_follows_every_redirect_status_to_a_200() {
        for status in [301, 302, 303, 307, 308] {
            let fake = Fake::new(vec![
                redirect(status, &format!("{OBJ}/a?sig=SECRET")),
                redirect(status, "https://forge.example/b"),
                ok(b"body"),
            ]);
            assert_eq!(run(&fake).await, Ok(b"body".to_vec()), "status {status}");
            let seen = fake.seen();
            assert_eq!(seen.len(), 3);
            assert_eq!(seen[0].host, HOST);
            assert_eq!(seen[0].path, FIRST);
            assert_eq!(seen[1].host, HOST);
            assert_eq!(seen[1].path, "/a?sig=SECRET");
            assert_eq!(seen[2].host, HOST);
            assert_eq!(seen[2].path, "/b");
            for hop in seen {
                assert!(!hop.authorization);
                assert!(!hop.allow_private);
                assert_eq!(hop.accept, "application/octet-stream");
            }
        }
    }

    #[tokio::test]
    async fn release_host_case_is_folded_before_matching() {
        let fake = Fake::new(vec![redirect(302, "https://FORGE.Example/a"), ok(b"x")]);
        assert_eq!(run(&fake).await, Ok(b"x".to_vec()));
        assert_eq!(fake.seen()[1].host, HOST);
    }

    #[tokio::test]
    async fn release_hop_cap_allows_three_and_refuses_the_fourth() {
        let three = Fake::new(vec![
            redirect(302, &format!("{OBJ}/1")),
            redirect(302, &format!("{OBJ}/2")),
            redirect(302, &format!("{OBJ}/3")),
            ok(b"x"),
        ]);
        assert_eq!(run(&three).await, Ok(b"x".to_vec()));
        let four = Fake::new(vec![
            redirect(302, &format!("{OBJ}/1")),
            redirect(302, &format!("{OBJ}/2")),
            redirect(302, &format!("{OBJ}/3")),
            redirect(302, &format!("{OBJ}/4")),
            ok(b"never"),
        ]);
        assert_eq!(run(&four).await, Err(ReleaseRefusal::TooManyHops));
        assert_eq!(four.seen().len(), 4);
    }

    #[tokio::test]
    async fn release_hop_cap_honours_a_shrunk_value() {
        let one = Fake::new(vec![redirect(302, &format!("{OBJ}/1")), ok(b"x")]);
        let fetcher = ReleaseFetcher::with_limits(one, host(), 1, RELEASE_CYCLE_TIMEOUT);
        assert_eq!(fetcher.fetch(FIRST, 8).await, Ok(b"x".to_vec()));
        let two = Fake::new(vec![
            redirect(302, &format!("{OBJ}/1")),
            redirect(302, &format!("{OBJ}/2")),
            ok(b"never"),
        ]);
        let fetcher = ReleaseFetcher::with_limits(two.clone(), host(), 1, RELEASE_CYCLE_TIMEOUT);
        assert_eq!(
            fetcher.fetch(FIRST, 8).await,
            Err(ReleaseRefusal::TooManyHops)
        );
        assert_eq!(two.seen().len(), 2);
    }

    #[tokio::test]
    async fn release_self_loop_and_cycle_are_refused() {
        let own = Fake::new(vec![
            redirect(302, &format!("{OBJ}/a")),
            redirect(302, &format!("{OBJ}/a")),
            ok(b"never"),
        ]);
        assert_eq!(run(&own).await, Err(ReleaseRefusal::Loop));
        assert_eq!(own.seen().len(), 2);
        let cycle = Fake::new(vec![
            redirect(302, &format!("{OBJ}/a")),
            redirect(302, &format!("{OBJ}/b")),
            redirect(302, &format!("{OBJ}/a")),
            ok(b"never"),
        ]);
        assert_eq!(run(&cycle).await, Err(ReleaseRefusal::Loop));
        assert_eq!(cycle.seen().len(), 3);
    }

    #[tokio::test]
    async fn release_final_status_must_be_200() {
        for status in [201, 204, 206, 404, 500] {
            let fake = Fake::new(vec![ForgeReply {
                status: StatusCode::from_u16(status).unwrap(),
                body: b"x".to_vec(),
                location: None,
            }]);
            assert_eq!(run(&fake).await, Err(ReleaseRefusal::BadStatus), "{status}");
        }
        let bare = Fake::new(vec![ForgeReply {
            status: StatusCode::FOUND,
            body: Vec::new(),
            location: None,
        }]);
        assert_eq!(run(&bare).await, Err(ReleaseRefusal::MissingLocation));
        let not_modified = Fake::new(vec![redirect(304, &format!("{OBJ}/a"))]);
        assert_eq!(run(&not_modified).await, Err(ReleaseRefusal::BadStatus));
        assert_eq!(not_modified.seen().len(), 1);
    }

    #[tokio::test]
    async fn release_body_cap_honours_a_shrunk_value() {
        let at = Fake::new(vec![ok(b"abcd")]);
        let fetcher = ReleaseFetcher::new(at, host());
        assert_eq!(fetcher.fetch(FIRST, 4).await, Ok(b"abcd".to_vec()));
        let over = Fake::new(vec![ok(b"abcde")]);
        let fetcher = ReleaseFetcher::new(over, host());
        assert_eq!(fetcher.fetch(FIRST, 4).await, Err(ReleaseRefusal::TooLarge));
    }

    #[tokio::test]
    async fn release_manifest_and_signature_caps_come_from_proto() {
        let manifest = Fake::new(vec![ok(&vec![b' '; fleet_proto::MAX_MANIFEST_BYTES])]);
        let got = ReleaseFetcher::new(manifest, host())
            .fetch_manifest(FIRST)
            .await;
        assert_eq!(got.unwrap().len(), fleet_proto::MAX_MANIFEST_BYTES);
        let manifest = Fake::new(vec![ok(&vec![b' '; fleet_proto::MAX_MANIFEST_BYTES + 1])]);
        let got = ReleaseFetcher::new(manifest, host())
            .fetch_manifest(FIRST)
            .await;
        assert_eq!(got, Err(ReleaseRefusal::TooLarge));
        let sig = Fake::new(vec![ok(&vec![b'x'; fleet_proto::MAX_SIGNATURE_BYTES])]);
        let got = ReleaseFetcher::new(sig, host())
            .fetch_signature(FIRST)
            .await;
        assert_eq!(got.unwrap().len(), fleet_proto::MAX_SIGNATURE_BYTES);
        let sig = Fake::new(vec![ok(&vec![b'x'; fleet_proto::MAX_SIGNATURE_BYTES + 1])]);
        let got = ReleaseFetcher::new(sig, host())
            .fetch_signature(FIRST)
            .await;
        assert_eq!(got, Err(ReleaseRefusal::TooLarge));
    }

    #[tokio::test]
    async fn release_transport_errors_map_to_refusals() {
        for (error, reason) in [
            (FetchError::Blocked, ReleaseRefusal::Blocked),
            (FetchError::Unavailable, ReleaseRefusal::Unavailable),
            (FetchError::TooLarge, ReleaseRefusal::TooLarge),
        ] {
            let fake = Fake::failing(error);
            assert_eq!(run(&fake).await, Err(reason));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn release_cycle_timeout_covers_the_whole_chain() {
        let hung = Fake::slow(vec![ok(b"x")], Duration::from_secs(60));
        assert_eq!(run(&hung).await, Err(ReleaseRefusal::Timeout));
        let slow_ok = Fake::slow(vec![ok(b"x")], Duration::from_secs(4));
        let fetcher = ReleaseFetcher::with_limits(slow_ok, host(), 3, Duration::from_secs(5));
        assert_eq!(fetcher.fetch(FIRST, 8).await, Ok(b"x".to_vec()));
        let two_hops = Fake::slow(
            vec![redirect(302, &format!("{OBJ}/a")), ok(b"x")],
            Duration::from_secs(4),
        );
        let fetcher = ReleaseFetcher::with_limits(two_hops, host(), 3, Duration::from_secs(5));
        assert_eq!(fetcher.fetch(FIRST, 8).await, Err(ReleaseRefusal::Timeout));
    }

    #[test]
    fn release_refusal_all_lists_every_variant_once() {
        let exhaustive = |reason: ReleaseRefusal| match reason {
            ReleaseRefusal::MissingLocation
            | ReleaseRefusal::LocationTooLong
            | ReleaseRefusal::ControlCharacter
            | ReleaseRefusal::Whitespace
            | ReleaseRefusal::Backslash
            | ReleaseRefusal::Relative
            | ReleaseRefusal::ProtocolRelative
            | ReleaseRefusal::Unparseable
            | ReleaseRefusal::Scheme
            | ReleaseRefusal::Userinfo
            | ReleaseRefusal::EmptyHost
            | ReleaseRefusal::IpLiteral
            | ReleaseRefusal::TrailingDot
            | ReleaseRefusal::NonAscii
            | ReleaseRefusal::Port
            | ReleaseRefusal::Fragment
            | ReleaseRefusal::HostNotAllowed
            | ReleaseRefusal::Loop
            | ReleaseRefusal::TooManyHops
            | ReleaseRefusal::BadStatus
            | ReleaseRefusal::TooLarge
            | ReleaseRefusal::Timeout
            | ReleaseRefusal::Blocked
            | ReleaseRefusal::Unavailable
            | ReleaseRefusal::GrantUnavailable => {}
        };
        for reason in ReleaseRefusal::ALL {
            exhaustive(reason);
        }
        let unique: HashSet<String> = ReleaseRefusal::ALL
            .iter()
            .map(|reason| format!("{reason:?}"))
            .collect();
        assert_eq!(unique.len(), ReleaseRefusal::ALL.len());
    }

    #[tokio::test]
    async fn release_follows_a_redirect_to_a_tagged_asset_on_the_release_host() {
        let fake = Fake::new(vec![
            redirect(
                303,
                "https://forge.example/o/r/releases/download/v1.2.3/manifest.json",
            ),
            ok(b"body"),
        ]);
        assert_eq!(run(&fake).await, Ok(b"body".to_vec()));
        let seen = fake.seen();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].host, HOST);
        assert_eq!(seen[0].path, FIRST);
        assert_eq!(seen[1].host, HOST);
        assert_eq!(seen[1].path, "/o/r/releases/download/v1.2.3/manifest.json");
    }

    #[tokio::test]
    async fn release_self_loop_on_the_release_host_is_refused_as_a_loop() {
        let fake = Fake::new(vec![
            redirect(302, &format!("https://forge.example{FIRST}")),
            ok(b"never"),
        ]);
        assert_eq!(run(&fake).await, Err(ReleaseRefusal::Loop));
        assert_eq!(fake.seen().len(), 1);
    }

    #[tokio::test]
    async fn release_redirect_to_a_github_host_is_refused() {
        for location in [
            "https://github.com/o/r/releases/download/v1.2.3/manifest.json",
            "https://objects.githubusercontent.com/x",
            "https://release-assets.githubusercontent.com/x?sig=SECRET",
        ] {
            let fake = Fake::new(vec![redirect(302, location), ok(b"never")]);
            assert_eq!(
                run(&fake).await,
                Err(ReleaseRefusal::HostNotAllowed),
                "{location}"
            );
            let seen = fake.seen();
            assert_eq!(seen.len(), 1, "{location}");
            assert_eq!(seen[0].host, HOST);
        }
    }

    #[tokio::test]
    async fn release_first_hop_goes_to_the_configured_host() {
        let other = UpdateHost::parse("releases.forge.example").unwrap();
        let fake = Fake::new(vec![ok(b"x")]);
        let got = ReleaseFetcher::new(fake.clone(), other)
            .fetch(FIRST, 8)
            .await;
        assert_eq!(got, Ok(b"x".to_vec()));
        assert_eq!(fake.seen()[0].host, "releases.forge.example");
    }

    #[tokio::test]
    async fn release_redirect_hosts_other_than_the_configured_host_are_refused() {
        for candidate in [
            "evil.example",
            "evil.forge.example",
            "forge.example.evil.example",
            "forgeexample",
            "github.com",
        ] {
            let fake = Fake::new(vec![
                redirect(302, &format!("https://{candidate}/x")),
                ok(b"never"),
            ]);
            assert_eq!(
                run(&fake).await,
                Err(ReleaseRefusal::HostNotAllowed),
                "{candidate}"
            );
            assert_eq!(fake.seen().len(), 1, "{candidate}");
        }
    }

    #[tokio::test]
    async fn release_location_of_exactly_the_cap_passes_the_scan_and_one_over_is_refused() {
        let prefix = format!("{OBJ}/");
        let at = format!("{prefix}{}", "a".repeat(MAX_LOCATION_BYTES - prefix.len()));
        assert_eq!(at.len(), MAX_LOCATION_BYTES);
        assert_eq!(scan(&at), Ok(()));
        let fake = Fake::new(vec![redirect(302, &at), ok(b"x")]);
        assert_eq!(run(&fake).await, Ok(b"x".to_vec()));
        let over = format!("{at}a");
        assert_eq!(scan(&over), Err(ReleaseRefusal::LocationTooLong));
        let fake = Fake::new(vec![redirect(302, &over), ok(b"never")]);
        assert_eq!(run(&fake).await, Err(ReleaseRefusal::LocationTooLong));
        assert_eq!(fake.seen().len(), 1);
    }

    #[tokio::test]
    async fn release_explicit_default_port_is_accepted() {
        let fake = Fake::new(vec![redirect(302, "https://forge.example:443/x"), ok(b"x")]);
        assert_eq!(run(&fake).await, Ok(b"x".to_vec()));
        assert_eq!(fake.seen()[1].path, "/x");
    }

    #[tokio::test]
    async fn release_literal_at_sign_in_a_query_is_refused_as_userinfo() {
        let fake = Fake::new(vec![
            redirect(302, &format!("{OBJ}/x?email=a@b")),
            ok(b"never"),
        ]);
        assert_eq!(run(&fake).await, Err(ReleaseRefusal::Userinfo));
        assert_eq!(fake.seen().len(), 1);
    }

    #[tokio::test]
    async fn release_first_hop_path_is_scanned_with_no_request() {
        let table = [
            ("/o/r\\x", ReleaseRefusal::Backslash),
            ("/o/r x", ReleaseRefusal::Whitespace),
            ("/o/r\tx", ReleaseRefusal::ControlCharacter),
            ("/o/r\nx", ReleaseRefusal::ControlCharacter),
            ("/o/r\u{85}x", ReleaseRefusal::ControlCharacter),
            ("/o/r\u{2028}x", ReleaseRefusal::Whitespace),
            ("/o/r\u{e9}x", ReleaseRefusal::NonAscii),
            ("/o/r#frag", ReleaseRefusal::Fragment),
            ("/o/r?x=1#", ReleaseRefusal::Fragment),
        ];
        for (path, reason) in table {
            let fake = Fake::new(vec![ok(b"never")]);
            let got = ReleaseFetcher::new(fake.clone(), host())
                .fetch(path, 8)
                .await;
            assert_eq!(got, Err(reason), "path {path:?}");
            assert!(fake.seen().is_empty(), "path {path:?} was requested");
        }
    }

    #[test]
    fn release_refusals_echo_no_input_or_query() {
        for reason in ReleaseRefusal::ALL {
            let text = format!("{reason} {reason:?}");
            assert!(!text.contains("SECRET") && !text.contains("sig="));
        }
    }

    mod grants {
        use std::io;
        use std::net::{Ipv4Addr, SocketAddr};
        use std::sync::atomic::{AtomicUsize, Ordering};

        use tokio::net::TcpStream;

        use super::*;
        use crate::cred::https::tls_config;
        use crate::cred::pinned::{Dial, PinnedHttps, Resolve};

        const RESOLVED: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
        const OTHER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 6));

        struct Private;

        #[tonic::async_trait]
        impl Resolve for Private {
            async fn resolve(&self, _: &str) -> io::Result<Vec<IpAddr>> {
                Ok(vec![RESOLVED])
            }
        }

        #[derive(Default)]
        struct Counting(Dials);

        #[tonic::async_trait]
        impl Dial for Counting {
            async fn dial(&self, addr: SocketAddr) -> io::Result<TcpStream> {
                self.0.lock().unwrap().push(addr);
                Err(io::ErrorKind::ConnectionRefused.into())
            }
        }

        struct Granted(Mutex<Result<Vec<IpAddr>, GrantLookupFailed>>, AtomicUsize);

        impl Granted {
            fn new(value: Result<Vec<IpAddr>, GrantLookupFailed>) -> Arc<Self> {
                Arc::new(Self(Mutex::new(value), AtomicUsize::new(0)))
            }
        }

        #[tonic::async_trait]
        impl ReleaseGrants for Granted {
            async fn approved(&self, host: &UpdateHost) -> Result<Vec<IpAddr>, GrantLookupFailed> {
                assert_eq!(host.as_str(), HOST);
                self.1.fetch_add(1, Ordering::SeqCst);
                self.0.lock().unwrap().clone()
            }
        }

        type Dials = Arc<Mutex<Vec<SocketAddr>>>;

        fn pinned() -> (Arc<PinnedHttps<Private, Counting>>, Dials) {
            let dials = Arc::new(Mutex::new(Vec::new()));
            let transport =
                PinnedHttps::new(Private, Counting(dials.clone()), tls_config().unwrap());
            (Arc::new(transport), dials)
        }

        #[tokio::test]
        async fn private_release_host_without_a_grant_is_refused_before_any_dial() {
            for grants in [None, Some(Granted::new(Ok(Vec::new())))] {
                let (transport, dials) = pinned();
                let fetcher = ReleaseFetcher::new(transport, host());
                let fetcher = match grants {
                    Some(grants) => fetcher.with_grants(grants),
                    None => fetcher,
                };
                assert_eq!(
                    fetcher.fetch(FIRST, 1024).await,
                    Err(ReleaseRefusal::Blocked)
                );
                assert_eq!(*dials.lock().unwrap(), Vec::<SocketAddr>::new());
            }
        }

        #[tokio::test]
        async fn grant_for_the_resolved_private_address_is_dialled() {
            let (transport, dials) = pinned();
            let fetcher = ReleaseFetcher::new(transport, host())
                .with_grants(Granted::new(Ok(vec![RESOLVED])));
            assert_eq!(
                fetcher.fetch(FIRST, 1024).await,
                Err(ReleaseRefusal::Unavailable)
            );
            assert_eq!(*dials.lock().unwrap(), vec![SocketAddr::new(RESOLVED, 443)]);
        }

        #[tokio::test]
        async fn grant_for_a_different_private_address_is_refused_before_any_dial() {
            let (transport, dials) = pinned();
            let fetcher =
                ReleaseFetcher::new(transport, host()).with_grants(Granted::new(Ok(vec![OTHER])));
            assert_eq!(
                fetcher.fetch(FIRST, 1024).await,
                Err(ReleaseRefusal::Blocked)
            );
            assert_eq!(*dials.lock().unwrap(), Vec::<SocketAddr>::new());
        }

        #[tokio::test]
        async fn grant_reaches_every_hop_on_the_release_host() {
            let fake = Fake::new(vec![
                redirect(302, &format!("{OBJ}/a?sig=SECRET")),
                ok(b"body"),
            ]);
            let fetcher = ReleaseFetcher::new(fake.clone(), host())
                .with_grants(Granted::new(Ok(vec![RESOLVED])));
            assert_eq!(fetcher.fetch(FIRST, 1024).await, Ok(b"body".to_vec()));
            let seen = fake.seen();
            assert_eq!(seen.len(), 2);
            assert!(seen.iter().all(|hop| hop.allow_private && hop.host == HOST));
        }

        #[tokio::test]
        async fn redirect_to_another_host_does_not_inherit_the_grant() {
            let fake = Fake::new(vec![redirect(302, "https://evil.example/x"), ok(b"never")]);
            let fetcher = ReleaseFetcher::new(fake.clone(), host())
                .with_grants(Granted::new(Ok(vec![RESOLVED])));
            assert_eq!(
                fetcher.fetch(FIRST, 1024).await,
                Err(ReleaseRefusal::HostNotAllowed)
            );
            let seen = fake.seen();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].host, HOST);
            assert!(seen[0].allow_private);
        }

        #[tokio::test]
        async fn failed_grant_lookup_refuses_before_any_request() {
            let fake = Fake::new(vec![ok(b"never")]);
            let grants = Granted::new(Err(GrantLookupFailed));
            let fetcher = ReleaseFetcher::new(fake.clone(), host()).with_grants(grants.clone());
            assert_eq!(
                fetcher.fetch(FIRST, 1024).await,
                Err(ReleaseRefusal::GrantUnavailable)
            );
            assert_eq!(fake.seen(), Vec::<Seen>::new());
            assert_eq!(grants.1.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn grant_is_read_on_every_fetch() {
            let fake = Fake::new(vec![ok(b"one"), ok(b"two")]);
            let grants = Granted::new(Ok(vec![RESOLVED]));
            let fetcher = ReleaseFetcher::new(fake.clone(), host()).with_grants(grants.clone());
            assert_eq!(fetcher.fetch(FIRST, 1024).await, Ok(b"one".to_vec()));
            *grants.0.lock().unwrap() = Ok(Vec::new());
            assert_eq!(fetcher.fetch(FIRST, 1024).await, Ok(b"two".to_vec()));
            let seen = fake.seen();
            assert!(seen[0].allow_private);
            assert!(!seen[1].allow_private);
            assert_eq!(grants.1.load(Ordering::SeqCst), 2);
        }
    }
}
