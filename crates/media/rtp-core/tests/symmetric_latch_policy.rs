//! Symmetric-RTP latch policy over real UDP sockets.
//!
//! - Latch hijack at call setup: a packet (or a run shorter than probation)
//!   from an unsignalled source that arrives before the real peer must not
//!   capture outbound media or lock the real peer out; once latched, no
//!   other source is learned until the signalled address changes, and a
//!   re-INVITE that repeats the address must not reopen that window.
//! - NAT'd peers still work under the default policy, plain RTP and SRTP,
//!   whatever address they signal.
//! - SRTP replay state is committed only after the source check, so a
//!   replayed copy from the wrong source neither starves the stream nor
//!   redirects it.
//! - RTCP (multiplexed and on its own port) is dropped from unexpected
//!   sources, so an off-path RTCP BYE never reaches the session.
//!
//! Distinct source IPs use 127.0.0.2, which every Linux host routes on
//! loopback. Where it cannot be bound (macOS without an alias) the tests
//! that need it return early with a note.

use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use rvoip_rtp_core::packet::rtcp::{RtcpGoodbye, RtcpPacket};
use rvoip_rtp_core::srtp::{SrtpContext, SRTP_AES128_CM_SHA1_80};
use rvoip_rtp_core::transport::{
    RtpTransport, RtpTransportConfig, SymmetricRtpLatchPolicy, SymmetricRtpPolicy, UdpRtpTransport,
};
use rvoip_rtp_core::{RtpEvent, RtpPacket, RtpTransportBufferConfig};
use tokio::net::UdpSocket;
use tokio::sync::broadcast;

const REAL_SSRC: u32 = 0x600d_600d;
const ATTACKER_SSRC: u32 = 0x0bad_0bad;

fn rtp(ssrc: u32, seq: u16) -> RtpPacket {
    RtpPacket::new_with_payload(
        0,
        seq,
        u32::from(seq) * 160,
        ssrc,
        Bytes::from_static(&[0x55; 160]),
    )
}

fn wire(ssrc: u32, seq: u16) -> Vec<u8> {
    rtp(ssrc, seq).serialize().unwrap().to_vec()
}

fn bye(ssrc: u32) -> Vec<u8> {
    RtcpPacket::Goodbye(RtcpGoodbye::new_for_source(ssrc))
        .serialize()
        .unwrap()
        .to_vec()
}

/// A transport with the default symmetric-RTP policy and the latch policy
/// `latch` (set through the transport's setter, as rvoip-sip and
/// media-core do).
async fn transport(latch: SymmetricRtpLatchPolicy, rtcp_mux: bool) -> UdpRtpTransport {
    let config = RtpTransportConfig {
        local_rtp_addr: "127.0.0.1:0".parse().unwrap(),
        local_rtcp_addr: (!rtcp_mux).then(|| "127.0.0.1:0".parse().unwrap()),
        symmetric_rtp: true,
        rtcp_mux,
        buffer_config: RtpTransportBufferConfig {
            event_channel_capacity: 1024,
            ..Default::default()
        },
        ..Default::default()
    };
    let transport =
        UdpRtpTransport::new_with_symmetric_rtp_policy(config, SymmetricRtpPolicy::default())
            .await
            .unwrap();
    assert_eq!(
        transport.symmetric_rtp_latch_policy(),
        SymmetricRtpLatchPolicy::LearnAtSetup,
        "the default"
    );
    assert_eq!(
        SymmetricRtpLatchPolicy::default(),
        SymmetricRtpLatchPolicy::LearnAtSetup
    );
    transport.set_symmetric_rtp_latch_policy(latch);
    transport
}

async fn loopback() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").await.unwrap()
}

/// A socket on another loopback IP (an off-path attacker or a NAT's public
/// address), or `None` where the host has no such address.
async fn other_ip() -> Option<UdpSocket> {
    match UdpSocket::bind("127.0.0.2:0").await {
        Ok(socket) => Some(socket),
        Err(error) => {
            eprintln!("skipping: cannot bind 127.0.0.2 ({error})");
            None
        }
    }
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// The next queued event; a lagged receiver fails the test rather than
/// silently undercounting.
fn next_event(events: &mut broadcast::Receiver<RtpEvent>) -> Option<RtpEvent> {
    match events.try_recv() {
        Ok(event) => Some(event),
        Err(broadcast::error::TryRecvError::Lagged(missed)) => {
            panic!("event receiver lagged by {missed}")
        }
        Err(_) => None,
    }
}

/// Media sequence numbers delivered so far, per source.
fn drain_media(events: &mut broadcast::Receiver<RtpEvent>) -> Vec<(SocketAddr, u16)> {
    let mut delivered = Vec::new();
    while let Some(event) = next_event(events) {
        if let RtpEvent::MediaReceived {
            source,
            sequence_number,
            ..
        } = event
        {
            delivered.push((source, sequence_number));
        }
    }
    delivered
}

fn drain_rtcp(events: &mut broadcast::Receiver<RtpEvent>) -> Vec<SocketAddr> {
    let mut sources = Vec::new();
    while let Some(event) = next_event(events) {
        if let RtpEvent::RtcpReceived { source, .. } = event {
            sources.push(source);
        }
    }
    sources
}

fn from(delivered: &[(SocketAddr, u16)], source: SocketAddr) -> Vec<u16> {
    delivered
        .iter()
        .filter(|(from, _)| *from == source)
        .map(|(_, seq)| *seq)
        .collect()
}

/// A sender/receiver SRTP context pair for one direction.
fn srtp_pair() -> (SrtpContext, SrtpContext) {
    use rand::RngExt;
    // Fresh key material per pair, generated at run time rather than
    // hard-coded: both ends of one direction share it, and every pair in a
    // test differs.
    let random = |len: usize| -> Vec<u8> { (0..len).map(|_| rand::rng().random()).collect() };
    let (key_a, key_b) = (random(16), random(16));
    let (salt_a, salt_b) = (random(14), random(14));
    let sender = SrtpContext::new_from_keys(
        key_a.clone(),
        key_b.clone(),
        salt_a.clone(),
        salt_b.clone(),
        SRTP_AES128_CM_SHA1_80,
    )
    .unwrap();
    let receiver =
        SrtpContext::new_from_keys(key_b, key_a, salt_b, salt_a, SRTP_AES128_CM_SHA1_80).unwrap();
    (sender, receiver)
}

/// Receive one RTP datagram on `socket` within a second.
async fn recv_datagram(socket: &UdpSocket) -> Vec<u8> {
    let mut buffer = vec![0u8; 2048];
    let (size, _) = tokio::time::timeout(Duration::from_secs(1), socket.recv_from(&mut buffer))
        .await
        .expect("outbound media did not arrive")
        .unwrap();
    buffer.truncate(size);
    buffer
}

/// Regression: under the DEFAULT policy, an off-path attacker
/// on another IP sends to the media port before the signalled peer. Before
/// the fix its first packet was delivered, became the outbound destination,
/// and all 50 of the real peer's packets were rejected.
///
/// What the default blocks, each case on a fresh transport:
/// - one spoofed packet, and a spoofed run one packet short of probation,
///   never capture the call: nothing of the attacker's is delivered and the
///   real peer's first packet latches;
/// - once latched on the real peer the learning window is closed: a later
///   sequence-plausible run from the attacker, the peer's SSRC included, is
///   refused.
///
/// The strict `NatAware` policy refuses the attacker's packets outright
/// (rejected rather than held in probation).
#[tokio::test]
async fn an_unsignalled_first_packet_does_not_capture_the_call() {
    let probation = SymmetricRtpPolicy::default().probation_packets;
    for (latch, pre_latch_run) in [
        (SymmetricRtpLatchPolicy::default(), 1u8),
        (SymmetricRtpLatchPolicy::default(), probation - 1),
        (SymmetricRtpLatchPolicy::NatAware, 1),
    ] {
        let Some(attacker) = other_ip().await else {
            return;
        };
        let transport = transport(latch, true).await;
        let local = transport.local_rtp_addr().unwrap();
        let real = loopback().await;
        let real_addr = real.local_addr().unwrap();
        let attacker_addr = attacker.local_addr().unwrap();
        transport.set_remote_rtp_addr(real_addr).await;
        let mut events = transport.subscribe();

        for seq in 1..=u16::from(pre_latch_run) {
            attacker
                .send_to(&wire(ATTACKER_SSRC, seq), local)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            transport.remote_rtp_addr().await,
            Some(real_addr),
            "{latch:?} run {pre_latch_run}: the attacker never became the destination"
        );
        for seq in 100..150u16 {
            real.send_to(&wire(REAL_SSRC, seq), local).await.unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // After the latch: a sequence-plausible run longer than probation,
        // with the real peer's SSRC, is refused.
        for seq in 150..158u16 {
            attacker
                .send_to(&wire(REAL_SSRC, seq), local)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        settle().await;

        let delivered = drain_media(&mut events);
        assert!(
            from(&delivered, attacker_addr).is_empty(),
            "{latch:?} run {pre_latch_run}: {delivered:?}"
        );
        assert_eq!(
            from(&delivered, real_addr),
            (100..150).collect::<Vec<_>>(),
            "{latch:?} run {pre_latch_run}: every packet of the real peer is delivered"
        );
        assert_eq!(transport.remote_rtp_addr().await, Some(real_addr));
        let diagnostics = transport.symmetric_rtp_diagnostics();
        assert!(diagnostics.destination_learned);
        assert_eq!(diagnostics.accepted_rebindings, 0);
        let (held, refused) = if latch == SymmetricRtpLatchPolicy::NatAware {
            (0, u64::from(pre_latch_run))
        } else {
            (u64::from(pre_latch_run), 0)
        };
        assert_eq!(diagnostics.probation_packets, held, "{latch:?}");
        assert_eq!(diagnostics.rejected_packets, refused + 8, "{latch:?}");
    }
}

/// The residual setup race the default leaves to SRTP or ICE, bounded: an
/// off-path attacker that completes probation before the real peer's first
/// packet wins the latch for that moment, but the real peer's first packet
/// from the exact signalled address reclaims it, every packet of the real
/// peer is delivered, and the attacker is refused from then on.
#[tokio::test]
async fn the_signalled_address_reclaims_a_latch_won_by_a_probation_run() {
    let Some(attacker) = other_ip().await else {
        return;
    };
    let transport = transport(SymmetricRtpLatchPolicy::default(), true).await;
    let local = transport.local_rtp_addr().unwrap();
    let real = loopback().await;
    let real_addr = real.local_addr().unwrap();
    let attacker_addr = attacker.local_addr().unwrap();
    transport.set_remote_rtp_addr(real_addr).await;
    let mut events = transport.subscribe();

    let probation = u16::from(SymmetricRtpPolicy::default().probation_packets);
    for seq in 1..=probation {
        attacker
            .send_to(&wire(ATTACKER_SSRC, seq), local)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    settle().await;
    assert_eq!(transport.remote_rtp_addr().await, Some(attacker_addr));

    for seq in 100..120u16 {
        real.send_to(&wire(REAL_SSRC, seq), local).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    for seq in probation + 1..probation + 10 {
        attacker
            .send_to(&wire(ATTACKER_SSRC, seq), local)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    settle().await;

    let delivered = drain_media(&mut events);
    assert_eq!(
        from(&delivered, attacker_addr),
        vec![probation],
        "only the packet that completed probation got through"
    );
    assert_eq!(from(&delivered, real_addr), (100..120).collect::<Vec<_>>());
    assert_eq!(transport.remote_rtp_addr().await, Some(real_addr));
}

/// Once latched, learning stays closed until the signalled address really
/// changes: a source on another IP (the peer "moving", or an attacker) is
/// not learned even after the latched source falls silent, and a re-INVITE
/// repeating the address does not reopen learning. A re-INVITE naming a new
/// address does, and the new source latches after probation.
#[tokio::test]
async fn a_source_change_after_the_latch_is_learned_only_after_a_signalled_change() {
    let Some(moved) = other_ip().await else {
        return;
    };
    let transport = transport(SymmetricRtpLatchPolicy::default(), true).await;
    let local = transport.local_rtp_addr().unwrap();
    let real = loopback().await;
    let real_addr = real.local_addr().unwrap();
    let moved_addr = moved.local_addr().unwrap();
    transport.set_remote_rtp_addr(real_addr).await;
    let mut events = transport.subscribe();

    for seq in 1..=5u16 {
        real.send_to(&wire(REAL_SSRC, seq), local).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    settle().await;
    assert_eq!(transport.remote_rtp_addr().await, Some(real_addr));

    // The latched source falls silent; the same stream continues from
    // another IP, before and after a re-INVITE that repeats the address.
    for seq in 6..=15u16 {
        moved.send_to(&wire(REAL_SSRC, seq), local).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    transport.set_remote_rtp_addr(real_addr).await;
    for seq in 16..=25u16 {
        moved.send_to(&wire(REAL_SSRC, seq), local).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    settle().await;
    let delivered = drain_media(&mut events);
    assert!(from(&delivered, moved_addr).is_empty(), "{delivered:?}");
    assert_eq!(from(&delivered, real_addr), (1..=5).collect::<Vec<_>>());
    assert_eq!(transport.remote_rtp_addr().await, Some(real_addr));

    // Signalling names a new (public) address: learning reopens, and the
    // new source latches after probation.
    let renegotiated: SocketAddr = "198.51.100.9:4000".parse().unwrap();
    transport.set_remote_rtp_addr(renegotiated).await;
    for seq in 26..=35u16 {
        moved.send_to(&wire(REAL_SSRC, seq), local).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    settle().await;
    let delivered = drain_media(&mut events);
    assert_eq!(from(&delivered, moved_addr), (28..=35).collect::<Vec<_>>());
    assert_eq!(transport.remote_rtp_addr().await, Some(moved_addr));
}

/// The same race from another port of the peer's own IP: the attacker's
/// packet waits in probation, the exact signalled address latches, and the
/// attacker is never delivered.
#[tokio::test]
async fn a_same_ip_first_packet_does_not_capture_the_call() {
    let transport = transport(SymmetricRtpLatchPolicy::default(), true).await;
    let local = transport.local_rtp_addr().unwrap();
    let real = loopback().await;
    let attacker = loopback().await;
    let real_addr = real.local_addr().unwrap();
    transport.set_remote_rtp_addr(real_addr).await;
    let mut events = transport.subscribe();

    attacker
        .send_to(&wire(ATTACKER_SSRC, 1), local)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    for seq in 100..150u16 {
        real.send_to(&wire(REAL_SSRC, seq), local).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    settle().await;

    let delivered = drain_media(&mut events);
    assert!(from(&delivered, attacker.local_addr().unwrap()).is_empty());
    assert_eq!(from(&delivered, real_addr).len(), 50);
    assert_eq!(transport.remote_rtp_addr().await, Some(real_addr));
}

/// The coordinator's symmetric-NAT case under the DEFAULT policy, plain RTP:
/// the peer signalled a private address and sends from a different IP and
/// port. After the probation run its media is delivered, outbound media goes
/// to its real NAT'd source, and that source receives it. The strict
/// `NatAware` policy keeps this path (the signalled address is private).
#[tokio::test]
async fn a_symmetric_nat_peer_with_plain_rtp_works_under_the_default() {
    for latch in [
        SymmetricRtpLatchPolicy::default(),
        SymmetricRtpLatchPolicy::NatAware,
    ] {
        let transport = transport(latch, true).await;
        let local = transport.local_rtp_addr().unwrap();
        let signalled: SocketAddr = "10.255.0.1:4000".parse().unwrap();
        let nat = loopback().await;
        let nat_addr = nat.local_addr().unwrap();
        assert_ne!(nat_addr.ip(), signalled.ip());
        assert_ne!(nat_addr.port(), signalled.port());
        transport.set_remote_rtp_addr(signalled).await;
        let mut events = transport.subscribe();

        for seq in 1..=20u16 {
            nat.send_to(&wire(REAL_SSRC, seq), local).await.unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        settle().await;

        // Inbound: the first two packets were probation; the rest flow.
        let delivered = drain_media(&mut events);
        assert_eq!(from(&delivered, nat_addr), (3..=20).collect::<Vec<_>>());
        assert_eq!(transport.remote_rtp_addr().await, Some(nat_addr));

        // Outbound: to the latched NAT'd source, which receives it.
        let destination = transport.remote_rtp_addr().await.unwrap();
        transport
            .send_rtp(&rtp(0x0000_0001, 7), destination)
            .await
            .unwrap();
        let received = RtpPacket::parse(&recv_datagram(&nat).await).unwrap();
        assert_eq!(received.header.sequence_number, 7);
    }
}

/// The symmetric-NAT case under the DEFAULT policy with SRTP: the peer
/// signalled a public address it does not send from. Its first
/// authenticated packet latches, every packet is delivered, and outbound
/// SRTP reaches its NAT'd source and decrypts there.
#[tokio::test]
async fn a_symmetric_nat_peer_with_srtp_works_under_the_default() {
    let transport = transport(SymmetricRtpLatchPolicy::default(), true).await;
    let local = transport.local_rtp_addr().unwrap();
    let (mut peer_send, our_recv) = srtp_pair();
    let (our_send, mut peer_recv) = srtp_pair();
    transport
        .set_srtp_contexts(our_send, our_recv)
        .await
        .unwrap();
    let signalled: SocketAddr = "198.51.100.7:4000".parse().unwrap();
    let nat = loopback().await;
    let nat_addr = nat.local_addr().unwrap();
    transport.set_remote_rtp_addr(signalled).await;
    let mut events = transport.subscribe();

    for seq in 1..=10u16 {
        let protected = peer_send.protect(&rtp(REAL_SSRC, seq)).unwrap();
        nat.send_to(&protected.serialize().unwrap(), local)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    settle().await;

    let delivered = drain_media(&mut events);
    assert_eq!(from(&delivered, nat_addr), (1..=10).collect::<Vec<_>>());
    assert_eq!(transport.remote_rtp_addr().await, Some(nat_addr));

    let destination = transport.remote_rtp_addr().await.unwrap();
    transport
        .send_rtp(&rtp(0x0000_0001, 42), destination)
        .await
        .unwrap();
    let received = peer_recv.unprotect(&recv_datagram(&nat).await).unwrap();
    assert_eq!(received.header.sequence_number, 42);
}

/// Plain RTP from an unsignalled IP when the peer signalled a public
/// address: the default latches it after the probation run (the first two
/// packets are held), the strict `NatAware` policy refuses it (it could be
/// anyone), and the legacy `Any` latches its first packet.
#[tokio::test]
async fn plain_rtp_from_another_ip_than_a_public_sdp_address_latches_after_probation() {
    for (latch, expected) in [
        (
            SymmetricRtpLatchPolicy::default(),
            (3..=10).collect::<Vec<u16>>(),
        ),
        (SymmetricRtpLatchPolicy::NatAware, Vec::new()),
        (SymmetricRtpLatchPolicy::Any, (1..=10).collect()),
    ] {
        let transport = transport(latch, true).await;
        let local = transport.local_rtp_addr().unwrap();
        let signalled: SocketAddr = "198.51.100.7:4000".parse().unwrap();
        let peer = loopback().await;
        let peer_addr = peer.local_addr().unwrap();
        transport.set_remote_rtp_addr(signalled).await;
        let mut events = transport.subscribe();
        for seq in 1..=10u16 {
            peer.send_to(&wire(REAL_SSRC, seq), local).await.unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        settle().await;
        let delivered = drain_media(&mut events);
        assert_eq!(from(&delivered, peer_addr), expected, "{latch:?}");
        assert_eq!(
            transport.remote_rtp_addr().await,
            Some(if expected.is_empty() {
                signalled
            } else {
                peer_addr
            }),
            "{latch:?}"
        );
    }
}

/// A re-INVITE that repeats the signalled address keeps the established
/// latch (here a NAT'd peer's) and does not reopen the window: a later
/// sequence-plausible run from another source is refused and outbound
/// media stays with the peer.
#[tokio::test]
async fn a_reinvite_does_not_reopen_the_latch_window() {
    let Some(attacker) = other_ip().await else {
        return;
    };
    let transport = transport(SymmetricRtpLatchPolicy::default(), true).await;
    let local = transport.local_rtp_addr().unwrap();
    let signalled: SocketAddr = "10.255.0.1:4000".parse().unwrap();
    let nat = loopback().await;
    let nat_addr = nat.local_addr().unwrap();
    transport.set_remote_rtp_addr(signalled).await;
    let mut events = transport.subscribe();
    for seq in 1..=5u16 {
        nat.send_to(&wire(REAL_SSRC, seq), local).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    settle().await;
    assert_eq!(transport.remote_rtp_addr().await, Some(nat_addr));
    drain_media(&mut events);

    // The re-INVITE, then an attacker's run before the peer's next packet.
    transport.set_remote_rtp_addr(signalled).await;
    assert_eq!(transport.remote_rtp_addr().await, Some(nat_addr));
    for seq in 6..=15u16 {
        attacker
            .send_to(&wire(REAL_SSRC, seq), local)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    for seq in 16..=20u16 {
        nat.send_to(&wire(REAL_SSRC, seq), local).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    settle().await;

    let delivered = drain_media(&mut events);
    assert!(from(&delivered, attacker.local_addr().unwrap()).is_empty());
    assert_eq!(from(&delivered, nat_addr), (16..=20).collect::<Vec<_>>());
    assert_eq!(transport.remote_rtp_addr().await, Some(nat_addr));

    // A re-INVITE that moves the media does start a fresh latch.
    let moved = loopback().await;
    transport
        .set_remote_rtp_addr(moved.local_addr().unwrap())
        .await;
    moved.send_to(&wire(0x0000_0777, 1), local).await.unwrap();
    settle().await;
    assert_eq!(
        transport.remote_rtp_addr().await,
        Some(moved.local_addr().unwrap())
    );
}

/// The SRTP replay race: an observer re-sends each captured datagram from
/// its own tuple just before the genuine copy arrives. Replay state is
/// committed only after the source check, so the genuine copies are all
/// accepted and outbound SRTP never moves. Same-IP and other-IP observers.
#[tokio::test]
async fn replayed_srtp_from_another_source_neither_starves_nor_redirects() {
    let attackers = [Some(loopback().await), other_ip().await];
    for attacker in attackers.into_iter().flatten() {
        let transport = transport(SymmetricRtpLatchPolicy::default(), true).await;
        let local = transport.local_rtp_addr().unwrap();
        let (mut peer_send, our_recv) = srtp_pair();
        let (our_send, _) = srtp_pair();
        transport
            .set_srtp_contexts(our_send, our_recv)
            .await
            .unwrap();
        let real = loopback().await;
        let real_addr = real.local_addr().unwrap();
        let attacker_addr = attacker.local_addr().unwrap();
        transport.set_remote_rtp_addr(real_addr).await;
        let mut events = transport.subscribe();
        let mut protect = |seq: u16| {
            peer_send
                .protect(&rtp(REAL_SSRC, seq))
                .unwrap()
                .serialize()
                .unwrap()
        };

        real.send_to(&protect(1), local).await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        for seq in 2..=21u16 {
            let datagram = protect(seq);
            attacker.send_to(&datagram, local).await.unwrap();
            tokio::time::sleep(Duration::from_millis(3)).await;
            real.send_to(&datagram, local).await.unwrap();
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        settle().await;

        let delivered = drain_media(&mut events);
        assert!(
            from(&delivered, attacker_addr).is_empty(),
            "attacker {attacker_addr}: {delivered:?}"
        );
        assert_eq!(
            from(&delivered, real_addr),
            (1..=21).collect::<Vec<_>>(),
            "attacker {attacker_addr}"
        );
        assert_eq!(transport.remote_rtp_addr().await, Some(real_addr));
        assert_eq!(transport.symmetric_rtp_diagnostics().accepted_rebindings, 0);
    }
}

/// Non-multiplexed RTCP: a BYE from an unsignalled source is dropped before
/// the session sees it; the peer's BYE still arrives.
#[tokio::test]
async fn an_off_path_rtcp_bye_on_the_rtcp_port_is_ignored() {
    let Some(attacker) = other_ip().await else {
        return;
    };
    let transport = transport(SymmetricRtpLatchPolicy::default(), false).await;
    let rtcp_port = transport.local_rtcp_socket_addr().unwrap();
    let peer_rtp = loopback().await;
    let peer_rtcp = loopback().await;
    transport
        .set_remote_rtp_addr(peer_rtp.local_addr().unwrap())
        .await;
    transport
        .set_remote_rtcp_addr(peer_rtcp.local_addr().unwrap())
        .await;
    let mut events = transport.subscribe();

    // Before any RTP latched, and again after.
    attacker.send_to(&bye(REAL_SSRC), rtcp_port).await.unwrap();
    settle().await;
    assert!(drain_rtcp(&mut events).is_empty());
    let local = transport.local_rtp_addr().unwrap();
    peer_rtp.send_to(&wire(REAL_SSRC, 1), local).await.unwrap();
    settle().await;
    attacker.send_to(&bye(REAL_SSRC), rtcp_port).await.unwrap();
    settle().await;
    assert!(drain_rtcp(&mut events).is_empty());

    peer_rtcp.send_to(&bye(REAL_SSRC), rtcp_port).await.unwrap();
    settle().await;
    assert_eq!(
        drain_rtcp(&mut events),
        vec![peer_rtcp.local_addr().unwrap()]
    );

    // The legacy option keeps accepting every source.
    let legacy = transport_with_any_rtcp().await;
    let rtcp_port = legacy.local_rtcp_socket_addr().unwrap();
    legacy
        .set_remote_rtp_addr(peer_rtp.local_addr().unwrap())
        .await;
    let mut events = legacy.subscribe();
    attacker.send_to(&bye(REAL_SSRC), rtcp_port).await.unwrap();
    settle().await;
    assert_eq!(drain_rtcp(&mut events).len(), 1);
}

async fn transport_with_any_rtcp() -> UdpRtpTransport {
    transport(SymmetricRtpLatchPolicy::Any, false).await
}

/// Multiplexed RTCP before the latch: a BYE from an unsignalled source is
/// dropped as well.
#[tokio::test]
async fn an_off_path_multiplexed_rtcp_bye_before_the_latch_is_ignored() {
    let Some(attacker) = other_ip().await else {
        return;
    };
    let transport = transport(SymmetricRtpLatchPolicy::default(), true).await;
    let local = transport.local_rtp_addr().unwrap();
    let peer = loopback().await;
    transport
        .set_remote_rtp_addr(peer.local_addr().unwrap())
        .await;
    let mut events = transport.subscribe();
    attacker.send_to(&bye(REAL_SSRC), local).await.unwrap();
    settle().await;
    assert!(drain_rtcp(&mut events).is_empty());
    peer.send_to(&bye(REAL_SSRC), local).await.unwrap();
    settle().await;
    assert_eq!(drain_rtcp(&mut events), vec![peer.local_addr().unwrap()]);
}
