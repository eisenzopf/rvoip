//! Which media addresses of an SDP a dialog may use.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::str::FromStr;

use rvoip_sip_core::types::sdp::{ParsedAttribute, SdpSession};

use super::peer_policy::{is_internal, never_a_peer, DialogPeerPolicy};

impl DialogPeerPolicy {
    /// Whether media may go to `address`. A public machine needs no listing,
    /// because carriers often use other machines for media than for signalling.
    /// An internal one counts only if the dialog may talk to it anyway. An
    /// unspecified address asks for silence (RFC 3264 section 8.4).
    pub fn allows_media(&self, answered: Option<IpAddr>, address: IpAddr) -> bool {
        let address = address.to_canonical();
        address.is_unspecified()
            || self.allows(answered, address)
            || !(never_a_peer(address) || is_internal(address) || is_own(address))
    }
}

/// Whether `address` belongs to this machine. The kernel tells by its routes:
/// towards one of its own addresses it sends from that very address. Nothing
/// is sent for the question. Binding a socket to the address is no proof,
/// because a host may allow that for every address
/// (`net.ipv4.ip_nonlocal_bind`).
pub(crate) fn is_own(address: IpAddr) -> bool {
    let address = address.to_canonical();
    // The whole loopback network is this machine, whatever it sends from.
    if address.is_loopback() {
        return true;
    }
    let any: IpAddr = match address {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    UdpSocket::bind(SocketAddr::new(any, 0))
        .and_then(|socket| {
            socket.connect(SocketAddr::new(address, 9))?;
            socket.local_addr()
        })
        .is_ok_and(|local| local.ip().to_canonical() == address)
}

/// Why the SDP of a peer is not used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaRefusal {
    /// It names a machine that the policy refuses.
    Address(IpAddr),
    /// It can't be read as an SDP, so nobody knows what it names.
    Unreadable,
}

/// Why the policy refuses `sdp`, if it does. One that can't be read is
/// refused: a reader that is less strict might still find an address.
pub(crate) fn refused_media(
    policy: &DialogPeerPolicy,
    answered: Option<IpAddr>,
    sdp: &[u8],
) -> Option<MediaRefusal> {
    let Ok(text) = std::str::from_utf8(sdp) else {
        return Some(MediaRefusal::Unreadable);
    };
    let Ok(session) = SdpSession::from_str(text) else {
        return Some(MediaRefusal::Unreadable);
    };
    let mut named = parsed_addresses(&session);
    named.extend(plain_addresses(text));
    named
        .into_iter()
        .find(|address| !policy.allows_media(answered, *address))
        .map(MediaRefusal::Address)
}

/// ICE candidates don't count: they name host addresses as a matter of course,
/// and only an agent with ICE turned on sends anything there.
fn parsed_addresses(session: &SdpSession) -> Vec<IpAddr> {
    let connections = session.connection_info.iter().chain(
        session
            .media_descriptions
            .iter()
            .filter_map(|media| media.connection_info.as_ref()),
    );
    let mut named: Vec<&str> = connections
        .map(|connection| connection.connection_address.as_str())
        .collect();
    for attribute in session.generic_attributes.iter().chain(
        session
            .media_descriptions
            .iter()
            .flat_map(|media| &media.generic_attributes),
    ) {
        if let ParsedAttribute::Rtcp(rtcp) = attribute {
            named.extend(rtcp.connection_address.as_deref());
        }
    }
    named.into_iter().filter_map(parse).collect()
}

/// The addresses in every `c=` and `a=rtcp:` line, read line by line as a
/// simple reader would, wherever the line stands.
fn plain_addresses(text: &str) -> Vec<IpAddr> {
    text.split(['\r', '\n'])
        .map(str::trim)
        .filter(|line| {
            let line = line.to_ascii_lowercase();
            line.starts_with("c=") || line.starts_with("a=rtcp:")
        })
        .filter_map(|line| line.split_ascii_whitespace().last())
        .filter_map(parse)
        .collect()
}

/// A name instead of an address is refused later, by the media negotiation.
fn parse(address: &str) -> Option<IpAddr> {
    let address = address.split('/').next()?;
    address.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIALLED: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));

    fn sdp(session: &str, media: &str) -> Vec<u8> {
        format!(
            "v=0\r\no=- 1 1 IN IP4 192.0.2.1\r\ns=-\r\nc=IN {session}\r\nt=0 0\r\n\
             m=audio 40000 RTP/AVP 0\r\n{media}"
        )
        .into_bytes()
    }

    fn refused(networks: &[&str], body: &[u8]) -> Option<String> {
        let networks = networks.iter().map(|text| text.parse().unwrap()).collect();
        refused_media(&DialogPeerPolicy::new(networks), Some(DIALLED), body).map(|refusal| {
            match refusal {
                MediaRefusal::Address(address) => address.to_string(),
                MediaRefusal::Unreadable => "unreadable".into(),
            }
        })
    }

    #[test]
    fn a_public_machine_needs_no_listing_and_an_internal_one_does() {
        assert_eq!(refused(&[], &sdp("IP4 198.51.100.9", "")), None);
        for internal in ["10.0.0.5", "127.0.0.1", "169.254.169.254", "100.64.0.1"] {
            let body = sdp(&format!("IP4 {internal}"), "");
            assert_eq!(refused(&[], &body).as_deref(), Some(internal));
        }
        let body = sdp("IP4 10.0.0.5", "");
        assert_eq!(refused(&["10.0.0.0/24"], &body), None);
        // A phone system that was dialled at its internal address.
        let dialled = Some("10.0.0.5".parse().unwrap());
        let policy = DialogPeerPolicy::default();
        assert_eq!(refused_media(&policy, dialled, &body), None);
    }

    #[test]
    fn every_place_for_an_address_counts() {
        for media in ["c=IN IP4 10.0.0.5\r\n", "a=rtcp:40001 IN IP4 10.0.0.5\r\n"] {
            let body = sdp("IP4 198.51.100.9", media);
            assert_eq!(refused(&[], &body).as_deref(), Some("10.0.0.5"), "{media}");
        }
        for group in ["IP4 224.2.1.1/127", "IP4 255.255.255.255", "IP6 ::1"] {
            assert!(refused(&[], &sdp(group, "")).is_some(), "{group}");
        }
        assert!(refused(&[], &sdp("IP6 ::ffff:10.0.0.5", "")).is_some());
    }

    /// The address that this machine sends from towards the Internet, if it
    /// has a route there.
    fn outward_address() -> Option<IpAddr> {
        let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("198.51.100.9:9").ok()?;
        Some(socket.local_addr().ok()?.ip())
    }

    #[test]
    fn own_addresses_are_told_from_others_without_binding() {
        for own in ["127.0.0.1", "127.0.0.2", "::1", "::ffff:127.0.0.1"] {
            assert!(is_own(own.parse().unwrap()), "{own}");
        }
        for other in ["198.51.100.9", "0.0.0.0", "224.0.0.1", "255.255.255.255"] {
            assert!(!is_own(other.parse().unwrap()), "{other}");
        }
        if let Some(own) = outward_address().filter(|own| !own.is_unspecified()) {
            assert!(is_own(own), "{own}");
            if let IpAddr::V4(own) = own {
                // Its neighbour is another machine, although a host that lets
                // sockets bind anywhere would bind there too.
                let neighbour = Ipv4Addr::from(u32::from(own) ^ 1);
                assert!(!is_own(neighbour.into()), "{neighbour}");
            }
        }
    }

    #[test]
    fn silence_and_candidates_name_no_machine() {
        let host = "a=candidate:1 1 UDP 2130706431 10.0.0.5 40000 typ host\r\n";
        assert_eq!(refused(&[], &sdp("IP4 198.51.100.9", host)), None);
        assert_eq!(refused(&[], &sdp("IP4 0.0.0.0", "")), None);
    }

    #[test]
    fn a_body_that_cannot_be_read_is_refused() {
        for body in [
            &b"Signal=5\r\n"[..],
            b"\xff\xfe",
            // A wrong byte must not hide an address.
            b"v=0\r\no=- 1 1 IN IP4 192.0.2.1\r\ns=\xff\r\nc=IN IP4 10.0.0.5\r\nt=0 0\r\n",
            b"c=IN IP4 198.51.100.9\r\n",
        ] {
            assert_eq!(refused(&[], body).as_deref(), Some("unreadable"));
        }
    }

    /// Lines that a strict reader skips still count.
    #[test]
    fn an_address_in_a_line_out_of_place_counts() {
        for stray in [
            "c=IN IP4 10.0.0.5\r\n",
            " c=IN IP4 10.0.0.5\r\n",
            "a=rtcp:40001 IN IP4 10.0.0.5\r\n",
        ] {
            let mut body = sdp("IP4 198.51.100.9", "a=sendrecv\r\n");
            body.extend_from_slice(stray.as_bytes());
            assert!(refused(&[], &body).is_some(), "{stray}");
        }
    }
}
