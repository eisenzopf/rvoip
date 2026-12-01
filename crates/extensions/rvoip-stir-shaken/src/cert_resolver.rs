//! `CertResolver` trait: fetch the X.509 certificate that signed a
//! PASSporT, given the `info=` URL on the SIP `Identity` header.
//!
//! Pluggable so applications can supply a cache, an in-tree stub for
//! tests, or a private repository fetcher. The reference impl
//! (`ReqwestCertResolver`) uses `reqwest` with rustls-tls.
//!
//! ## The fetch URL is attacker-controlled
//!
//! The `info=` / `x5u` URL arrives in an unauthenticated inbound SIP
//! request, and it has to be fetched before the PASSporT signature can
//! be checked. [`ReqwestCertResolver`] therefore treats it as hostile
//! by default:
//!
//! - only `https://` URLs are fetched;
//! - the host's addresses are checked when the connection is made, not
//!   only when the URL is parsed, so a name that resolves (or later
//!   re-resolves) to a loopback, private, link-local, unique-local,
//!   multicast, unspecified or otherwise non-public address is refused
//!   (see [`is_public_ip`]);
//! - IP-literal hosts are checked the same way before any connection;
//! - redirects are not followed (opt in with
//!   [`ReqwestCertResolver::with_max_redirects`]; every hop is then
//!   re-validated);
//! - system / environment HTTP proxies are ignored, because a proxy
//!   would make the connect-time address check meaningless;
//! - connect and total timeouts apply;
//! - the body is read in chunks and the fetch is aborted as soon as it
//!   exceeds the size cap, so an oversized body is never buffered;
//! - optionally, only hosts on an allow-list are fetched
//!   ([`ReqwestCertResolver::with_allowed_hosts`]).

use crate::errors::VerifierError;
use async_trait::async_trait;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use url::{Host, Url};

/// Fetch raw certificate bytes (DER or PEM) from the `info=` URL.
///
/// Implementations must:
/// - Reject non-HTTPS URLs (RFC 8224 §6.1 forbids fetching over
///   unauthenticated transports).
/// - Refuse to connect to loopback, private, link-local and other
///   non-public addresses, checking the addresses actually connected
///   to (the URL comes from an unauthenticated request).
/// - Enforce a sensible size cap (a few hundred KB max) while reading,
///   not after buffering the body.
/// - Time out reasonable: typical STIR/SHAKEN deployments expect
///   sub-second cert fetches and aggressive caching at the verifier.
#[async_trait]
pub trait CertResolver: Send + Sync {
    async fn fetch(&self, url: &Url) -> Result<Vec<u8>, VerifierError>;
}

/// Default cap on the certificate response body: 256 KiB.
pub const DEFAULT_CERT_MAX_BYTES: usize = 256 * 1024;
/// Default total timeout for one certificate fetch (connect, TLS,
/// request and body): 5 seconds.
pub const DEFAULT_CERT_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// Default TCP connect timeout for a certificate fetch: 2 seconds.
pub const DEFAULT_CERT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Default number of HTTP redirects followed: none.
pub const DEFAULT_CERT_MAX_REDIRECTS: usize = 0;

/// The fetch policy shared by the resolver, its DNS hook and its
/// redirect hook.
#[derive(Clone, Debug)]
struct FetchPolicy {
    max_bytes: usize,
    timeout: Duration,
    connect_timeout: Duration,
    max_redirects: usize,
    /// Lower-cased host names (or IP literal strings); `None` = any
    /// public host.
    allowed_hosts: Option<Vec<String>>,
    /// Public, documented opt-out of the address block-list.
    allow_non_public_addresses: bool,
    /// Test-only relaxation; only settable from `#[cfg(test)]` code,
    /// so it is always `false` in a library build.
    test_relax: TestRelax,
}

#[derive(Clone, Copy, Debug, Default)]
struct TestRelax {
    allow_http: bool,
    allow_loopback: bool,
}

impl Default for FetchPolicy {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_CERT_MAX_BYTES,
            timeout: DEFAULT_CERT_FETCH_TIMEOUT,
            connect_timeout: DEFAULT_CERT_CONNECT_TIMEOUT,
            max_redirects: DEFAULT_CERT_MAX_REDIRECTS,
            allowed_hosts: None,
            allow_non_public_addresses: false,
            test_relax: TestRelax::default(),
        }
    }
}

impl FetchPolicy {
    fn ip_permitted(&self, ip: IpAddr) -> bool {
        if self.allow_non_public_addresses || is_public_ip(ip) {
            return true;
        }
        self.test_relax.allow_loopback && canonical_ip(ip).is_loopback()
    }

    /// Check a URL (the original one or a redirect hop) before any
    /// connection is made to it.
    fn check_url(&self, url: &Url) -> Result<(), VerifierError> {
        let scheme_ok =
            url.scheme() == "https" || (self.test_relax.allow_http && url.scheme() == "http");
        if !scheme_ok {
            return Err(VerifierError::BadInfo(format!(
                "info= URL must use https scheme, got {}",
                url.scheme()
            )));
        }
        let host = url
            .host()
            .ok_or_else(|| VerifierError::BadInfo("info= URL has no host".into()))?;
        if let Some(allowed) = &self.allowed_hosts {
            let name = match &host {
                Host::Domain(d) => d.trim_end_matches('.').to_ascii_lowercase(),
                Host::Ipv4(ip) => ip.to_string(),
                Host::Ipv6(ip) => ip.to_string(),
            };
            if !allowed.contains(&name) {
                return Err(VerifierError::BadInfo(format!(
                    "info= host {} is not on the certificate host allow-list",
                    name
                )));
            }
        }
        let literal = match host {
            Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
            Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
            Host::Domain(_) => None,
        };
        if let Some(ip) = literal {
            if !self.ip_permitted(ip) {
                return Err(VerifierError::BadInfo(format!(
                    "info= URL points at non-public address {}; refusing to fetch",
                    ip
                )));
            }
        }
        Ok(())
    }
}

/// DNS hook installed on the reqwest client. reqwest connects only to
/// the addresses this returns, so filtering here is what stops a name
/// that resolves to an internal address (including DNS rebinding,
/// since every connection resolves afresh through this hook).
struct PublicOnlyResolver {
    policy: Arc<FetchPolicy>,
}

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.policy.clone();
        let host = name.as_str().to_string();
        Box::pin(async move {
            let resolved: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let permitted: Vec<SocketAddr> = resolved
                .iter()
                .copied()
                .filter(|addr| policy.ip_permitted(addr.ip()))
                .collect();
            if permitted.is_empty() {
                let err: Box<dyn std::error::Error + Send + Sync> = format!(
                    "certificate host {} resolves only to non-public addresses {:?}; refusing to connect",
                    host,
                    resolved.iter().map(|a| a.ip()).collect::<Vec<_>>()
                )
                .into();
                return Err(err);
            }
            let addrs: reqwest::dns::Addrs = Box::new(permitted.into_iter());
            Ok(addrs)
        })
    }
}

/// Reference implementation using `reqwest`.
///
/// Safe defaults, each one builder call away:
///
/// | Limit | Default | Builder |
/// |---|---|---|
/// | Body size cap (streamed) | 256 KiB | [`with_max_bytes`](Self::with_max_bytes) |
/// | Total timeout | 5 s | [`with_timeout`](Self::with_timeout) |
/// | Connect timeout | 2 s | [`with_connect_timeout`](Self::with_connect_timeout) |
/// | Redirects followed | 0 | [`with_max_redirects`](Self::with_max_redirects) |
/// | Host allow-list | none (any public host) | [`with_allowed_hosts`](Self::with_allowed_hosts) |
/// | Non-public addresses | refused | [`danger_allow_non_public_addresses`](Self::danger_allow_non_public_addresses) |
///
/// Only `https://` URLs are fetched, and system / environment proxies
/// are not used. Applications typically wrap this in a caching layer
/// keyed by URL.
pub struct ReqwestCertResolver {
    client: reqwest::Client,
    policy: Arc<FetchPolicy>,
}

impl ReqwestCertResolver {
    /// Resolver with the safe defaults listed on the type.
    pub fn new() -> Self {
        Self::from_policy(FetchPolicy::default())
    }

    fn from_policy(policy: FetchPolicy) -> Self {
        let policy = Arc::new(policy);
        let redirect = if policy.max_redirects == 0 {
            reqwest::redirect::Policy::none()
        } else {
            let hook_policy = policy.clone();
            reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() > hook_policy.max_redirects {
                    let msg = format!("too many redirects (limit {})", hook_policy.max_redirects);
                    return attempt.error(msg);
                }
                match hook_policy.check_url(attempt.url()) {
                    Ok(()) => attempt.follow(),
                    Err(e) => {
                        let msg = format!("redirect refused: {}", e);
                        attempt.error(msg)
                    }
                }
            })
        };
        let client = crate::ring_http_client_builder()
            .no_proxy()
            .redirect(redirect)
            .timeout(policy.timeout)
            .connect_timeout(policy.connect_timeout)
            .dns_resolver(PublicOnlyResolver {
                policy: policy.clone(),
            })
            .build()
            .expect("reqwest client should build with default config");
        Self { client, policy }
    }

    fn rebuild(&self, edit: impl FnOnce(&mut FetchPolicy)) -> Self {
        let mut policy = (*self.policy).clone();
        edit(&mut policy);
        Self::from_policy(policy)
    }

    /// Cap on the certificate response body, in bytes. The body is read
    /// in chunks and the fetch fails as soon as it exceeds this, so an
    /// oversized body is never fully buffered. A `Content-Length` above
    /// the cap fails before the body is read. Default: 256 KiB
    /// ([`DEFAULT_CERT_MAX_BYTES`]).
    pub fn with_max_bytes(self, max_bytes: usize) -> Self {
        self.rebuild(|p| p.max_bytes = max_bytes)
    }

    /// Total deadline for one fetch: connect, TLS, request and the
    /// whole body. Default: 5 s ([`DEFAULT_CERT_FETCH_TIMEOUT`]).
    pub fn with_timeout(self, timeout: Duration) -> Self {
        self.rebuild(|p| p.timeout = timeout)
    }

    /// TCP connect timeout. Default: 2 s
    /// ([`DEFAULT_CERT_CONNECT_TIMEOUT`]).
    pub fn with_connect_timeout(self, timeout: Duration) -> Self {
        self.rebuild(|p| p.connect_timeout = timeout)
    }

    /// Follow up to `max` HTTP redirects. Every hop is re-validated
    /// against the same rules as the original URL (https only, host
    /// allow-list, no non-public IP literals, and the connect-time
    /// address check). Default: 0, redirects are not followed and a
    /// 3xx response is a fetch failure ([`DEFAULT_CERT_MAX_REDIRECTS`]).
    pub fn with_max_redirects(self, max: usize) -> Self {
        self.rebuild(|p| p.max_redirects = max)
    }

    /// Fetch certificates only from these hosts (exact, case-insensitive
    /// match on the URL host; IP literals in their canonical text form).
    /// Applies to redirect hops too. Default: no allow-list, any public
    /// host is fetched.
    pub fn with_allowed_hosts<I, S>(self, hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let hosts: Vec<String> = hosts
            .into_iter()
            .map(|h| h.as_ref().trim_end_matches('.').to_ascii_lowercase())
            .collect();
        self.rebuild(|p| p.allowed_hosts = Some(hosts))
    }

    /// **Dangerous.** Allow fetching from loopback, private, link-local
    /// and other non-public addresses (see [`is_public_ip`]).
    ///
    /// The `info=` URL comes from an unauthenticated inbound request, so
    /// with this set any caller can make the verifier issue HTTPS
    /// requests into the host's own network. Only enable it when the
    /// certificate repository really is on a private network, and
    /// combine it with [`with_allowed_hosts`](Self::with_allowed_hosts).
    /// Default: off.
    pub fn danger_allow_non_public_addresses(self, allow: bool) -> Self {
        self.rebuild(|p| p.allow_non_public_addresses = allow)
    }

    /// Test-only relaxation: allow `http://` and loopback addresses so
    /// unit tests can run local servers. Not compiled into the library.
    #[cfg(test)]
    fn relaxed_for_loopback_tests(self) -> Self {
        self.rebuild(|p| {
            p.test_relax = TestRelax {
                allow_http: true,
                allow_loopback: true,
            }
        })
    }
}

impl Default for ReqwestCertResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ReqwestCertResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReqwestCertResolver")
            .field("max_bytes", &self.policy.max_bytes)
            .field("timeout", &self.policy.timeout)
            .field("connect_timeout", &self.policy.connect_timeout)
            .field("max_redirects", &self.policy.max_redirects)
            .field("allowed_hosts", &self.policy.allowed_hosts)
            .field(
                "allow_non_public_addresses",
                &self.policy.allow_non_public_addresses,
            )
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl CertResolver for ReqwestCertResolver {
    async fn fetch(&self, url: &Url) -> Result<Vec<u8>, VerifierError> {
        self.policy.check_url(url)?;
        let max_bytes = self.policy.max_bytes;
        let mut resp = self
            .client
            .get(url.as_str())
            .send()
            .await
            .map_err(|e| VerifierError::CertFetch(error_chain(&e)))?;
        if !resp.status().is_success() {
            return Err(VerifierError::CertFetch(format!(
                "HTTP {} from {}",
                resp.status(),
                url
            )));
        }
        if let Some(len) = resp.content_length() {
            if len > max_bytes as u64 {
                return Err(VerifierError::CertFetch(format!(
                    "cert too large: Content-Length {} exceeds cap {}",
                    len, max_bytes
                )));
            }
        }
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| VerifierError::CertFetch(error_chain(&e)))?
        {
            if body.len().saturating_add(chunk.len()) > max_bytes {
                return Err(VerifierError::CertFetch(format!(
                    "cert too large: body exceeds cap {} bytes",
                    max_bytes
                )));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

/// Render an error with its source chain; reqwest's top-level message
/// alone ("error sending request") hides the reason.
fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut out = err.to_string();
    let mut source = err.source();
    while let Some(s) = source {
        out.push_str(": ");
        out.push_str(&s.to_string());
        source = s.source();
    }
    out
}

/// Unwrap IPv4-mapped (`::ffff:a.b.c.d`) IPv6 addresses to IPv4.
fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// True when `ip` is a globally routable unicast address that the
/// certificate fetcher may connect to.
///
/// Refused (returns `false`): unspecified, loopback, RFC 1918 private,
/// carrier-grade NAT (100.64/10), link-local (169.254/16, fe80::/10,
/// which covers cloud metadata endpoints), unique-local (fc00::/7),
/// site-local (fec0::/10), multicast, broadcast, reserved (240/4),
/// "this network" (0/8), IETF protocol assignments (192.0.0/24),
/// benchmarking (198.18/15), documentation ranges, discard-only
/// (100::/64), Teredo (2001::/32) and ORCHID / documentation prefixes
/// under 2001::/23 that are not global. IPv6 forms that embed an IPv4
/// address (IPv4-mapped `::ffff:0:0/96`, IPv4-compatible `::/96`,
/// NAT64 `64:ff9b::/96`, 6to4 `2002::/16`) are judged by the embedded
/// IPv4 address; local-use NAT64 (`64:ff9b:1::/48`) is refused.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    let blocked = ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || o[0] == 0 // 0.0.0.0/8 "this network"
        || o[0] >= 240 // 240.0.0.0/4 reserved
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 CGNAT
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
        || (o[0] == 198 && (o[1] & 0xfe) == 18); // 198.18.0.0/15
    !blocked
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let s = ip.segments();
    // IPv4-compatible ::a.b.c.d (deprecated; includes :: and ::1,
    // which the IPv4 check refuses as 0.0.0.0 / 0.0.0.1).
    if s[..6].iter().all(|&x| x == 0) {
        return is_public_ipv4(Ipv4Addr::new(
            (s[6] >> 8) as u8,
            s[6] as u8,
            (s[7] >> 8) as u8,
            s[7] as u8,
        ));
    }
    // NAT64 well-known prefix 64:ff9b::/96 embeds an IPv4 address.
    if s[0] == 0x64 && s[1] == 0xff9b && s[2..6].iter().all(|&x| x == 0) {
        return is_public_ipv4(Ipv4Addr::new(
            (s[6] >> 8) as u8,
            s[6] as u8,
            (s[7] >> 8) as u8,
            s[7] as u8,
        ));
    }
    // 6to4 2002::/16 embeds an IPv4 address in bits 16..48.
    if s[0] == 0x2002 {
        return is_public_ipv4(Ipv4Addr::new(
            (s[1] >> 8) as u8,
            s[1] as u8,
            (s[2] >> 8) as u8,
            s[2] as u8,
        ));
    }
    let blocked = ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast() // ff00::/8
        || (s[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (s[0] & 0xffc0) == 0xfec0 // site-local fec0::/10
        || (s[0] & 0xfe00) == 0xfc00 // unique-local fc00::/7
        || (s[0] == 0x64 && s[1] == 0xff9b && s[2] == 1) // local-use NAT64 64:ff9b:1::/48
        || (s[0] == 0x100 && s[1..4].iter().all(|&x| x == 0)) // discard 100::/64
        || (s[0] == 0x2001 && s[1] == 0) // Teredo 2001::/32
        || (s[0] == 0x2001 && s[1] == 0xdb8) // documentation 2001:db8::/32
        || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x10) // ORCHID 2001:10::/28
        || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x20) // ORCHIDv2 2001:20::/28
        || (s[0] == 0x3fff && s[1] <= 0x0fff); // documentation 3fff::/20
    !blocked
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A loopback listener that counts accepted connections and answers
    /// each with `response` (written in `repeat` copies when the body is
    /// meant to be large).
    struct TestServer {
        port: u16,
        accepted: Arc<AtomicUsize>,
    }

    impl TestServer {
        async fn start(head: String, body_chunk: Vec<u8>, repeat: usize) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().unwrap().port();
            let accepted = Arc::new(AtomicUsize::new(0));
            let counter = accepted.clone();
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    let head = head.clone();
                    let body_chunk = body_chunk.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let _ = sock.read(&mut buf).await;
                        if sock.write_all(head.as_bytes()).await.is_err() {
                            return;
                        }
                        for _ in 0..repeat {
                            if sock.write_all(&body_chunk).await.is_err() {
                                return;
                            }
                        }
                        let _ = sock.shutdown().await;
                    });
                }
            });
            Self { port, accepted }
        }

        /// A listener that accepts and counts but never answers.
        async fn silent() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().unwrap().port();
            let accepted = Arc::new(AtomicUsize::new(0));
            let counter = accepted.clone();
            tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((sock, _)) = listener.accept().await {
                    counter.fetch_add(1, Ordering::SeqCst);
                    held.push(sock);
                }
            });
            Self { port, accepted }
        }

        fn accepted(&self) -> usize {
            self.accepted.load(Ordering::SeqCst)
        }
    }

    fn ok_head(content_length: Option<usize>) -> String {
        match content_length {
            Some(n) => format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/pkix-cert\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                n
            ),
            None => "HTTP/1.1 200 OK\r\nContent-Type: application/pkix-cert\r\nConnection: close\r\n\r\n"
                .to_string(),
        }
    }

    fn redirect_head(location: &str) -> String {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            location
        )
    }

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[tokio::test]
    async fn rejects_non_https() {
        let resolver = ReqwestCertResolver::new();
        let url = Url::parse("http://example.org/cert.pem").unwrap();
        let err = resolver.fetch(&url).await.unwrap_err();
        match err {
            VerifierError::BadInfo(msg) => assert!(msg.contains("https")),
            other => panic!("expected BadInfo, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn default_refuses_http_to_a_live_loopback_server_without_connecting() {
        let server = TestServer::start(ok_head(Some(4)), b"cert".to_vec(), 1).await;
        let resolver = ReqwestCertResolver::new();
        let err = resolver
            .fetch(&url(&format!("http://127.0.0.1:{}/c.pem", server.port)))
            .await
            .unwrap_err();
        assert!(matches!(err, VerifierError::BadInfo(_)), "{:?}", err);
        assert_eq!(server.accepted(), 0, "no connection may be made");
    }

    #[tokio::test]
    async fn default_refuses_internal_ip_literals_without_connecting() {
        let resolver = ReqwestCertResolver::new();
        for target in [
            "https://127.0.0.1/c.pem",
            "https://127.1.2.3:8443/c.pem",
            "https://10.0.0.1/c.pem",
            "https://172.16.5.4/c.pem",
            "https://192.168.1.1/c.pem",
            "https://169.254.169.254/latest/meta-data/",
            "https://0.0.0.0/c.pem",
            "https://100.64.0.1/c.pem",
            "https://224.0.0.1/c.pem",
            "https://[::1]/c.pem",
            "https://[::]/c.pem",
            "https://[fe80::1]/c.pem",
            "https://[fd00::1]/c.pem",
            "https://[ff02::1]/c.pem",
            "https://[::ffff:127.0.0.1]/c.pem",
            "https://[::ffff:169.254.169.254]/c.pem",
            "https://[::127.0.0.1]/c.pem",
            "https://[64:ff9b::a00:1]/c.pem",
            "https://[2002:a00:1::]/c.pem",
            // Non-canonical IPv4 spellings the URL parser normalises.
            "https://2130706433/c.pem",
            "https://0x7f.1/c.pem",
        ] {
            let err = resolver.fetch(&url(target)).await.unwrap_err();
            match err {
                VerifierError::BadInfo(msg) => {
                    assert!(msg.contains("non-public"), "{}: {}", target, msg)
                }
                other => panic!("{}: expected BadInfo, got {:?}", target, other),
            }
        }
    }

    #[tokio::test]
    async fn default_refuses_live_loopback_server_by_ip_literal() {
        // A real listener on loopback proves the refusal is not just a
        // connection error: nothing ever reaches it.
        let server = TestServer::start(ok_head(Some(4)), b"cert".to_vec(), 1).await;
        let resolver = ReqwestCertResolver::new();
        for target in [
            format!("https://127.0.0.1:{}/c.pem", server.port),
            format!("https://[::ffff:127.0.0.1]:{}/c.pem", server.port),
        ] {
            let err = resolver.fetch(&url(&target)).await.unwrap_err();
            assert!(matches!(err, VerifierError::BadInfo(_)), "{:?}", err);
        }
        assert_eq!(server.accepted(), 0);
    }

    #[tokio::test]
    async fn default_refuses_hostname_resolving_to_loopback_without_connecting() {
        let server = TestServer::start(ok_head(Some(4)), b"cert".to_vec(), 1).await;
        let resolver = ReqwestCertResolver::new();
        let err = resolver
            .fetch(&url(&format!("https://localhost:{}/c.pem", server.port)))
            .await
            .unwrap_err();
        match err {
            VerifierError::CertFetch(msg) => {
                assert!(msg.contains("non-public"), "{}", msg)
            }
            other => panic!("expected CertFetch, got {:?}", other),
        }
        assert_eq!(server.accepted(), 0, "no connection may be made");
    }

    #[tokio::test]
    async fn resolver_hook_filters_non_public_addresses() {
        use reqwest::dns::Resolve;
        let hook = PublicOnlyResolver {
            policy: Arc::new(FetchPolicy::default()),
        };
        let err = match hook.resolve("localhost".parse().unwrap()).await {
            Ok(addrs) => panic!(
                "expected refusal, got {:?}",
                addrs.collect::<Vec<SocketAddr>>()
            ),
            Err(e) => e,
        };
        assert!(err.to_string().contains("non-public"), "{}", err);
    }

    #[tokio::test]
    async fn test_relaxation_is_off_by_default() {
        let policy = FetchPolicy::default();
        assert!(!policy.test_relax.allow_http);
        assert!(!policy.test_relax.allow_loopback);
        assert!(!policy.allow_non_public_addresses);
        assert_eq!(policy.max_redirects, 0);
        assert!(policy.allowed_hosts.is_none());
        let resolver = ReqwestCertResolver::new();
        assert!(!resolver.policy.test_relax.allow_http);
        assert!(!resolver.policy.test_relax.allow_loopback);
    }

    #[tokio::test]
    async fn relaxed_resolver_fetches_from_loopback() {
        let server = TestServer::start(ok_head(Some(4)), b"cert".to_vec(), 1).await;
        let resolver = ReqwestCertResolver::new().relaxed_for_loopback_tests();
        let body = resolver
            .fetch(&url(&format!("http://127.0.0.1:{}/c.pem", server.port)))
            .await
            .expect("fetch");
        assert_eq!(body, b"cert");
        // ...and by a name that resolves to loopback.
        let body = resolver
            .fetch(&url(&format!("http://localhost:{}/c.pem", server.port)))
            .await
            .expect("fetch by name");
        assert_eq!(body, b"cert");
    }

    #[tokio::test]
    async fn relaxation_still_refuses_other_internal_ranges() {
        let resolver = ReqwestCertResolver::new().relaxed_for_loopback_tests();
        for target in [
            "http://10.0.0.1/c.pem",
            "http://169.254.169.254/latest/meta-data/",
        ] {
            let err = resolver.fetch(&url(target)).await.unwrap_err();
            assert!(matches!(err, VerifierError::BadInfo(_)), "{:?}", err);
        }
    }

    #[tokio::test]
    async fn redirect_to_internal_address_is_not_followed_by_default() {
        let server = TestServer::start(
            redirect_head("http://169.254.169.254/latest/meta-data/"),
            vec![],
            0,
        )
        .await;
        let resolver = ReqwestCertResolver::new().relaxed_for_loopback_tests();
        let err = resolver
            .fetch(&url(&format!("http://127.0.0.1:{}/c.pem", server.port)))
            .await
            .unwrap_err();
        match err {
            VerifierError::CertFetch(msg) => assert!(msg.contains("302"), "{}", msg),
            other => panic!("expected CertFetch, got {:?}", other),
        }
        assert_eq!(server.accepted(), 1);
    }

    #[tokio::test]
    async fn redirect_hops_are_revalidated_when_redirects_are_enabled() {
        let resolver = ReqwestCertResolver::new()
            .relaxed_for_loopback_tests()
            .with_max_redirects(3);
        for location in [
            "http://10.0.0.1/c.pem".to_string(),
            "http://169.254.169.254/latest/meta-data/".to_string(),
            "http://[::ffff:10.0.0.1]/c.pem".to_string(),
            "https://10.0.0.1/c.pem".to_string(),
        ] {
            let server = TestServer::start(redirect_head(&location), vec![], 0).await;
            let err = resolver
                .fetch(&url(&format!("http://127.0.0.1:{}/c.pem", server.port)))
                .await
                .unwrap_err();
            match err {
                VerifierError::CertFetch(msg) => {
                    assert!(msg.contains("redirect refused"), "{}: {}", location, msg)
                }
                other => panic!("{}: expected CertFetch, got {:?}", location, other),
            }
        }
    }

    #[tokio::test]
    async fn permitted_redirect_is_followed_within_the_limit() {
        let target = TestServer::start(ok_head(Some(4)), b"cert".to_vec(), 1).await;
        let hop = TestServer::start(
            redirect_head(&format!("http://127.0.0.1:{}/c.pem", target.port)),
            vec![],
            0,
        )
        .await;
        let resolver = ReqwestCertResolver::new()
            .relaxed_for_loopback_tests()
            .with_max_redirects(1);
        let body = resolver
            .fetch(&url(&format!("http://127.0.0.1:{}/c.pem", hop.port)))
            .await
            .expect("fetch through one redirect");
        assert_eq!(body, b"cert");
    }

    #[tokio::test]
    async fn oversized_body_is_aborted_at_the_cap_without_content_length() {
        // 64 KiB chunks, 64 of them = 4 MiB, no Content-Length: the
        // resolver must stop reading at the 8 KiB cap.
        let server = TestServer::start(ok_head(None), vec![b'A'; 64 * 1024], 64).await;
        let resolver = ReqwestCertResolver::new()
            .relaxed_for_loopback_tests()
            .with_max_bytes(8 * 1024);
        let err = resolver
            .fetch(&url(&format!("http://127.0.0.1:{}/c.pem", server.port)))
            .await
            .unwrap_err();
        match err {
            VerifierError::CertFetch(msg) => assert!(msg.contains("too large"), "{}", msg),
            other => panic!("expected CertFetch, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn oversized_content_length_is_refused_before_reading() {
        let server = TestServer::start(ok_head(Some(1024 * 1024)), vec![b'A'; 1024], 1).await;
        let resolver = ReqwestCertResolver::new()
            .relaxed_for_loopback_tests()
            .with_max_bytes(8 * 1024);
        let err = resolver
            .fetch(&url(&format!("http://127.0.0.1:{}/c.pem", server.port)))
            .await
            .unwrap_err();
        match err {
            VerifierError::CertFetch(msg) => {
                assert!(msg.contains("Content-Length"), "{}", msg)
            }
            other => panic!("expected CertFetch, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn body_at_the_cap_is_accepted() {
        let server = TestServer::start(ok_head(None), vec![b'A'; 1024], 8).await;
        let resolver = ReqwestCertResolver::new()
            .relaxed_for_loopback_tests()
            .with_max_bytes(8 * 1024);
        let body = resolver
            .fetch(&url(&format!("http://127.0.0.1:{}/c.pem", server.port)))
            .await
            .expect("fetch");
        assert_eq!(body.len(), 8 * 1024);
    }

    #[tokio::test]
    async fn total_timeout_applies() {
        let server = TestServer::silent().await;
        let resolver = ReqwestCertResolver::new()
            .relaxed_for_loopback_tests()
            .with_timeout(Duration::from_millis(300));
        let started = std::time::Instant::now();
        let err = resolver
            .fetch(&url(&format!("http://127.0.0.1:{}/c.pem", server.port)))
            .await
            .unwrap_err();
        assert!(matches!(err, VerifierError::CertFetch(_)), "{:?}", err);
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(server.accepted(), 1);
    }

    #[tokio::test]
    async fn allow_list_refuses_other_hosts_before_connecting() {
        let server = TestServer::start(ok_head(Some(4)), b"cert".to_vec(), 1).await;
        let resolver = ReqwestCertResolver::new()
            .relaxed_for_loopback_tests()
            .with_allowed_hosts(["certs.example.com"]);
        let err = resolver
            .fetch(&url(&format!("http://127.0.0.1:{}/c.pem", server.port)))
            .await
            .unwrap_err();
        match err {
            VerifierError::BadInfo(msg) => assert!(msg.contains("allow-list"), "{}", msg),
            other => panic!("expected BadInfo, got {:?}", other),
        }
        assert_eq!(server.accepted(), 0);

        let resolver = ReqwestCertResolver::new()
            .relaxed_for_loopback_tests()
            .with_allowed_hosts(["LOCALHOST."]);
        let body = resolver
            .fetch(&url(&format!("http://localhost:{}/c.pem", server.port)))
            .await
            .expect("allow-listed host fetches");
        assert_eq!(body, b"cert");
    }

    #[tokio::test]
    async fn danger_option_allows_non_public_addresses() {
        let resolver = ReqwestCertResolver::new().danger_allow_non_public_addresses(true);
        let policy = &resolver.policy;
        assert!(policy.ip_permitted("10.0.0.1".parse().unwrap()));
        assert!(policy.ip_permitted("127.0.0.1".parse().unwrap()));
        assert!(policy.check_url(&url("https://10.0.0.1/c.pem")).is_ok());
        // https is still required.
        assert!(policy.check_url(&url("http://10.0.0.1/c.pem")).is_err());
    }

    #[test]
    fn ip_classification() {
        let public = [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "2606:4700:4700::1111",
            "2a00:1450:4001:80b::200e",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:808:808::1",
        ];
        for s in public {
            assert!(is_public_ip(s.parse().unwrap()), "{} should be public", s);
        }
        let blocked = [
            "0.0.0.0",
            "0.1.2.3",
            "127.0.0.1",
            "10.1.2.3",
            "172.31.255.255",
            "192.168.0.1",
            "169.254.169.254",
            "100.100.100.200",
            "192.0.0.170",
            "192.0.2.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.251",
            "239.255.255.250",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::127.0.0.1",
            "::10.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::7f00:1",
            "64:ff9b:1::1",
            "2002:7f00:1::",
            "2002:a9fe:a9fe::",
            "fe80::1",
            "febf::1",
            "fec0::1",
            "fc00::1",
            "fd12:3456::1",
            "ff02::1",
            "ff05::1:3",
            "100::1",
            "2001::1",
            "2001:db8::1",
            "2001:10::1",
            "2001:20::1",
            "3fff::1",
        ];
        for s in blocked {
            assert!(!is_public_ip(s.parse().unwrap()), "{} should be blocked", s);
        }
    }
}
