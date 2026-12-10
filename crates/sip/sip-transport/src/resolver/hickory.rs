//! Reference [`Resolver`] implementation backed by `hickory-resolver`.
//!
//! Walks the full RFC 3263 §4 ladder
//! IP-literal/explicit-port short-circuits → NAPTR (§4.1) →
//! fallback SRV chain (§4.2) → A/AAAA (§4.2 last resort).
//!
//! The implementation maps `hickory_resolver::error::ResolveError` to
//! [`ResolverError::Dns`] at the boundary so the dialog crate (and other
//! consumers) never need a transitive dep on hickory's error types.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hickory_resolver::config::{NameServerConfig, ResolverConfig, ResolverOpts};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::net::{DnsError, NetError};
use hickory_resolver::proto::rr::{RData, RecordType};
use hickory_resolver::TokioResolver;
use rvoip_sip_core::types::uri::{Host, Scheme};
use rvoip_sip_core::Uri;
use tracing::{debug, trace, warn};

use crate::resolver::srv::{
    default_port_for_scheme, expand_srv_priority_group, fallback_srv_chain, map_naptr_service,
    srv_service_name,
};
use crate::resolver::{
    select_transport_for_uri, AddressFamily, ResolvedTarget, Resolver, ResolverError,
};
use crate::transport::TransportType;

/// `HickoryResolver` runs the full RFC 3263 §4 ladder against an
/// underlying `TokioAsyncResolver`. Construct with
/// [`HickoryResolver::new_system`] for production (`/etc/resolv.conf`
/// or the OS resolver) or [`HickoryResolver::with_resolver`] for tests
/// that need to point at a fixture DNS server.
pub struct HickoryResolver {
    inner: Arc<TokioResolver>,
    /// When set, host lookups query only this family's records (A or
    /// AAAA); see [`HickoryResolver::with_address_family`].
    address_family: Option<AddressFamily>,
    /// Built from the host's DNS configuration ([`HickoryResolver::new_system`]
    /// or [`HickoryResolver::new_system_resilient`]). Only such resolvers may
    /// fall back to the operating-system resolver; see
    /// [`HickoryResolver::system_fallback_enabled`].
    from_system_config: bool,
}

impl std::fmt::Debug for HickoryResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HickoryResolver").finish_non_exhaustive()
    }
}

impl HickoryResolver {
    /// Build a resolver from the host system's DNS configuration
    /// (`/etc/resolv.conf` on Unix, OS-supplied resolver elsewhere).
    /// Forces EDNS0 on so large NAPTR responses don't get truncated.
    ///
    /// Returns `Err` if the system DNS config can't be loaded — typical
    /// in sandboxed CI without a resolv.conf. The dialog layer catches
    /// this and falls back to IP-literal-only resolution.
    pub fn new_system() -> Result<Self, ResolverError> {
        let (config, mut opts) = hickory_resolver::system_conf::read_system_conf()
            .map_err(|_| ResolverError::Dns("system DNS configuration unavailable".into()))?;
        opts.edns0 = true;
        let inner = build_tokio_resolver(config, opts)?;
        Ok(Self {
            inner: Arc::new(inner),
            address_family: None,
            from_system_config: true,
        })
    }

    /// Like [`new_system`](Self::new_system) but resilient to a slow or hung
    /// system DNS configuration read.
    ///
    /// `read_system_conf` can block for many seconds on a misconfigured or
    /// slow host (observed ~14s on macOS where a configured resolver is
    /// unreachable). This runs the config read on a blocking thread, caps it
    /// at `timeout`, and on timeout/failure falls back to hickory's default
    /// resolver config so the first resolution can never stall the caller.
    /// Always returns a usable resolver.
    pub async fn new_system_resilient(timeout: Duration) -> Self {
        let read = tokio::task::spawn_blocking(hickory_resolver::system_conf::read_system_conf);
        let (config, mut opts) = match tokio::time::timeout(timeout, read).await {
            Ok(Ok(Ok((config, opts)))) => (config, opts),
            Ok(Ok(Err(_))) => {
                warn!(
                    error_class = "configuration-read",
                    "system DNS config unavailable; using default resolver config"
                );
                (ResolverConfig::default(), ResolverOpts::default())
            }
            Ok(Err(_)) => {
                warn!(
                    error_class = "task-join",
                    "system DNS config unavailable; using default resolver config"
                );
                (ResolverConfig::default(), ResolverOpts::default())
            }
            Err(_) => {
                warn!("system DNS config read exceeded {timeout:?}; using default resolver config");
                (ResolverConfig::default(), ResolverOpts::default())
            }
        };
        opts.edns0 = true;
        let inner = build_tokio_resolver(config, opts).unwrap_or_else(|_| {
            warn!(
                error_class = "configuration-build",
                "resolver build failed; rebuilding from default config"
            );
            let mut default_opts = ResolverOpts::default();
            default_opts.edns0 = true;
            build_tokio_resolver(ResolverConfig::default(), default_opts)
                .expect("default Hickory resolver config must build")
        });
        Self {
            inner: Arc::new(inner),
            address_family: None,
            from_system_config: true,
        }
    }

    /// Build a resolver from explicit config + opts. Used by tests
    /// pointing at a local `hickory-server` fixture.
    pub fn with_resolver(config: ResolverConfig, mut opts: ResolverOpts) -> Self {
        opts.edns0 = true;
        let inner = build_tokio_resolver(config, opts)
            .expect("explicit Hickory resolver config should build");
        Self {
            inner: Arc::new(inner),
            address_family: None,
            from_system_config: false,
        }
    }

    /// Build a resolver that sends DNS queries to one exact nameserver.
    ///
    /// This keeps disposable interoperability environments independent of
    /// host resolver configuration while still exercising the production
    /// RFC 3263 NAPTR/SRV/A implementation.
    pub fn with_nameserver(nameserver: SocketAddr) -> Self {
        let mut server = NameServerConfig::udp(nameserver.ip());
        server
            .connections
            .iter_mut()
            .for_each(|connection| connection.port = nameserver.port());
        let config = ResolverConfig::from_parts(None, Vec::new(), vec![server]);
        Self::with_resolver(config, ResolverOpts::default())
    }

    /// Adopt an externally-built `TokioAsyncResolver`. Provided for the
    /// rare case a caller wants full control of hickory's config.
    pub fn from_tokio(inner: TokioResolver) -> Self {
        Self {
            inner: Arc::new(inner),
            address_family: None,
            from_system_config: false,
        }
    }

    /// Restrict host lookups to one address family.
    ///
    /// A transport bound to an IPv4 (or IPv6) address cannot reach an IPv6
    /// (or IPv4) destination, so every A/AAAA step of the RFC 3263 §4 ladder
    /// (explicit port, SRV targets, last-resort fallback) then queries only
    /// that family's record type: A for [`AddressFamily::Ipv4`], AAAA for
    /// [`AddressFamily::Ipv6`]. NAPTR/SRV ordering is unchanged; an SRV
    /// target with no record of the family is skipped like one with no
    /// address records at all. IP-literal URIs name one exact address and
    /// are returned as-is. `None` (the default) queries both record types.
    pub fn with_address_family(mut self, family: Option<AddressFamily>) -> Self {
        self.address_family = family;
        self
    }

    /// The address family host lookups are restricted to, if any.
    pub fn address_family(&self) -> Option<AddressFamily> {
        self.address_family
    }

    /// Whether a failed domain lookup falls back to the operating-system
    /// resolver (`tokio::net::lookup_host`).
    ///
    /// Only on Windows, and only for resolvers built from the system DNS
    /// configuration. Hickory queries the adapters' DNS servers directly, so
    /// name resolution that only the Windows DNS client applies (hosts file,
    /// NRPT / VPN split-DNS rules, suffix search) is otherwise missed.
    /// Resolvers built from an explicit configuration ([`with_resolver`],
    /// [`with_nameserver`], [`from_tokio`]) never fall back.
    ///
    /// [`with_resolver`]: Self::with_resolver
    /// [`with_nameserver`]: Self::with_nameserver
    /// [`from_tokio`]: Self::from_tokio
    fn system_fallback_enabled(&self) -> bool {
        cfg!(windows) && self.from_system_config
    }

    /// Apply the operating-system resolver fallback to an RFC 3263 result
    /// when `enabled` and the ladder failed with [`ResolverError::Dns`],
    /// [`ResolverError::NoCandidates`] or produced no targets. Any other
    /// result is returned unchanged.
    async fn with_system_fallback(
        &self,
        domain: &str,
        uri: &Uri,
        result: Result<Vec<ResolvedTarget>, ResolverError>,
        enabled: bool,
    ) -> Result<Vec<ResolvedTarget>, ResolverError> {
        if !enabled || !needs_system_fallback(&result) {
            return result;
        }
        let port = uri
            .port
            .filter(|port| *port > 0)
            .unwrap_or_else(|| default_port_for_scheme(uri.scheme()));
        let lookup = tokio::net::lookup_host((domain, port))
            .await
            .map(|addrs| addrs.collect::<Vec<_>>());
        system_fallback_targets(result, lookup, uri, self.address_family)
    }

    async fn lookup_ip(&self, host: &str) -> Result<Vec<(IpAddr, Option<Instant>)>, ResolverError> {
        let record_type = match self.address_family {
            None => return self.lookup_ip_any_family(host).await,
            Some(AddressFamily::Ipv4) => RecordType::A,
            Some(AddressFamily::Ipv6) => RecordType::AAAA,
        };
        match self.inner.lookup(host, record_type).await {
            Ok(lookup) => {
                let ttl_deadline = lookup_ttl_deadline(lookup.valid_until());
                Ok(lookup
                    .answers()
                    .iter()
                    .filter(|record| record.record_type() == record_type)
                    .filter_map(|record| record.data.ip_addr())
                    .map(|ip| (ip, ttl_deadline))
                    .collect())
            }
            Err(e) => {
                if is_no_records_error(&e) {
                    return Ok(Vec::new());
                }
                Err(map_resolve_err(e))
            }
        }
    }

    async fn lookup_ip_any_family(
        &self,
        host: &str,
    ) -> Result<Vec<(IpAddr, Option<Instant>)>, ResolverError> {
        match self.inner.lookup_ip(host).await {
            Ok(lookup) => {
                let ttl_deadline = lookup_ttl_deadline(lookup.valid_until());
                Ok(lookup.iter().map(|ip| (ip, ttl_deadline)).collect())
            }
            Err(e) => {
                if is_no_records_error(&e) {
                    return Ok(Vec::new());
                }
                Err(map_resolve_err(e))
            }
        }
    }

    async fn lookup_srv(&self, name: &str) -> Result<Vec<(u16, u16, u16, String)>, ResolverError> {
        match self.inner.srv_lookup(name).await {
            Ok(lookup) => Ok(lookup
                .answers()
                .iter()
                .filter_map(|record| {
                    let RData::SRV(srv) = &record.data else {
                        return None;
                    };
                    Some((
                        srv.priority,
                        srv.weight,
                        srv.port,
                        srv.target.to_utf8().trim_end_matches('.').to_string(),
                    ))
                })
                .collect()),
            Err(e) => {
                if is_no_records_error(&e) {
                    return Ok(Vec::new());
                }
                Err(map_resolve_err(e))
            }
        }
    }

    async fn lookup_naptr(&self, host: &str) -> Result<Vec<NaptrRecord>, ResolverError> {
        // hickory's high-level `naptr_lookup` only exists in some
        // builds; use the generic `lookup()` with RecordType::NAPTR so
        // this compiles against the stable 0.24 surface.
        let lookup = match self.inner.lookup(host, RecordType::NAPTR).await {
            Ok(l) => l,
            Err(e) if is_no_records_error(&e) => return Ok(Vec::new()),
            Err(e) => return Err(map_resolve_err(e)),
        };

        let mut out = Vec::new();
        for record in lookup.answers() {
            let RData::NAPTR(rdata_naptr) = &record.data else {
                continue;
            };
            let flags = std::str::from_utf8(&rdata_naptr.flags)
                .unwrap_or("")
                .to_string();
            let service = std::str::from_utf8(&rdata_naptr.services)
                .unwrap_or("")
                .to_string();
            // RFC 3263 SIP NAPTRs use empty regexp + non-empty replacement.
            let replacement = rdata_naptr.replacement.to_utf8();
            let replacement = replacement.trim_end_matches('.').to_string();
            out.push(NaptrRecord {
                order: rdata_naptr.order,
                preference: rdata_naptr.preference,
                flags,
                service,
                replacement,
            });
        }
        Ok(out)
    }

    /// Resolve a host that is known to be a domain (not an IP literal).
    /// Returns the ordered candidate list per RFC 3263.
    async fn resolve_domain(
        &self,
        host: &str,
        uri: &Uri,
    ) -> Result<Vec<ResolvedTarget>, ResolverError> {
        // (2) Explicit port → A/AAAA only, skip NAPTR/SRV. (RFC 3263 §4.2)
        if let Some(port) = uri.port.filter(|p| *p > 0) {
            let transport = select_transport_for_uri(uri);
            // sips:host:port + transport=udp is still forbidden.
            if matches!(uri.scheme(), Scheme::Sips) && matches!(transport, TransportType::Udp) {
                return Err(ResolverError::Forbidden(
                    "sips: scheme cannot use transport=udp",
                ));
            }
            let ips = self.lookup_ip(host).await?;
            return Ok(ips
                .into_iter()
                .map(|(ip, expires)| ResolvedTarget {
                    addr: SocketAddr::new(ip, port),
                    transport,
                    authority: None,
                    flow_id: None,
                    expires,
                })
                .collect());
        }

        // (3) Has ;transport= or scheme is sips: → skip NAPTR, SRV-only.
        let transport_pinned = uri.transport().is_some() || matches!(uri.scheme(), Scheme::Sips);
        let transport_from_uri = select_transport_for_uri(uri);

        if transport_pinned {
            let Some(service) = srv_service_name(host, transport_from_uri, uri.scheme()) else {
                // sips: + transport=udp → forbidden.
                return Err(ResolverError::Forbidden(
                    "sips: scheme cannot use transport=udp",
                ));
            };
            let srv_records = self.lookup_srv(&service).await?;
            if !srv_records.is_empty() {
                let candidates = self
                    .expand_srv_records(&srv_records, transport_from_uri)
                    .await?;
                if !candidates.is_empty() {
                    return Ok(candidates);
                }
            }
            // Fallback to A/AAAA on host with scheme-default port.
            return self
                .a_fallback(
                    host,
                    transport_from_uri,
                    default_port_for_scheme(uri.scheme()),
                )
                .await;
        }

        // (4) Full NAPTR ladder.
        let naptr_records = self.lookup_naptr(host).await?;
        if !naptr_records.is_empty() {
            let mut usable: Vec<(u16, u16, TransportType, String)> = naptr_records
                .into_iter()
                .filter(|n| n.flags.eq_ignore_ascii_case("s"))
                .filter_map(|n| {
                    let transport = map_naptr_service(&n.service)?;
                    Some((n.order, n.preference, transport, n.replacement))
                })
                .collect();
            usable.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));

            let mut out = Vec::new();
            for (_order, _pref, transport, replacement) in usable {
                let srv_records = self.lookup_srv(&replacement).await?;
                if !srv_records.is_empty() {
                    out.extend(self.expand_srv_records(&srv_records, transport).await?);
                }
            }
            if !out.is_empty() {
                return Ok(out);
            }
            debug!(
                host_len = host.len(),
                "RFC 3263 NAPTR returned records but no usable SRV; falling through"
            );
        }

        // (5) NAPTR-less fallback: probe the well-known SRV chain.
        for (transport, label) in fallback_srv_chain(host) {
            let srv_records = self.lookup_srv(&label).await?;
            if !srv_records.is_empty() {
                let candidates = self.expand_srv_records(&srv_records, transport).await?;
                if !candidates.is_empty() {
                    return Ok(candidates);
                }
            }
        }

        // (6) Last-resort A/AAAA.
        self.a_fallback(
            host,
            transport_from_uri,
            default_port_for_scheme(uri.scheme()),
        )
        .await
    }

    async fn a_fallback(
        &self,
        host: &str,
        transport: TransportType,
        port: u16,
    ) -> Result<Vec<ResolvedTarget>, ResolverError> {
        let ips = self.lookup_ip(host).await?;
        if ips.is_empty() {
            return Err(ResolverError::NoCandidates);
        }
        Ok(ips
            .into_iter()
            .map(|(ip, expires)| ResolvedTarget {
                addr: SocketAddr::new(ip, port),
                transport,
                authority: None,
                flow_id: None,
                expires,
            })
            .collect())
    }

    async fn expand_srv_records(
        &self,
        records: &[(u16, u16, u16, String)],
        transport: TransportType,
    ) -> Result<Vec<ResolvedTarget>, ResolverError> {
        let ordered = expand_srv_priority_group(records, fastrand::f64);
        let mut out = Vec::with_capacity(ordered.len());
        for (_prio, _weight, port, target) in ordered {
            let ips = self.lookup_ip(&target).await?;
            if ips.is_empty() {
                trace!(
                    srv_target_len = target.len(),
                    "RFC 3263 SRV target produced no A/AAAA records"
                );
                continue;
            }
            for (ip, expires) in ips {
                out.push(ResolvedTarget {
                    addr: SocketAddr::new(ip, port),
                    transport,
                    authority: None,
                    flow_id: None,
                    expires,
                });
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl Resolver for HickoryResolver {
    async fn resolve(&self, uri: &Uri) -> Result<Vec<ResolvedTarget>, ResolverError> {
        if matches!(uri.scheme(), Scheme::Sips)
            && uri.transport().is_some_and(|transport| {
                matches!(transport.to_ascii_lowercase().as_str(), "udp" | "ws")
            })
        {
            return Err(ResolverError::Forbidden(
                "sips: scheme cannot use an insecure transport",
            ));
        }
        // (1) IP literal short-circuit — no DNS.
        let transport = select_transport_for_uri(uri);
        let default_port = default_port_for_scheme(uri.scheme());

        match &uri.host {
            Host::Address(ip) => {
                // Validate sips: + transport=udp combo even for IP literals.
                if matches!(uri.scheme(), Scheme::Sips) && matches!(transport, TransportType::Udp) {
                    return Err(ResolverError::Forbidden(
                        "sips: scheme cannot use transport=udp",
                    ));
                }
                let port = uri.port.filter(|p| *p > 0).unwrap_or(default_port);
                Ok(vec![ResolvedTarget::immediate(
                    SocketAddr::new(*ip, port),
                    transport,
                )])
            }
            Host::Domain(domain) => {
                // A request URI whose host is empty, or a bare all-numeric
                // label like `sip:600`, is almost always a misaddressed
                // extension — the caller meant `sip:600@registrar`. Neither is
                // DNS-resolvable; fail early with a routing hint instead of a
                // cryptic NAPTR/SRV/A ladder error. (All-numeric single labels
                // are not valid hostnames, so this won't reject real domains
                // like `sip:pbx` or `sip:host.example`.)
                if domain.is_empty() {
                    return Err(ResolverError::InvalidHost(
                        "request URI has no host".to_string(),
                    ));
                }
                if domain.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(ResolverError::InvalidHost(
                        "request URI host is an unroutable numeric label; address the extension to a registrar"
                            .to_string(),
                    ));
                }
                let authority = crate::transport::TransportAuthority::dns(domain.clone())
                    .map_err(|_| ResolverError::NoCandidates)?;
                let result = self.resolve_domain(domain, uri).await;
                let mut targets = self
                    .with_system_fallback(domain, uri, result, self.system_fallback_enabled())
                    .await?;
                for target in &mut targets {
                    target.authority = Some(authority.clone());
                }
                Ok(targets)
            }
        }
    }
}

/// Internal NAPTR record shape — translated from hickory's RData.
struct NaptrRecord {
    order: u16,
    preference: u16,
    flags: String,
    service: String,
    replacement: String,
}

fn lookup_ttl_deadline(valid_until: Instant) -> Option<Instant> {
    let now = Instant::now();
    if valid_until <= now {
        return None;
    }
    // Hickory occasionally surfaces effectively-infinite deadlines for
    // static / synthesised records. Anything beyond 30 days is treated
    // as "no useful TTL".
    if valid_until - now > Duration::from_secs(60 * 60 * 24 * 30) {
        return None;
    }
    Some(valid_until)
}

fn build_tokio_resolver(
    config: ResolverConfig,
    opts: ResolverOpts,
) -> Result<TokioResolver, ResolverError> {
    let mut builder = TokioResolver::builder_with_config(config, TokioRuntimeProvider::default());
    *builder.options_mut() = opts;
    builder
        .build()
        .map_err(|_| ResolverError::Dns("resolver configuration rejected".into()))
}

fn map_resolve_err(e: NetError) -> ResolverError {
    let error_class = net_error_class(&e);
    warn!(error_class, "hickory resolve failed");
    ResolverError::Dns(error_class.to_string())
}

fn net_error_class(error: &NetError) -> &'static str {
    match error {
        NetError::Busy => "busy",
        NetError::Timeout => "timeout",
        NetError::NoConnections => "no-connections",
        NetError::Dns(DnsError::ResponseCode(_)) => "dns-response",
        NetError::Dns(DnsError::NoRecordsFound(_)) => "no-records",
        NetError::Dns(_) => "dns",
        NetError::Io(_) => "io",
        NetError::Proto(_) => "protocol",
        NetError::ParseInt(_) => "invalid-number",
        _ => "resolver",
    }
}

fn is_no_records_error(e: &NetError) -> bool {
    matches!(e, NetError::Dns(DnsError::NoRecordsFound(_)))
}

/// Whether an RFC 3263 result should be retried through the
/// operating-system resolver: a DNS failure, an empty ladder, or no targets.
fn needs_system_fallback(result: &Result<Vec<ResolvedTarget>, ResolverError>) -> bool {
    match result {
        Ok(targets) => targets.is_empty(),
        Err(ResolverError::Dns(_) | ResolverError::NoCandidates) => true,
        Err(ResolverError::Forbidden(_) | ResolverError::InvalidHost(_)) => false,
    }
}

/// Build targets from an operating-system lookup of `(domain, port)`.
///
/// Each address keeps the port it was looked up with (the URI port or the
/// scheme default) and the transport [`select_transport_for_uri`] picks for
/// `uri`; addresses outside `address_family` are dropped. When the lookup
/// fails or leaves nothing, the original RFC 3263 result is returned (an
/// empty target list becomes [`ResolverError::NoCandidates`]).
fn system_fallback_targets(
    original: Result<Vec<ResolvedTarget>, ResolverError>,
    lookup: std::io::Result<Vec<SocketAddr>>,
    uri: &Uri,
    address_family: Option<AddressFamily>,
) -> Result<Vec<ResolvedTarget>, ResolverError> {
    let transport = select_transport_for_uri(uri);
    let mut targets: Vec<ResolvedTarget> = Vec::new();
    if let Ok(addrs) = lookup {
        for addr in addrs {
            if address_family.is_some_and(|family| !family.contains(addr.ip())) {
                continue;
            }
            if targets.iter().any(|target| target.addr == addr) {
                continue;
            }
            targets.push(ResolvedTarget::immediate(addr, transport));
        }
    }
    if !targets.is_empty() {
        debug!(
            candidates = targets.len(),
            "RFC 3263 lookup failed; using the operating-system resolver"
        );
        return Ok(targets);
    }
    match original {
        Ok(original) if original.is_empty() => Err(ResolverError::NoCandidates),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    //! Tests that exercise the parts of `HickoryResolver` that don't
    //! require a DNS server — IP-literal short-circuits and the
    //! `sips:` / `transport=udp` rejection. Full NAPTR/SRV/A coverage
    //! against a live hickory client lives in
    //! `crates/sip/rvoip-sip-transport/tests/resolver_hickory_e2e.rs`.

    use super::*;
    use hickory_resolver::config::{NameServerConfig, ResolverConfig};
    use hickory_resolver::net::NetError;
    use std::str::FromStr;

    fn empty_resolver() -> HickoryResolver {
        // Configure a resolver pointed at a port that nothing answers on.
        // We never actually issue DNS queries against it for the
        // IP-literal / forbidden tests — the short-circuit paths return
        // before hitting hickory.
        let ns = vec![NameServerConfig::udp("127.0.0.1".parse().unwrap())];
        let config = ResolverConfig::from_parts(None, vec![], ns);
        HickoryResolver::with_resolver(config, ResolverOpts::default())
    }

    #[test]
    fn exact_nameserver_constructor_is_available_for_interop() {
        let resolver = HickoryResolver::with_nameserver("127.0.0.1:25353".parse().unwrap());
        assert_eq!(format!("{resolver:?}"), "HickoryResolver { .. }");
    }

    #[test]
    fn resolver_errors_and_source_do_not_reflect_queries_or_targets() {
        const SECRET_QUERY: &str = "_sip._udp.secret-query.example";
        let error = map_resolve_err(NetError::Msg(SECRET_QUERY.to_string()));
        let rendered = format!("{error:?} {error}");
        assert!(!rendered.contains(SECRET_QUERY));
        assert!(rendered.contains("resolver"));

        let source = include_str!("hickory.rs");
        for fragments in [
            ["NAPTR for ", "{}"],
            ["SRV target ", "{}"],
            ["hickory resolve error", ": {}"],
            ["`{domain}", "`"],
            ["sip:{domain}", "@"],
        ] {
            let forbidden = fragments.concat();
            assert!(
                !source.contains(&forbidden),
                "forbidden resolver diagnostic: {forbidden}"
            );
        }
    }

    #[tokio::test]
    async fn ip_literal_sip_default_port() {
        let resolver = empty_resolver();
        let uri = Uri::from_str("sip:1.2.3.4").unwrap();
        let candidates = resolver.resolve(&uri).await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].addr.to_string(), "1.2.3.4:5060");
        assert_eq!(candidates[0].transport, TransportType::Udp);
        assert!(candidates[0].expires.is_none());
    }

    #[tokio::test]
    async fn ip_literal_sips_default_port() {
        let resolver = empty_resolver();
        let uri = Uri::from_str("sips:1.2.3.4").unwrap();
        let candidates = resolver.resolve(&uri).await.unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].addr.to_string(), "1.2.3.4:5061");
        assert_eq!(candidates[0].transport, TransportType::Tls);
    }

    #[tokio::test]
    async fn ip_literal_explicit_port_wins() {
        let resolver = empty_resolver();
        let uri = Uri::from_str("sip:1.2.3.4:12345").unwrap();
        let candidates = resolver.resolve(&uri).await.unwrap();
        assert_eq!(candidates[0].addr.to_string(), "1.2.3.4:12345");
    }

    #[tokio::test]
    async fn ip_literal_transport_param_wins() {
        let resolver = empty_resolver();
        let uri = Uri::from_str("sip:1.2.3.4;transport=tcp").unwrap();
        let candidates = resolver.resolve(&uri).await.unwrap();
        assert_eq!(candidates[0].transport, TransportType::Tcp);
    }

    #[tokio::test]
    async fn sips_with_transport_udp_is_forbidden_for_ip_literal() {
        let resolver = empty_resolver();
        // The syntax classifier remains fail-secure and returns TLS, while
        // the resolver rejects the explicitly insecure hint rather than
        // silently rewriting caller intent.
        let uri = Uri::from_str("sips:1.2.3.4;transport=udp").unwrap();
        let err = resolver.resolve(&uri).await.unwrap_err();
        assert!(matches!(err, ResolverError::Forbidden(_)));
    }

    #[tokio::test]
    async fn bare_extension_host_is_invalid() {
        // A URI with host `600` is a misaddressed extension, not a routable
        // host. `sip:600` does not parse (a toplabel starts with ALPHA, RFC
        // 3261 §25.1), but a URI built in code can carry it. The all-numeric
        // check returns InvalidHost *before* any DNS query (so this passes
        // against the dead-port resolver), turning a cryptic NAPTR/SRV/A
        // failure into a clear routing error.
        assert!(Uri::from_str("sip:600").is_err());
        let resolver = empty_resolver();
        let uri = Uri::new(Scheme::Sip, Host::domain("600"));
        let err = resolver.resolve(&uri).await.unwrap_err();
        assert!(matches!(err, ResolverError::InvalidHost(_)));
    }

    // ── Operating-system resolver fallback (Windows) ───────────────────────

    fn dns_failure() -> Result<Vec<ResolvedTarget>, ResolverError> {
        Err(ResolverError::Dns("timeout".to_string()))
    }

    #[test]
    fn system_fallback_keeps_uri_port_and_secure_transport() {
        let uri = Uri::from_str("sips:localhost:5071").unwrap();
        let lookup = Ok(vec![
            "127.0.0.1:5071".parse().unwrap(),
            "[::1]:5071".parse().unwrap(),
            "127.0.0.1:5071".parse().unwrap(),
        ]);
        let targets = system_fallback_targets(dns_failure(), lookup, &uri, None).unwrap();
        let addrs: Vec<String> = targets.iter().map(|t| t.addr.to_string()).collect();
        assert_eq!(addrs, ["127.0.0.1:5071", "[::1]:5071"]);
        assert!(targets.iter().all(|t| t.transport == TransportType::Tls));
        assert!(targets.iter().all(|t| t.expires.is_none()));
    }

    #[test]
    fn system_fallback_respects_address_family() {
        let uri = Uri::from_str("sips:localhost:5071").unwrap();
        let lookup = || {
            Ok(vec![
                "127.0.0.1:5071".parse().unwrap(),
                "[::1]:5071".parse().unwrap(),
            ])
        };
        let v4 = system_fallback_targets(
            dns_failure(),
            lookup(),
            &uri,
            Some(AddressFamily::Ipv4),
        )
        .unwrap();
        assert_eq!(v4.len(), 1);
        assert_eq!(v4[0].addr.to_string(), "127.0.0.1:5071");

        let v6 = system_fallback_targets(
            dns_failure(),
            lookup(),
            &uri,
            Some(AddressFamily::Ipv6),
        )
        .unwrap();
        assert_eq!(v6.len(), 1);
        assert_eq!(v6[0].addr.to_string(), "[::1]:5071");
    }

    #[test]
    fn system_fallback_without_addresses_returns_original_result() {
        let uri = Uri::from_str("sip:pbx.example").unwrap();
        let failed = system_fallback_targets(
            dns_failure(),
            Err(std::io::Error::other("lookup failed")),
            &uri,
            None,
        );
        assert!(matches!(failed, Err(ResolverError::Dns(_))));

        let empty = system_fallback_targets(Ok(Vec::new()), Ok(Vec::new()), &uri, None);
        assert!(matches!(empty, Err(ResolverError::NoCandidates)));

        // Only addresses of another family: nothing usable either.
        let wrong_family = system_fallback_targets(
            Err(ResolverError::NoCandidates),
            Ok(vec!["[::1]:5060".parse().unwrap()]),
            &uri,
            Some(AddressFamily::Ipv4),
        );
        assert!(matches!(wrong_family, Err(ResolverError::NoCandidates)));
    }

    #[test]
    fn system_fallback_only_for_lookup_failures() {
        assert!(needs_system_fallback(&dns_failure()));
        assert!(needs_system_fallback(&Err(ResolverError::NoCandidates)));
        assert!(needs_system_fallback(&Ok(Vec::new())));
        assert!(!needs_system_fallback(&Err(ResolverError::Forbidden(
            "sips: scheme cannot use transport=udp"
        ))));
        assert!(!needs_system_fallback(&Err(ResolverError::InvalidHost(
            "request URI has no host".to_string()
        ))));
        let found = vec![ResolvedTarget::immediate(
            "192.0.2.1:5060".parse().unwrap(),
            TransportType::Udp,
        )];
        assert!(!needs_system_fallback(&Ok(found)));
    }

    #[tokio::test]
    async fn system_fallback_uses_os_resolver_with_uri_port_and_transport() {
        let resolver = empty_resolver();
        let uri = Uri::from_str("sips:localhost:5071").unwrap();
        let targets = resolver
            .with_system_fallback("localhost", &uri, dns_failure(), true)
            .await
            .expect("the OS resolver resolves localhost");
        assert!(!targets.is_empty());
        for target in &targets {
            assert!(target.addr.ip().is_loopback(), "{}", target.addr);
            assert_eq!(target.addr.port(), 5071);
            assert_eq!(target.transport, TransportType::Tls);
        }

        // Scheme default port when the URI has none.
        let uri = Uri::from_str("sips:localhost").unwrap();
        let targets = resolver
            .with_system_fallback("localhost", &uri, Err(ResolverError::NoCandidates), true)
            .await
            .expect("the OS resolver resolves localhost");
        assert!(targets.iter().all(|t| t.addr.port() == 5061));
    }

    #[tokio::test]
    async fn system_fallback_disabled_returns_original_result() {
        let resolver = empty_resolver();
        let uri = Uri::from_str("sips:localhost:5071").unwrap();
        let result = resolver
            .with_system_fallback("localhost", &uri, dns_failure(), false)
            .await;
        assert!(matches!(result, Err(ResolverError::Dns(_))));
    }

    #[tokio::test]
    async fn system_fallback_enabled_only_for_system_config_on_windows() {
        assert!(!empty_resolver().system_fallback_enabled());
        assert!(!HickoryResolver::with_nameserver("127.0.0.1:25353".parse().unwrap())
            .system_fallback_enabled());
        let system = HickoryResolver::new_system_resilient(Duration::from_secs(2)).await;
        assert_eq!(system.system_fallback_enabled(), cfg!(windows));
    }
}
