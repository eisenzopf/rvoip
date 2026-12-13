//! Per-packet RTP taps on real SIP calls (`Config::with_rtp_tap_provider`).
//!
//! Two in-process `StreamPeer`s place a call over loopback and stream PCMU
//! both ways. Each side's provider is asked once for the call and returns a
//! recorder for both directions. Every packet Alice's send interceptor saw
//! is one consecutive sequence number, and Bob's receive tap sees each of
//! them once, with the same plaintext payload, on plain RTP and on SRTP.

#[path = "support/free_port.rs"]
mod free_port;

use std::sync::Arc;
use std::time::Duration;

use rvoip_media_core::types::AudioFrame;
use rvoip_sip::api::rtp_tap::{RtpPacketTaps, RtpTapDirection, RtpTapRecord, RtpTapRecorder};
use rvoip_sip::api::unified::Config;
use rvoip_sip::{SessionHandle, SessionId, StreamPeer};
use tokio::sync::mpsc;

const FRAMES: usize = 50;

/// A provider handing out one recorder and remembering the calls it served.
struct Taps {
    recorder: Arc<RtpTapRecorder>,
    records: mpsc::Receiver<RtpTapRecord>,
    calls: Arc<std::sync::Mutex<Vec<SessionId>>>,
}

impl Taps {
    fn new() -> Self {
        let (recorder, records) = RtpTapRecorder::new(4096, true);
        Self {
            recorder,
            records,
            calls: Arc::default(),
        }
    }

    /// A configuration on `sip_port` whose provider hands out this recorder.
    /// Media ports come from the default range: the allocator binds each one.
    fn config(&self, name: &str, sip_port: u16, srtp: bool) -> Config {
        let recorder = self.recorder.clone();
        let calls = self.calls.clone();
        let provider = move |call: &SessionId| -> Option<RtpPacketTaps> {
            calls.lock().unwrap().push(call.clone());
            Some(recorder.taps())
        };
        let mut config = Config::local(name, sip_port).with_rtp_tap_provider(provider);
        config.offer_srtp = srtp;
        config
    }
}

/// A peer on a free loopback SIP port, and that port.
async fn peer_on_free_port(taps: &Taps, name: &str, srtp: bool) -> (StreamPeer, u16) {
    free_port::on_free_udp_port(name, |port| {
        Box::pin(StreamPeer::with_config(taps.config(name, port, srtp)))
    })
    .await
}

async fn stream_audio(handle: SessionHandle, frames: usize) {
    let audio = handle.audio().await.expect("audio stream opens");
    let (sender, mut receiver) = audio.split();
    let drain = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
    for i in 0..frames {
        let samples = (0..160)
            .map(|j| (((i * 160 + j) % 40) as i16 - 20) * 500)
            .collect();
        let frame = AudioFrame::new(samples, 8_000, 1, (i * 160) as u32);
        if sender.send(frame).await.is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Let the last packets land.
    tokio::time::sleep(Duration::from_millis(300)).await;
    drain.abort();
}

fn drain(taps: &mut Taps) -> Vec<RtpTapRecord> {
    let mut records = Vec::new();
    while let Ok(record) = taps.records.try_recv() {
        records.push(record);
    }
    assert_eq!(taps.recorder.dropped(), 0);
    records
}

async fn run(srtp: bool) {
    let _ = tracing_subscriber::fmt::try_init();
    let (mut alice_taps, mut bob_taps) = (Taps::new(), Taps::new());
    let (mut bob, bob_port) = peer_on_free_port(&bob_taps, "bob", srtp).await;
    let (mut alice, _) = peer_on_free_port(&alice_taps, "alice", srtp).await;

    let bob_task = tokio::spawn(async move {
        let incoming = tokio::time::timeout(Duration::from_secs(10), bob.wait_for_incoming())
            .await
            .expect("bob timed out waiting for the INVITE")
            .expect("bob received the INVITE");
        let handle = incoming.accept().await.expect("bob accepts");
        (bob, handle)
    });
    let call_id = alice
        .invite(format!("sip:bob@127.0.0.1:{bob_port}"))
        .send()
        .await
        .expect("alice sends the INVITE");
    let alice_handle =
        tokio::time::timeout(Duration::from_secs(10), alice.wait_for_answered(&call_id))
            .await
            .expect("alice timed out waiting for the answer")
            .expect("call answered");
    let (_bob, bob_handle) = bob_task.await.unwrap();

    let a = tokio::spawn(stream_audio(alice_handle.clone(), FRAMES));
    let b = tokio::spawn(stream_audio(bob_handle.clone(), FRAMES));
    a.await.unwrap();
    b.await.unwrap();

    assert_eq!(
        alice_taps.calls.lock().unwrap().as_slice(),
        std::slice::from_ref(&call_id)
    );
    assert_eq!(bob_taps.calls.lock().unwrap().len(), 1);

    let alice_records = drain(&mut alice_taps);
    let bob_records = drain(&mut bob_taps);
    let sent: Vec<&RtpTapRecord> = alice_records
        .iter()
        .filter(|r| r.direction == RtpTapDirection::Send)
        .collect();
    assert!(
        sent.len() >= FRAMES * 9 / 10,
        "alice's interceptor saw {} packets",
        sent.len()
    );
    for pair in sent.windows(2) {
        assert_eq!(
            pair[1].sequence_number,
            pair[0].sequence_number.wrapping_add(1),
            "each sent packet is seen once, in sequence order"
        );
    }
    let alice_ssrc = sent[0].ssrc;
    let received: Vec<&RtpTapRecord> = bob_records
        .iter()
        .filter(|r| r.direction == RtpTapDirection::Receive && r.ssrc == alice_ssrc)
        .collect();
    let mut seen = std::collections::HashSet::new();
    for record in &received {
        assert!(
            seen.insert(record.sequence_number),
            "bob's tap saw sequence {} twice",
            record.sequence_number
        );
        assert_eq!(record.srtp, srtp);
        let original = sent
            .iter()
            .find(|s| s.sequence_number == record.sequence_number)
            .expect("bob received a packet alice's interceptor saw");
        assert_eq!(record.payload, original.payload, "plaintext on both sides");
        assert_eq!(original.srtp, srtp);
    }
    assert!(
        received.len() >= sent.len() * 9 / 10,
        "bob's tap saw {} of {} packets",
        received.len(),
        sent.len()
    );
    // Bob's own stream reached Alice's receive tap too.
    assert!(alice_records
        .iter()
        .any(|r| r.direction == RtpTapDirection::Receive));

    alice_handle.hangup().await.ok();
    drop(alice);
    tokio::time::sleep(Duration::from_millis(200)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rtp_taps_see_every_packet_of_a_plain_rtp_call() {
    run(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rtp_taps_see_plaintext_packets_of_an_srtp_call() {
    run(true).await;
}
