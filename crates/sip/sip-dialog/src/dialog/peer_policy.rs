//! Which addresses may take part in a dialog.
//!
//! The peer names the address for later requests itself, in `Contact` and
//! `Record-Route` (RFC 3261 section 12). A stack that follows it anywhere can
//! be pointed at machines that the operator never meant to reach. With a
//! [`DialogPeerPolicy`] a dialog talks only to the address that answered the
//! dial and to the networks that the operator listed.

use super::media_peers::is_own;
use rvoip_sip_core::types::{uri::Scheme, uri::Uri, Param};
use rvoip_sip_transport::{resolver::ResolvedTarget, transport::TransportType};
use serde::{Deserialize, Serialize};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    str::FromStr,
};

/// One network, such as `203.0.113.0/24` or a single address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PeerNetwork {
    address: IpAddr,
    prefix: u8,
}

/// The text is no network, or names nearly the whole Internet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("expected a network such as 203.0.113.0/24, at least /8 for IPv4 or /16 for IPv6")]
pub struct InvalidPeerNetwork;

impl FromStr for PeerNetwork {
    type Err = InvalidPeerNetwork;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => {
                if prefix.is_empty() || !prefix.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(InvalidPeerNetwork);
                }
                let prefix: u8 = prefix.parse().map_err(|_| InvalidPeerNetwork)?;
                (address, Some(prefix))
            }
            None => (text, None),
        };
        let address: IpAddr = address.parse().map_err(|_| InvalidPeerNetwork)?;
        if address != address.to_canonical() {
            return Err(InvalidPeerNetwork);
        }
        let (narrowest, widest) = if address.is_ipv4() {
            (32, 8)
        } else {
            (128, 16)
        };
        let prefix = prefix.unwrap_or(narrowest);
        if !(widest..=narrowest).contains(&prefix) {
            return Err(InvalidPeerNetwork);
        }
        Ok(Self { address, prefix })
    }
}

impl TryFrom<String> for PeerNetwork {
    type Error = InvalidPeerNetwork;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<PeerNetwork> for String {
    fn from(network: PeerNetwork) -> Self {
        format!("{}/{}", network.address, network.prefix)
    }
}

impl PeerNetwork {
    /// Whether this network covers `address`. A public range that happens to
    /// surround a private one, such as `172.0.0.0/8`, doesn't cover the
    /// private part: whoever wants that part has to name it.
    fn covers(&self, address: IpAddr) -> bool {
        self.contains(address)
            && (!is_internal(address) || self.edges().into_iter().all(is_internal))
    }

    fn edges(&self) -> [IpAddr; 2] {
        match self.address {
            IpAddr::V4(address) => {
                let host = u32::MAX.checked_shr(self.prefix.into()).unwrap_or(0);
                let address = u32::from(address);
                [address & !host, address | host].map(|edge| IpAddr::V4(edge.into()))
            }
            IpAddr::V6(address) => {
                let host = u128::MAX.checked_shr(self.prefix.into()).unwrap_or(0);
                let address = u128::from(address);
                [address & !host, address | host].map(|edge| IpAddr::V6(edge.into()))
            }
        }
    }

    fn contains(&self, address: IpAddr) -> bool {
        match (self.address, address) {
            (IpAddr::V4(own), IpAddr::V4(other)) => {
                (u32::from(own) ^ u32::from(other)).leading_zeros() >= u32::from(self.prefix)
            }
            (IpAddr::V6(own), IpAddr::V6(other)) => {
                (u128::from(own) ^ u128::from(other)).leading_zeros() >= u32::from(self.prefix)
            }
            _ => false,
        }
    }
}

/// The addresses a dialog may use beside the one that answered the dial.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogPeerPolicy {
    networks: Vec<PeerNetwork>,
}

impl DialogPeerPolicy {
    /// Allow these networks. With none, only the dialled address counts.
    pub fn new(networks: Vec<PeerNetwork>) -> Self {
        Self { networks }
    }

    /// Whether the operator listed any network.
    pub fn names_networks(&self) -> bool {
        !self.networks.is_empty()
    }

    /// Whether `address` may take part in a dialog whose INVITE went to, or
    /// came from, `answered`. The port may differ.
    pub fn allows(&self, answered: Option<IpAddr>, address: IpAddr) -> bool {
        let address = address.to_canonical();
        if never_a_peer(address) {
            return false;
        }
        answered.is_some_and(|answered| answered.to_canonical() == address)
            || self.networks.iter().any(|network| network.covers(address))
    }

    /// Whether a new call may come from `source`. With listed networks only
    /// they count. Without, every machine of the Internet may call, but not an
    /// internal one: the source of a UDP packet can be forged, and our
    /// answers, later requests and audio would go to a machine inside.
    pub fn admits_caller(&self, source: IpAddr) -> bool {
        let source = source.to_canonical();
        self.allows(None, source)
            || !(self.names_networks() || never_a_peer(source) || is_internal(source))
    }
}

/// Addresses that are no single machine.
pub(super) fn never_a_peer(address: IpAddr) -> bool {
    address.is_unspecified() || address.is_multicast() || address == IpAddr::V4(Ipv4Addr::BROADCAST)
}

/// Loopback, link-local, private and shared addresses: machines that are
/// reachable only from inside.
pub(super) fn is_internal(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [first, second, third, _] = address.octets();
            first == 0
                || address.is_loopback()
                || address.is_private()
                || address.is_link_local()
                || (first == 100 && second & 0xc0 == 64)
                // Protocol assignments, benchmarking and the reserved space:
                // no carrier is there, but a machine inside may be.
                || (first, second, third) == (192, 0, 0)
                || (first == 198 && second & 0xfe == 18)
                || (first >= 240 && !address.is_broadcast())
        }
        IpAddr::V6(address) => {
            let [first, second, third, ..] = address.segments();
            address.is_loopback()
                // Unique local, link-local and the old site-local addresses.
                || first & 0xfe00 == 0xfc00
                || first & 0xffc0 == 0xfe80
                || first & 0xffc0 == 0xfec0
                // The NAT64 prefix for use inside one network (RFC 8215).
                || (first, second, third) == (0x64, 0xff9b, 1)
                || carried_ipv4(address).is_some_and(|inner| is_internal(inner.into()))
        }
    }
}

/// The IPv4 address that an IPv6 address carries to a translator or tunnel:
/// NAT64 (RFC 6052), 6to4 (RFC 3056) and the old IPv4-compatible form. The
/// packet ends at that IPv4 machine, so it is judged like one.
fn carried_ipv4(address: Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = address.segments();
    let last = || Ipv4Addr::from((u32::from(segments[6]) << 16) | u32::from(segments[7]));
    match segments {
        [0x64, 0xff9b, 0, 0, 0, 0, _, _] => Some(last()),
        [0x2002, high, low, ..] => Some(Ipv4Addr::from((u32::from(high) << 16) | u32::from(low))),
        [0, 0, 0, 0, 0, 0, _, _] => Some(last()),
        _ => None,
    }
}

/// Whether `address` is one of our own listeners. A listener on a wildcard
/// address owns its port on every address of this machine.
pub(crate) fn is_own_listener(listeners: &[SocketAddr], address: SocketAddr) -> bool {
    listeners.iter().any(|listener| {
        let own = listener.ip().to_canonical();
        listener.port() == address.port()
            && (own == address.ip().to_canonical()
                || (own.is_unspecified() && is_own(address.ip())))
    })
}

/// Why a dialog doesn't use an address that its peer named.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PeerRefusal {
    /// The address belongs neither to the dial nor to a listed network.
    #[error("address refused")]
    Address(Option<IpAddr>),
    /// The URI changes the request, or would leave the protected transport.
    #[error("address refused")]
    Uri,
}

/// What one dialog knows about its peer's addresses.
#[derive(Clone, Debug)]
pub(crate) struct DialogPeer {
    pub(crate) policy: DialogPeerPolicy,
    /// Where the answered INVITE went, or where the accepted one came from.
    pub(crate) answered: Option<IpAddr>,
    /// The checked next hop. A name is looked up once, so that its address
    /// can't change between the check and a later request.
    pub(crate) next_hop: Option<(Uri, ResolvedTarget)>,
}

impl DialogPeer {
    pub(crate) fn new(policy: DialogPeerPolicy) -> Self {
        Self {
            policy,
            answered: None,
            next_hop: None,
        }
    }
}

/// Check the parts of a next hop that need no lookup.
pub(crate) fn check_uri(uri: &Uri, secure: bool) -> Result<(), PeerRefusal> {
    let changes_the_request = !uri.headers.is_empty()
        || uri.parameters.iter().any(|parameter| match parameter {
            Param::Method(_) => true,
            Param::Other(name, _) => name.eq_ignore_ascii_case("method"),
            _ => false,
        });
    if changes_the_request || (secure && !matches!(uri.scheme, Scheme::Sips)) {
        return Err(PeerRefusal::Uri);
    }
    Ok(())
}

/// The first candidate that the policy allows.
pub(crate) fn select(
    policy: &DialogPeerPolicy,
    answered: Option<IpAddr>,
    listeners: &[SocketAddr],
    secure: bool,
    candidates: Vec<ResolvedTarget>,
) -> Result<ResolvedTarget, PeerRefusal> {
    let refused = candidates.first().map(|candidate| candidate.addr.ip());
    candidates
        .into_iter()
        .find(|candidate| {
            policy.allows(answered, candidate.addr.ip())
                && !is_own_listener(listeners, candidate.addr)
                && (!secure
                    || matches!(candidate.transport, TransportType::Tls | TransportType::Wss))
        })
        .ok_or(PeerRefusal::Address(refused))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(networks: &[&str]) -> DialogPeerPolicy {
        DialogPeerPolicy::new(networks.iter().map(|text| text.parse().unwrap()).collect())
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn only_the_answered_address_counts_without_networks() {
        let policy = policy(&[]);
        let answered = Some(ip("203.0.113.7"));
        assert!(policy.allows(answered, ip("203.0.113.7")));
        assert!(policy.allows(answered, ip("::ffff:203.0.113.7")));
        assert!(!policy.allows(answered, ip("203.0.113.8")));
        assert!(!policy.allows(None, ip("203.0.113.7")));
    }

    #[test]
    fn an_address_that_leads_to_an_internal_ipv4_machine_is_internal() {
        for inside in [
            "64:ff9b::10.0.0.5",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::1",
            "2002:a00:5::1",
            "2002:c0a8:101::",
            "::10.0.0.5",
            "fec0::1",
            "feff::1",
        ] {
            assert!(is_internal(ip(inside)), "{inside}");
        }
        for outside in ["64:ff9b::203.0.113.7", "2002:cb00:7107::1", "2001:db8::1"] {
            assert!(!is_internal(ip(outside)), "{outside}");
        }
        // The prefix of a translator doesn't open the internal machines behind it.
        let translator = policy(&["64:ff9b::/96"]);
        assert!(translator.allows(None, ip("64:ff9b::203.0.113.7")));
        assert!(!translator.allows(None, ip("64:ff9b::10.0.0.5")));
    }

    #[test]
    fn ranges_that_no_carrier_uses_are_internal() {
        for inside in [
            "198.18.0.1",
            "198.19.255.254",
            "192.0.0.8",
            "240.0.0.1",
            "254.1.2.3",
        ] {
            assert!(is_internal(ip(inside)), "{inside}");
        }
        for outside in ["198.17.255.255", "198.20.0.0", "192.0.1.1", "239.1.1.1"] {
            assert!(!is_internal(ip(outside)), "{outside}");
        }
    }

    #[test]
    fn a_caller_from_inside_needs_a_listing() {
        let open = policy(&[]);
        assert!(open.admits_caller(ip("203.0.113.7")));
        for inside in [
            "10.0.0.5",
            "127.0.0.1",
            "::ffff:192.168.1.1",
            "fe80::1",
            "0.0.0.0",
        ] {
            assert!(!open.admits_caller(ip(inside)), "{inside}");
        }
        let listed = policy(&["10.0.0.0/24"]);
        assert!(listed.admits_caller(ip("10.0.0.5")));
        assert!(!listed.admits_caller(ip("203.0.113.7")));
    }

    #[test]
    fn a_listed_network_counts_and_nothing_beside_it() {
        let policy = policy(&["203.0.113.0/25", "2001:db8:1::/48", "10.1.0.0/16"]);
        for good in [
            "203.0.113.127",
            "2001:db8:1:2::3",
            "10.1.2.3",
            "::ffff:10.1.2.3",
        ] {
            assert!(policy.allows(None, ip(good)), "{good}");
        }
        for bad in ["203.0.113.128", "2001:db8:2::1", "10.2.0.1", "127.0.0.1"] {
            assert!(!policy.allows(None, ip(bad)), "{bad}");
        }
    }

    #[test]
    fn a_public_range_does_not_open_the_private_part_inside_it() {
        let policy = policy(&["172.0.0.0/8", "100.0.0.0/8", "169.0.0.0/8"]);
        assert!(policy.allows(None, ip("172.99.0.1")));
        for bad in ["172.16.0.1", "100.64.0.1", "169.254.169.254"] {
            assert!(!policy.allows(None, ip(bad)), "{bad}");
        }
    }

    #[test]
    fn group_and_empty_addresses_never_count() {
        let policy = policy(&["224.0.0.0/8", "255.0.0.0/8", "ff02::/16"]);
        for bad in ["224.0.0.1", "255.255.255.255", "ff02::1", "0.0.0.0", "::"] {
            assert!(!policy.allows(Some(ip(bad)), ip(bad)), "{bad}");
        }
    }

    #[test]
    fn a_range_that_names_everything_is_no_network() {
        for bad in [
            "0.0.0.0/0",
            "0.0.0.0/7",
            "::/0",
            "::/15",
            "10.0.0.0/33",
            "10.0.0.0/",
            "10.0.0.0/+8",
            "carrier.example",
            "",
        ] {
            assert!(bad.parse::<PeerNetwork>().is_err(), "{bad}");
        }
        assert_eq!(
            String::from("192.0.2.1".parse::<PeerNetwork>().unwrap()),
            "192.0.2.1/32"
        );
    }

    #[test]
    fn our_own_listener_is_no_peer() {
        let own = ["127.0.0.1:5060".parse().unwrap()];
        assert!(is_own_listener(&own, "127.0.0.1:5060".parse().unwrap()));
        assert!(!is_own_listener(&own, "127.0.0.1:5061".parse().unwrap()));
        let every = ["0.0.0.0:5060".parse().unwrap()];
        assert!(is_own_listener(&every, "127.0.0.1:5060".parse().unwrap()));
        assert!(!is_own_listener(&every, "192.0.2.1:5060".parse().unwrap()));
    }

    #[test]
    fn a_uri_that_changes_the_request_or_drops_protection_is_refused() {
        for bad in ["sip:a@192.0.2.1?Subject=x", "sip:a@192.0.2.1;method=INVITE"] {
            assert!(check_uri(&bad.parse().unwrap(), false).is_err(), "{bad}");
        }
        assert!(check_uri(&"sip:a@192.0.2.1".parse().unwrap(), true).is_err());
        assert!(check_uri(&"sips:a@192.0.2.1".parse().unwrap(), true).is_ok());
        assert!(check_uri(&"sip:a@192.0.2.1:5070;lr".parse().unwrap(), false).is_ok());
    }
}
