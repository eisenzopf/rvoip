//! Per-packet taps (`crate::tap`) on a live session: the receive tap sees
//! every accepted packet exactly once, in plaintext, on both receive paths
//! (the broadcast path and the inline executor), and the send interceptor
//! sees every sent packet once, in plaintext, and can drop, delay, reorder
//! and duplicate it.

use super::*;
use crate::executor::{
    override_media_executor_config_on_this_thread, MediaExecutorConfig, MediaExecutorMode,
};
use crate::srtp::{SrtpContext, SrtpCryptoKey, SRTP_AES128_CM_SHA1_80};
use crate::tap::{RtpReceiveTap, RtpTapDirection, RtpTapRecord, RtpTapRecorder};

const REMOTE_SSRC: u32 = 0x00e4_0077;

fn config_for(mode: MediaExecutorMode) -> MediaExecutorConfig {
    match mode {
        MediaExecutorMode::V2 => MediaExecutorConfig::v2(),
        _ => MediaExecutorConfig::v1(),
    }
}

async fn session_in(mode: MediaExecutorMode, remote: Option<SocketAddr>) -> RtpSession {
    let _mode = override_media_executor_config_on_this_thread(config_for(mode));
    let session = RtpSession::new_event_driven(RtpSessionConfig {
        local_addr: "127.0.0.1:0".parse().unwrap(),
        remote_addr: remote,
        ssrc: Some(0x0102_0304),
        ..RtpSessionConfig::default()
    })
    .await
    .unwrap();
    assert_eq!(session.inline_rx_enabled(), mode == MediaExecutorMode::V2);
    session
}

fn udp(session: &RtpSession) -> &UdpRtpTransport {
    session
        .transport
        .as_any()
        .downcast_ref::<UdpRtpTransport>()
        .expect("UDP session transport")
}

fn media_packet(seq: u16) -> RtpPacket {
    RtpPacket::new(
        RtpHeader::new(0, seq, u32::from(seq) * 160, REMOTE_SSRC),
        Bytes::from(vec![seq as u8; 160]),
    )
}

fn telephone_event_packet(seq: u16) -> RtpPacket {
    RtpPacket::new(
        RtpHeader::new(101, seq, 0x0001_0000, REMOTE_SSRC),
        Bytes::from(vec![5, 0x0a, 0, 160]),
    )
}

/// One random SRTP master key and salt per test process.
fn test_srtp_key() -> &'static ([u8; 16], [u8; 14]) {
    use rand::RngExt;
    static KEY: std::sync::OnceLock<([u8; 16], [u8; 14])> = std::sync::OnceLock::new();
    KEY.get_or_init(|| (rand::rng().random(), rand::rng().random()))
}

fn srtp_context() -> SrtpContext {
    SrtpContext::new(
        SRTP_AES128_CM_SHA1_80,
        SrtpCryptoKey::new(test_srtp_key().0.to_vec(), test_srtp_key().1.to_vec()),
    )
    .unwrap()
}

async fn next_record(rx: &mut mpsc::Receiver<RtpTapRecord>) -> RtpTapRecord {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for a tap record")
        .expect("recorder alive")
}

async fn assert_no_more_records(rx: &mut mpsc::Receiver<RtpTapRecord>) {
    let quiet = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await;
    assert!(
        quiet.is_err(),
        "unexpected tap record {:?}",
        quiet.ok().flatten().map(|r| r.sequence_number)
    );
}

/// Sends `wires` to a fresh `mode` session with a receive recorder and
/// returns, in order, the records the tap produced.
async fn tap_receive(
    mode: MediaExecutorMode,
    srtp: bool,
    wires: impl FnOnce(&mut Option<SrtpContext>) -> Vec<Vec<u8>>,
    expected: usize,
) -> Vec<RtpTapRecord> {
    let mut session = session_in(mode, None).await;
    let mut sender = None;
    if srtp {
        udp(&session)
            .set_srtp_contexts(srtp_context(), srtp_context())
            .await
            .unwrap();
        sender = Some(srtp_context());
    }
    let (recorder, mut rx) = RtpTapRecorder::new(1024, true);
    session
        .install_packet_taps(RtpPacketTaps::new().with_receive_tap(recorder.clone()))
        .unwrap();
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let destination = session.local_addr().unwrap();
    for wire in wires(&mut sender) {
        peer.send_to(&wire, destination).await.unwrap();
    }
    let mut records = Vec::new();
    for _ in 0..expected {
        records.push(next_record(&mut rx).await);
    }
    assert_no_more_records(&mut rx).await;
    assert_eq!(recorder.dropped(), 0);
    session.close().await.unwrap();
    records
}

fn plain_wires(sequence: &[(u16, bool)]) -> Vec<Vec<u8>> {
    sequence
        .iter()
        .map(|&(seq, dtmf)| {
            let packet = if dtmf {
                telephone_event_packet(seq)
            } else {
                media_packet(seq)
            };
            packet.serialize().unwrap().to_vec()
        })
        .collect()
}

#[tokio::test]
async fn receive_tap_sees_every_plain_packet_once_on_both_receive_paths() {
    // In order, reordered, a duplicate datagram, a loss and a telephone
    // event between media packets: every datagram that arrives is one
    // record, in arrival order.
    let sequence = [
        (10_u16, false),
        (11, false),
        (13, false),
        (12, false),
        (12, false),
        (14, true),
        (16, false),
    ];
    for mode in [MediaExecutorMode::V1, MediaExecutorMode::V2] {
        let records = tap_receive(mode, false, |_| plain_wires(&sequence), sequence.len()).await;
        let seen: Vec<(u16, bool)> = records
            .iter()
            .map(|r| (r.sequence_number, r.telephone_event))
            .collect();
        assert_eq!(seen, sequence.to_vec(), "{mode:?}");
        for record in &records {
            assert_eq!(record.direction, RtpTapDirection::Receive);
            assert_eq!(record.ssrc, REMOTE_SSRC);
            assert!(!record.srtp);
            let expected = if record.telephone_event {
                telephone_event_packet(record.sequence_number)
            } else {
                media_packet(record.sequence_number)
            };
            assert_eq!(record.payload.as_ref(), Some(&expected.payload), "{mode:?}");
            assert_eq!(record.payload_type, expected.header.payload_type);
            assert_eq!(record.timestamp, expected.header.timestamp);
        }
    }
}

#[tokio::test]
async fn receive_tap_sees_srtp_packets_in_plaintext_once_and_never_rejected_ones() {
    for mode in [MediaExecutorMode::V1, MediaExecutorMode::V2] {
        let records = tap_receive(
            mode,
            true,
            |sender| {
                let sender = sender.as_mut().unwrap();
                let mut protect = |packet: RtpPacket| {
                    sender
                        .protect(&packet)
                        .unwrap()
                        .serialize()
                        .unwrap()
                        .to_vec()
                };
                let mut wires = vec![
                    protect(media_packet(1)),
                    protect(media_packet(2)),
                    protect(telephone_event_packet(3)),
                ];
                // A replay and a tampered packet are rejected before the tap.
                wires.push(wires[1].clone());
                let genuine = protect(media_packet(4));
                let mut tampered = genuine.clone();
                let middle = tampered.len() / 2;
                tampered[middle] ^= 0x80;
                wires.push(tampered);
                wires.push(genuine);
                wires
            },
            4,
        )
        .await;
        let seen: Vec<u16> = records.iter().map(|r| r.sequence_number).collect();
        assert_eq!(seen, vec![1, 2, 3, 4], "{mode:?}");
        for record in &records {
            assert!(record.srtp, "{mode:?}");
            let expected = if record.telephone_event {
                telephone_event_packet(record.sequence_number)
            } else {
                media_packet(record.sequence_number)
            };
            assert_eq!(record.payload.as_ref(), Some(&expected.payload), "{mode:?}");
        }
        assert!(records[2].telephone_event);
    }
}

#[tokio::test]
async fn taps_install_once() {
    let mut session = session_in(MediaExecutorMode::V1, None).await;
    let (recorder, _rx) = RtpTapRecorder::new(4, false);
    session.install_packet_taps(recorder.taps()).unwrap();
    assert!(session
        .install_packet_taps(RtpPacketTaps::new().with_receive_tap(recorder.clone()))
        .is_err());
    assert!(session
        .install_packet_taps(RtpPacketTaps::new().with_send_interceptor(recorder.clone()))
        .is_err());
    session.install_packet_taps(RtpPacketTaps::new()).unwrap();
    session.close().await.unwrap();
}

/// Answers each sent packet from a script keyed by sequence offset, and
/// remembers every packet it saw.
struct Scripted {
    first: u16,
    script: Vec<RtpSendVerdict>,
    seen: parking_lot::Mutex<Vec<(u16, Vec<u8>, bool)>>,
}

impl RtpSendInterceptor for Scripted {
    fn on_send(&self, packet: &RtpTapPacket<'_>) -> RtpSendVerdict {
        assert_eq!(packet.direction, RtpTapDirection::Send);
        self.seen
            .lock()
            .push((packet.sequence_number, packet.payload.to_vec(), packet.srtp));
        let index = usize::from(packet.sequence_number.wrapping_sub(self.first));
        self.script
            .get(index)
            .copied()
            .unwrap_or(RtpSendVerdict::Pass)
    }
}

async fn recv_wire(peer: &UdpSocket) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; 2048];
    match tokio::time::timeout(Duration::from_millis(400), peer.recv_from(&mut buf)).await {
        Ok(Ok((len, _))) => Some(buf[..len].to_vec()),
        _ => None,
    }
}

async fn run_send_script(srtp: bool) {
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut session = session_in(MediaExecutorMode::V1, Some(peer.local_addr().unwrap())).await;
    let mut receiver = None;
    if srtp {
        udp(&session)
            .set_srtp_contexts(srtp_context(), srtp_context())
            .await
            .unwrap();
        receiver = Some(srtp_context());
    }
    let first = session.packet_sender.sequence.load(Ordering::Relaxed);
    let interceptor = Arc::new(Scripted {
        first,
        // 0 pass, 1 drop, 2 delay (leaves after 3 and 4), 3 duplicate,
        // 4 pass.
        script: vec![
            RtpSendVerdict::Pass,
            RtpSendVerdict::Drop,
            RtpSendVerdict::Delay(Duration::from_millis(120)),
            RtpSendVerdict::Duplicate,
            RtpSendVerdict::Pass,
        ],
        seen: parking_lot::Mutex::new(Vec::new()),
    });
    session
        .install_packet_taps(RtpPacketTaps::new().with_send_interceptor(interceptor.clone()))
        .unwrap();

    // The synchronous path defers to the async writer while a tap is in.
    let handle = session.send_handle().expect("send handle");
    let payload = [9u8; 160];
    let report = handle
        .try_send_now(
            &[RtpFrameNow {
                timestamp: 0,
                payload: &payload,
                marker: false,
                payload_type: 0,
            }],
            false,
        )
        .unwrap();
    assert_eq!(report.sent, 0);

    for i in 0..5u8 {
        session
            .send_packet(u32::from(i) * 160, Bytes::from(vec![i; 160]), false)
            .await
            .unwrap();
    }

    let mut arrived = Vec::new();
    while let Some(wire) = recv_wire(&peer).await {
        if (200..=207).contains(&wire[1]) {
            continue; // RTCP
        }
        // The RTP header stays in the clear under SRTP.
        let offset = u16::from_be_bytes([wire[2], wire[3]]).wrapping_sub(first);
        let packet = match receiver.as_mut() {
            // The second copy of a duplicate is a replay to an SRTP receiver.
            Some(ctx) => ctx.unprotect(&wire).ok(),
            None => Some(RtpPacket::parse(&wire).unwrap()),
        };
        if let Some(packet) = packet {
            assert_eq!(packet.payload[0], offset as u8);
        }
        arrived.push(offset);
    }
    // Dropped 1 never leaves; 3 leaves twice; delayed 2 leaves last.
    assert_eq!(arrived, vec![0, 3, 3, 4, 2], "srtp={srtp}");

    let seen = interceptor.seen.lock().clone();
    assert_eq!(
        seen.iter()
            .map(|(seq, _, _)| seq.wrapping_sub(first))
            .collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4],
        "each packet is shown once, in sequence order"
    );
    for (seq, payload, protected) in &seen {
        assert_eq!(
            payload,
            &vec![seq.wrapping_sub(first) as u8; 160],
            "plaintext"
        );
        assert_eq!(*protected, srtp);
    }
    // Dropped and delayed packets count as sent, as on a lossy network.
    assert_eq!(session.get_stats().packets_sent, 5);
    session.close().await.unwrap();
}

#[tokio::test]
async fn send_interceptor_drops_delays_reorders_and_duplicates_plain_rtp() {
    run_send_script(false).await;
}

#[tokio::test]
async fn send_interceptor_sees_plaintext_before_srtp() {
    run_send_script(true).await;
}

struct DelayAll(Duration);

impl RtpSendInterceptor for DelayAll {
    fn on_send(&self, _: &RtpTapPacket<'_>) -> RtpSendVerdict {
        RtpSendVerdict::Delay(self.0)
    }
}

struct Nothing;

impl RtpReceiveTap for Nothing {
    fn on_receive(&self, _: &RtpTapPacket<'_>) {}
}

#[tokio::test]
async fn delayed_packets_are_dropped_and_their_tasks_end_when_the_session_closes() {
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut session = session_in(MediaExecutorMode::V1, Some(peer.local_addr().unwrap())).await;
    // An hour: only the close can end these tasks.
    session
        .install_packet_taps(
            RtpPacketTaps::new()
                .with_send_interceptor(Arc::new(DelayAll(Duration::from_secs(3600)))),
        )
        .unwrap();
    for i in 0..3u32 {
        session
            .send_packet(i * 160, Bytes::from_static(&[1; 160]), false)
            .await
            .unwrap();
    }
    let delayed = session
        .packet_sender
        .send_tap
        .get()
        .unwrap()
        .delayed
        .clone();
    assert_eq!(delayed.waiting.load(Ordering::Acquire), 3);
    session.close().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while delayed.waiting.load(Ordering::Acquire) != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("delayed tasks ended with the session");
    // Only RTCP (BYE) may arrive; no RTP.
    while let Some(wire) = recv_wire(&peer).await {
        assert!(
            (200..=207).contains(&wire[1]),
            "RTP left after close: {wire:?}"
        );
    }
}

/// Delays the first packet, passes the rest.
struct DelayFirst {
    first: u16,
    delay: Duration,
}

impl RtpSendInterceptor for DelayFirst {
    fn on_send(&self, packet: &RtpTapPacket<'_>) -> RtpSendVerdict {
        if packet.sequence_number == self.first {
            RtpSendVerdict::Delay(self.delay)
        } else {
            RtpSendVerdict::Pass
        }
    }
}

#[tokio::test]
async fn an_srtp_delay_longer_than_the_outbound_index_window_still_leaves() {
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut session = session_in(MediaExecutorMode::V1, Some(peer.local_addr().unwrap())).await;
    udp(&session)
        .set_srtp_contexts(srtp_context(), srtp_context())
        .await
        .unwrap();
    let first = session.packet_sender.sequence.load(Ordering::Relaxed);
    session
        .install_packet_taps(
            RtpPacketTaps::new().with_send_interceptor(Arc::new(DelayFirst {
                first,
                delay: Duration::from_millis(300),
            })),
        )
        .unwrap();
    // 100 packets pass the delayed one, well beyond a 64-packet window.
    const PACKETS: u16 = 100;
    for i in 0..u32::from(PACKETS) {
        session
            .send_packet(i * 160, Bytes::from(vec![i as u8; 160]), false)
            .await
            .unwrap();
    }
    let mut arrived = Vec::new();
    let mut last = None;
    while let Some(wire) = recv_wire(&peer).await {
        if (200..=207).contains(&wire[1]) {
            continue;
        }
        let offset = u16::from_be_bytes([wire[2], wire[3]]).wrapping_sub(first);
        if offset == 0 {
            last = Some(wire);
        }
        arrived.push(offset);
    }
    assert_eq!(arrived.len(), usize::from(PACKETS));
    assert_eq!(arrived.last(), Some(&0), "the delayed packet left last");
    // It was protected in order, so a receiver that saw it first accepts it.
    let packet = srtp_context().unprotect(&last.unwrap()).unwrap();
    assert_eq!(packet.payload[0], 0);
    session.close().await.unwrap();
}

#[tokio::test]
async fn a_receive_tap_on_a_transport_that_is_not_udp_is_refused_and_installs_nothing() {
    let mut session = session_in(MediaExecutorMode::V1, None).await;
    let udp_transport = std::mem::replace(
        &mut session.transport,
        Arc::new(
            crate::transport::TcpRtpTransport::new(Default::default())
                .await
                .unwrap(),
        ),
    );
    let (recorder, _rx) = RtpTapRecorder::new(4, false);
    let refused = session.install_packet_taps(recorder.taps());
    assert!(
        matches!(refused, Err(Error::UnsupportedFeature(_))),
        "{refused:?}"
    );
    assert!(
        session.packet_sender.send_tap.get().is_none(),
        "the send interceptor was not installed either"
    );
    // A send interceptor alone needs no UDP transport.
    session
        .install_packet_taps(RtpPacketTaps::new().with_send_interceptor(recorder.clone()))
        .unwrap();
    session.transport = udp_transport;
    session.close().await.unwrap();
}

#[tokio::test]
async fn installing_taps_is_all_or_nothing() {
    let mut session = session_in(MediaExecutorMode::V1, None).await;
    let (recorder, _rx) = RtpTapRecorder::new(4, false);
    session
        .install_packet_taps(RtpPacketTaps::new().with_send_interceptor(recorder.clone()))
        .unwrap();
    // The send slot is taken, so the receive tap must not go in either.
    assert!(session.install_packet_taps(recorder.taps()).is_err());
    assert!(!udp(&session).has_receive_tap());
    session
        .install_packet_taps(RtpPacketTaps::new().with_receive_tap(Arc::new(Nothing)))
        .unwrap();
    assert!(udp(&session).has_receive_tap());
    session.close().await.unwrap();
}
