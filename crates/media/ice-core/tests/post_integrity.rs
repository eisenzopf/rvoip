//! Regression tests: attributes appended after MESSAGE-INTEGRITY must not
//! drive ICE decisions (RFC 8489 §14.5).
//!
//! An on-path party that captures a genuine connectivity check cannot forge
//! the HMAC, but it can append attributes after MESSAGE-INTEGRITY, fix the
//! header length, recompute FINGERPRINT (a CRC) and resend the datagram from
//! its own address. Before the fix the codec honoured an appended
//! USE-CANDIDATE, so an ICE-lite agent selected the attacker's address.

use rvoip_ice_core::stun::{parse, Attribute, MessageClass, StunMessage, TransactionId};
use rvoip_ice_core::{AgentConfig, Candidate, Credentials, IceAgent, IceEvent, IceRole, IceState};
use std::net::SocketAddr;
use std::time::Instant;

const ATTR_USE_CANDIDATE: u16 = 0x0025;
const ATTR_PRIORITY: u16 = 0x0024;
const ATTR_ICE_CONTROLLED: u16 = 0x8029;
const ATTR_FINGERPRINT: u16 = 0x8028;

fn creds(ufrag: &str) -> Credentials {
    Credentials {
        ufrag: ufrag.into(),
        pwd: format!("{ufrag}-password-of-22ch"),
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn append_attribute(wire: &mut Vec<u8>, attr_type: u16, value: &[u8]) {
    wire.extend_from_slice(&attr_type.to_be_bytes());
    wire.extend_from_slice(&(value.len() as u16).to_be_bytes());
    wire.extend_from_slice(value);
    wire.extend_from_slice(&[0_u8; 3][..(4 - value.len() % 4) % 4]);
    let length = (wire.len() - 20) as u16;
    wire[2..4].copy_from_slice(&length.to_be_bytes());
}

fn append_fingerprint(wire: &mut Vec<u8>) {
    let length = (wire.len() - 20 + 8) as u16;
    wire[2..4].copy_from_slice(&length.to_be_bytes());
    let crc = crc32(wire) ^ 0x5354_554E;
    wire.extend_from_slice(&ATTR_FINGERPRINT.to_be_bytes());
    wire.extend_from_slice(&4_u16.to_be_bytes());
    wire.extend_from_slice(&crc.to_be_bytes());
}

/// A genuine check from controlling `clnt` to `to_ufrag`, keyed with
/// `to_ufrag`'s password. `use_candidate` puts USE-CANDIDATE inside the HMAC.
fn genuine_check(to_ufrag: &str, use_candidate: bool) -> StunMessage {
    let message = StunMessage::binding(MessageClass::Request, TransactionId::random())
        .with(Attribute::Username(format!("{to_ufrag}:clnt")))
        .with(Attribute::Priority(1_000))
        .with(Attribute::IceControlling(99));
    if use_candidate {
        message.with(Attribute::UseCandidate)
    } else {
        message
    }
}

/// The captured check with USE-CANDIDATE (and friends) appended after
/// MESSAGE-INTEGRITY, FINGERPRINT recomputed, as the attacker would send it.
fn tampered_check(to_ufrag: &str) -> Vec<u8> {
    let mut wire =
        genuine_check(to_ufrag, false).encode(Some(creds(to_ufrag).pwd.as_bytes()), false);
    append_attribute(&mut wire, ATTR_USE_CANDIDATE, &[]);
    append_attribute(&mut wire, ATTR_PRIORITY, &u32::MAX.to_be_bytes());
    append_attribute(&mut wire, ATTR_ICE_CONTROLLED, &u64::MAX.to_be_bytes());
    append_fingerprint(&mut wire);
    wire
}

fn lite_server() -> (IceAgent, SocketAddr) {
    let local: SocketAddr = "198.51.100.5:5004".parse().unwrap();
    let mut agent = IceAgent::new(AgentConfig::lite(creds("srvr")));
    agent.add_local_candidate(Candidate::host(local, 1, 65_535));
    (agent, local)
}

fn drain_events(agent: &mut IceAgent) -> Vec<IceEvent> {
    std::iter::from_fn(|| agent.poll_event()).collect()
}

/// Model of the security-pass repro: `use_candidate=true integrity_ok=true`
/// on the tampered datagram was the bug.
#[test]
fn the_codec_ignores_use_candidate_appended_after_integrity() {
    let pwd = creds("srvr").pwd;
    let mut wire = genuine_check("srvr", false).encode(Some(pwd.as_bytes()), false);
    let original = parse(&wire).unwrap();
    assert!(!original.use_candidate && original.verify_integrity(pwd.as_bytes()));

    wire.extend_from_slice(&[0x00, 0x25, 0x00, 0x00]);
    let length = (wire.len() - 20) as u16;
    wire[2..4].copy_from_slice(&length.to_be_bytes());
    let tampered = parse(&wire).unwrap();
    assert!(
        !tampered.use_candidate,
        "post-MI USE-CANDIDATE was honoured"
    );
    assert!(tampered.verify_integrity(pwd.as_bytes()));
}

#[test]
fn a_lite_agent_does_not_adopt_a_nomination_appended_after_integrity() {
    let (mut agent, local) = lite_server();
    let attacker: SocketAddr = "192.0.2.66:6666".parse().unwrap();

    agent
        .handle_packet(Instant::now(), local, attacker, &tampered_check("srvr"))
        .expect("the tampered check is still well-formed STUN");

    // The HMAC-covered part is genuine, so the check is answered...
    let reply = agent.poll_transmit().expect("authentic check is answered");
    assert_eq!(
        parse(&reply.payload).unwrap().class,
        MessageClass::SuccessResponse
    );
    // ...but the appended USE-CANDIDATE selects nothing.
    assert_eq!(agent.selected_pair(), None);
    assert_ne!(agent.state(), IceState::Completed);
    assert!(
        !drain_events(&mut agent)
            .iter()
            .any(|event| matches!(event, IceEvent::Selected { .. })),
        "the attacker's address must not be selected"
    );
}

#[test]
fn a_lite_agent_still_adopts_a_genuine_nomination() {
    // Control for the test above: the same check with USE-CANDIDATE inside
    // the HMAC is honoured, so the negative result is not vacuous.
    let (mut agent, local) = lite_server();
    let client: SocketAddr = "203.0.113.9:40000".parse().unwrap();
    let wire = genuine_check("srvr", true).encode(Some(creds("srvr").pwd.as_bytes()), true);
    agent
        .handle_packet(Instant::now(), local, client, &wire)
        .unwrap();
    assert_eq!(agent.selected_pair(), Some((local, client)));
    assert_eq!(agent.state(), IceState::Completed);
}

/// A full controlled agent: the appended USE-CANDIDATE must not mark the
/// learned pair for nomination, so the triggered check's success validates
/// the pair without selecting it.
fn full_controlled_after_triggered_check(check: &[u8]) -> IceAgent {
    let local: SocketAddr = "198.51.100.2:5004".parse().unwrap();
    let peer: SocketAddr = "198.51.100.1:5004".parse().unwrap();
    let mut config = AgentConfig::full(IceRole::Controlled, creds("bbbb"));
    config.tie_breaker = 5;
    let mut agent = IceAgent::new(config);
    agent.add_local_candidate(Candidate::host(local, 1, 65_535));
    agent.set_remote_credentials(creds("clnt"));

    let now = Instant::now();
    agent.handle_packet(now, local, peer, check).unwrap();
    while agent.poll_transmit().is_some() {}

    agent.handle_timeout(now);
    let triggered = agent.poll_transmit().expect("a triggered check goes out");
    assert_eq!(triggered.to, peer);
    let request = parse(&triggered.payload).unwrap();
    assert_eq!(request.class, MessageClass::Request);

    let response = StunMessage::binding(MessageClass::SuccessResponse, request.transaction_id)
        .with(Attribute::XorMappedAddress(local))
        .encode(Some(creds("clnt").pwd.as_bytes()), true);
    agent.handle_packet(now, local, peer, &response).unwrap();
    agent
}

#[test]
fn a_full_agent_does_not_nominate_on_use_candidate_appended_after_integrity() {
    let mut agent = full_controlled_after_triggered_check(&tampered_check("bbbb"));
    let events = drain_events(&mut agent);
    assert!(events
        .iter()
        .any(|event| matches!(event, IceEvent::PairValidated { .. })));
    assert!(!events
        .iter()
        .any(|event| matches!(event, IceEvent::Selected { .. })));
    assert_eq!(agent.selected_pair(), None);
}

#[test]
fn a_full_agent_still_nominates_on_a_genuine_use_candidate() {
    let wire = genuine_check("bbbb", true).encode(Some(creds("bbbb").pwd.as_bytes()), true);
    let agent = full_controlled_after_triggered_check(&wire);
    assert_eq!(
        agent.selected_pair(),
        Some((
            "198.51.100.2:5004".parse().unwrap(),
            "198.51.100.1:5004".parse().unwrap()
        ))
    );
}
