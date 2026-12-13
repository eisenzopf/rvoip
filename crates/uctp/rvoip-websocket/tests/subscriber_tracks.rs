//! Subscriber tracks on the WebSocket+WebRTC fallback.
//!
//! A browser-style client connects over WebSocket and opens its WebRTC media
//! with its own offer. Two publishers' Streams are then fanned out to it. The
//! server must give each publisher its own track: re-offer, take the client's
//! answer, announce `subscriber-track` with the track's `mid`, `ssrc` and
//! `stream_local_id`, and carry each publisher's media on its own track.
//!
//! A client that only acks the re-offer keeps receiving on its primary track.

#![cfg(feature = "media-webrtc")]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use chrono::Utc;
use rvoip_auth_core::bearer_stub;
use rvoip_core::adapter::ConnectionAdapter;
use rvoip_core::capability::CodecInfo;
use rvoip_core::events::Event;
use rvoip_core::ids::{ConnectionId, SessionId, StreamId};
use rvoip_core::stream::{MediaFrame, MediaStream, StreamKind};
use rvoip_core::{Config, Orchestrator};
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::{
    auth,
    connection::{
        ConnectionAnswer, ConnectionOffer, ConnectionUpdate, StreamOffer, WebRtcSubstrateSetup,
    },
    session::SessionInvite,
    stream::StreamOpened,
};
use rvoip_uctp::types::MessageType;
use rvoip_webrtc::media::from_tracks;
use rvoip_webrtc::peer::RvoipPeerConnection;
use rvoip_websocket::{UctpWsAdapter, UctpWsClient, UctpWsConfig, WebRtcMediaBridge};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use url::Url;

const SID: &str = "sess_subscriber_tracks";
const WIRE_CONNID: &str = "conn_subscriber_tracks";

fn opus() -> CodecInfo {
    CodecInfo {
        name: "opus".into(),
        clock_rate_hz: 48_000,
        channels: 2,
        fmtp: None,
        payload_type: None,
    }
}

fn envelope(msg_type: MessageType, payload: serde_json::Value) -> UctpEnvelope {
    UctpEnvelope {
        v: 1,
        msg_type,
        id: format!("env_{}", uuid::Uuid::new_v4().simple()),
        ts: Utc::now(),
        cid: None,
        sid: None,
        connid: None,
        in_reply_to: None,
        payload,
        signature: None,
    }
}

/// What the client saw from the server's subscriber-track exchange.
#[derive(Debug, Clone)]
enum Seen {
    ReOffer,
    Opened {
        stream_local_id: u16,
    },
    Track {
        publisher_stream: String,
        mid: String,
        ssrc: u32,
        stream_local_id: u16,
    },
}

struct Harness {
    orchestrator: Arc<Orchestrator>,
    connection: ConnectionId,
    peer: Arc<RvoipPeerConnection>,
    seen: mpsc::Receiver<Seen>,
    _bridge: Arc<WebRtcMediaBridge>,
    _adapter: Arc<UctpWsAdapter>,
}

/// How the client replies to a server re-offer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReOffers {
    /// Answer with SDP, as the spec asks.
    Answer,
    /// Ack without SDP, like a client from before subscriber tracks.
    AckOnly,
    /// Never reply.
    Ignore,
}

/// Start a server, connect a browser-style client, and complete its first
/// offer/answer. `re_offers` says how the client treats server re-offers.
async fn connect(re_offers: ReOffers) -> Harness {
    let _ = tracing_subscriber::fmt::try_init();
    let _ = rustls::crypto::ring::default_provider().install_default();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let adapter = UctpWsAdapter::new(
        UctpWsConfig::new(listener, bearer_stub()).with_webrtc_subscriber_tracks(),
    )
    .await
    .expect("adapter");
    let orchestrator = Orchestrator::new(Config::default());
    orchestrator
        .register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register");
    let mut events = orchestrator.subscribe_events();

    let client = UctpWsClient::connect(&Url::parse(&format!("ws://{addr}")).unwrap())
        .await
        .expect("client");
    let mut inbound = client.take_inbound().expect("inbound");
    client
        .send(envelope(
            MessageType::AuthHello,
            serde_json::to_value(auth::AuthHello {
                device: auth::Device {
                    id: "dev_subscriber".into(),
                    kind: "browser".into(),
                    platform: "test".into(),
                    sdk_version: "subscriber-tracks/0.1".into(),
                },
                auth_methods: vec!["bearer".into()],
                capabilities: serde_json::Value::Object(Default::default()),
            })
            .unwrap(),
        ))
        .await
        .expect("hello");
    let challenge = inbound.recv().await.expect("challenge");
    assert_eq!(challenge.msg_type, MessageType::AuthChallenge);
    let mut response = envelope(
        MessageType::AuthResponse,
        serde_json::to_value(auth::AuthResponse {
            method: "bearer".into(),
            credential: "test-token".into(),
            actor_token: None,
        })
        .unwrap(),
    );
    response.in_reply_to = Some(challenge.id);
    client.send(response).await.expect("auth response");
    assert_eq!(
        inbound.recv().await.expect("session").msg_type,
        MessageType::AuthSession
    );

    let mut invite = envelope(
        MessageType::SessionInvite,
        serde_json::to_value(SessionInvite {
            from: "part_subscriber".into(),
            to: vec!["part_server".into()],
            medium: "voice".into(),
            intent: "synchronous-engagement".into(),
            capabilities_offer: serde_json::Value::Object(Default::default()),
        })
        .unwrap(),
    );
    invite.cid = Some(format!("conv_{SID}"));
    invite.sid = Some(SID.into());
    client.send(invite).await.expect("invite");
    let connection = loop {
        if let Ok(Ok(Event::ConnectionInbound { connection_id, .. })) =
            tokio::time::timeout(Duration::from_secs(5), events.recv()).await
        {
            break connection_id;
        }
    };

    let bridge = Arc::new(WebRtcMediaBridge::new_offerer().await.expect("bridge"));
    let offer = bridge.local_substrate_setup().await.expect("offer");
    let mut offer_env = envelope(
        MessageType::ConnectionOffer,
        serde_json::to_value(ConnectionOffer {
            by_participant: "part_subscriber".into(),
            substrate: "websocket+webrtc".into(),
            capabilities: serde_json::Value::Object(Default::default()),
            streams_offered: vec![StreamOffer {
                id: "strm_audio".into(),
                kind: "audio".into(),
                direction: "send-recv".into(),
                codec_preferences: vec!["opus".into()],
            }],
            substrate_setup: serde_json::to_value(offer).unwrap(),
        })
        .unwrap(),
    );
    offer_env.cid = Some(format!("conv_{SID}"));
    offer_env.sid = Some(SID.into());
    offer_env.connid = Some(WIRE_CONNID.into());
    client.send(offer_env).await.expect("offer");
    let answer = loop {
        let env = tokio::time::timeout(Duration::from_secs(10), inbound.recv())
            .await
            .expect("answer timeout")
            .expect("inbound closed");
        if env.msg_type == MessageType::ConnectionAnswer {
            break env;
        }
    };
    let answer: ConnectionAnswer = answer.decode_payload().expect("answer payload");
    let setup: WebRtcSubstrateSetup =
        serde_json::from_value(answer.substrate_setup).expect("answer SDP");
    bridge
        .set_remote_substrate_setup(setup)
        .await
        .expect("apply answer");
    let peer = Arc::clone(bridge.peer());
    peer.wait_connected(Duration::from_secs(15))
        .await
        .expect("client connected");
    // The server's media stream appears once its side is connected too.
    for _ in 0..200 {
        if !adapter
            .streams(connection.clone())
            .await
            .expect("streams")
            .is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The client's signaling loop: answer (or only ack) re-offers, ack
    // announcements, and report what it saw.
    let (seen_tx, seen) = mpsc::channel(32);
    let client_peer = Arc::clone(&peer);
    tokio::spawn(async move {
        while let Some(env) = inbound.recv().await {
            let reply = |msg_type, payload| {
                let mut reply = envelope(msg_type, payload);
                reply.sid = env.sid.clone();
                reply.connid = env.connid.clone();
                reply.in_reply_to = Some(env.id.clone());
                reply
            };
            match env.msg_type {
                MessageType::ConnectionUpdate => {
                    let update: ConnectionUpdate = env.decode_payload().expect("update");
                    match update.action.as_str() {
                        "renegotiate-media" => {
                            let _ = seen_tx.send(Seen::ReOffer).await;
                            match re_offers {
                                ReOffers::Answer => {}
                                ReOffers::AckOnly => {
                                    let _ = client
                                        .send(reply(MessageType::Ack, serde_json::json!({})))
                                        .await;
                                    continue;
                                }
                                ReOffers::Ignore => continue,
                            }
                            let offer: WebRtcSubstrateSetup =
                                serde_json::from_value(update.details["substrate_setup"].clone())
                                    .expect("re-offer SDP");
                            let sdp = client_peer
                                .answer_renegotiation_offer(&offer.sdp)
                                .await
                                .expect("answer re-offer");
                            let payload = serde_json::to_value(ConnectionUpdate {
                                action: "renegotiate-media".into(),
                                streams: Vec::new(),
                                codec_preferences: Vec::new(),
                                details: serde_json::json!({
                                    "substrate_setup": WebRtcSubstrateSetup::new(sdp),
                                }),
                            })
                            .unwrap();
                            let _ = client
                                .send(reply(MessageType::ConnectionUpdate, payload))
                                .await;
                        }
                        "subscriber-track" => {
                            assert_eq!(update.streams.len(), 1);
                            let _ = seen_tx
                                .send(Seen::Track {
                                    publisher_stream: update.streams[0].clone(),
                                    mid: update.details["mid"].as_str().unwrap().to_owned(),
                                    ssrc: update.details["ssrc"].as_u64().unwrap() as u32,
                                    stream_local_id: update.details["stream_local_id"]
                                        .as_u64()
                                        .unwrap()
                                        as u16,
                                })
                                .await;
                            let _ = client
                                .send(reply(MessageType::Ack, serde_json::json!({})))
                                .await;
                        }
                        _ => {}
                    }
                }
                MessageType::StreamOpened => {
                    let opened: StreamOpened = env.decode_payload().expect("stream.opened");
                    let _ = seen_tx
                        .send(Seen::Opened {
                            stream_local_id: opened.stream.stream_local_id,
                        })
                        .await;
                }
                _ => {}
            }
        }
    });

    Harness {
        orchestrator,
        connection,
        peer,
        seen,
        _bridge: bridge,
        _adapter: adapter,
    }
}

fn frame(payload: &'static [u8], timestamp: u32) -> MediaFrame {
    MediaFrame {
        stream_id: StreamId::new(),
        kind: StreamKind::Audio,
        payload: Bytes::from_static(payload),
        timestamp_rtp: timestamp,
        captured_at: Utc::now(),
        payload_type: None,
    }
}

// Distinct, valid 20 ms Opus frames per publisher.
const FROM_A: &[u8] = &[0xF8, 0xFF, 0xFE];
const FROM_B: &[u8] = &[0xF0, 0xAA, 0x55, 0x01];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_publishers_reach_a_websocket_subscriber_on_their_own_tracks() {
    let mut harness = connect(ReOffers::Answer).await;
    let orchestrator = Arc::clone(&harness.orchestrator);
    let sid = SessionId::new();
    let publishers = [
        (ConnectionId::new(), StreamId::new(), FROM_A),
        (ConnectionId::new(), StreamId::new(), FROM_B),
    ];
    for (publisher, stream, _) in &publishers {
        orchestrator.add_subscription(
            sid.clone(),
            harness.connection.clone(),
            publisher.clone(),
            stream.clone(),
        );
    }

    // Fan both publishers out until the client has both announcements.
    let mut tracks: HashMap<String, (String, u32, u16)> = HashMap::new();
    let mut opened = Vec::new();
    let mut re_offers = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut timestamp = 0u32;
    while tracks.len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "announcements so far: {tracks:?}"
        );
        timestamp += 960;
        for (publisher, stream, payload) in &publishers {
            orchestrator
                .fanout_frame(&sid, publisher, stream, frame(payload, timestamp))
                .await;
        }
        while let Ok(seen) = harness.seen.try_recv() {
            match seen {
                Seen::ReOffer => re_offers += 1,
                Seen::Opened { stream_local_id } => opened.push(stream_local_id),
                Seen::Track {
                    publisher_stream,
                    mid,
                    ssrc,
                    stream_local_id,
                } => {
                    tracks.insert(publisher_stream, (mid, ssrc, stream_local_id));
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(re_offers, 2, "one re-offer per subscribed publisher");
    let (mid_a, ssrc_a, local_a) = tracks[&publishers[0].1.to_string()].clone();
    let (mid_b, ssrc_b, local_b) = tracks[&publishers[1].1.to_string()].clone();
    assert_ne!(mid_a, mid_b);
    assert_ne!(ssrc_a, ssrc_b);
    assert_ne!(local_a, local_b);
    // Each announced handle was also announced by stream.opened.
    assert!(
        opened.contains(&local_a) && opened.contains(&local_b),
        "{opened:?}"
    );

    // Each announced SSRC carries exactly its publisher's media.
    let mut remotes = HashMap::new();
    let primary_local = harness.peer.local_audio_track().expect("client track");
    let primary_ssrc = harness.peer.local_audio_ssrc().expect("client ssrc");
    while remotes.len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "remote tracks missing"
        );
        timestamp += 960;
        for (publisher, stream, payload) in &publishers {
            orchestrator
                .fanout_frame(&sid, publisher, stream, frame(payload, timestamp))
                .await;
        }
        while let Some(track) = harness.peer.try_recv_remote_track().await {
            let ssrcs = track.ssrcs().await;
            for ssrc in [ssrc_a, ssrc_b] {
                if ssrcs.contains(&ssrc) {
                    remotes.insert(ssrc, track.clone());
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for (index, ssrc) in [ssrc_a, ssrc_b].into_iter().enumerate() {
        let (publisher, stream, expected) = &publishers[index];
        let inbound = from_tracks(
            StreamId::new(),
            opus(),
            primary_local.clone(),
            primary_ssrc,
            111,
            Some(remotes[&ssrc].clone()),
        );
        let mut frames = inbound.try_frames_in().expect("frames in");
        let frame_in = loop {
            assert!(tokio::time::Instant::now() < deadline, "no media on {ssrc}");
            timestamp += 960;
            for (other_publisher, other_stream, payload) in &publishers {
                orchestrator
                    .fanout_frame(
                        &sid,
                        other_publisher,
                        other_stream,
                        frame(payload, timestamp),
                    )
                    .await;
            }
            if let Ok(Some(frame)) =
                tokio::time::timeout(Duration::from_millis(100), frames.recv()).await
            {
                break frame;
            }
        };
        assert_eq!(
            &frame_in.payload[..],
            *expected,
            "track {ssrc} for publisher {publisher:?} stream {stream:?}"
        );
        inbound.close().await.ok();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_only_acks_keeps_the_primary_track() {
    let mut harness = connect(ReOffers::AckOnly).await;
    let orchestrator = Arc::clone(&harness.orchestrator);
    let sid = SessionId::new();
    let publisher = ConnectionId::new();
    let stream = StreamId::new();
    orchestrator.add_subscription(
        sid.clone(),
        harness.connection.clone(),
        publisher.clone(),
        stream.clone(),
    );

    let primary_local = harness.peer.local_audio_track().expect("client track");
    let primary_ssrc = harness.peer.local_audio_ssrc().expect("client ssrc");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut timestamp = 0u32;
    let remote = loop {
        assert!(tokio::time::Instant::now() < deadline, "no primary media");
        timestamp += 960;
        orchestrator
            .fanout_frame(&sid, &publisher, &stream, frame(FROM_A, timestamp))
            .await;
        if let Some(track) = harness.peer.try_recv_remote_track().await {
            break track;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let inbound = from_tracks(
        StreamId::new(),
        opus(),
        primary_local,
        primary_ssrc,
        111,
        Some(remote),
    );
    let mut frames = inbound.try_frames_in().expect("frames in");
    let frame_in = loop {
        assert!(tokio::time::Instant::now() < deadline, "no primary media");
        timestamp += 960;
        orchestrator
            .fanout_frame(&sid, &publisher, &stream, frame(FROM_A, timestamp))
            .await;
        if let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(100), frames.recv()).await
        {
            break frame;
        }
    };
    assert_eq!(&frame_in.payload[..], FROM_A);

    let mut seen = Vec::new();
    while let Ok(event) = harness.seen.try_recv() {
        seen.push(event);
    }
    assert_eq!(
        seen.iter()
            .filter(|event| matches!(event, Seen::ReOffer))
            .count(),
        1,
        "one re-offer, then no more: {seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, Seen::Track { .. } | Seen::Opened { .. })),
        "nothing announced without an answer: {seen:?}"
    );
    inbound.close().await.ok();
}

/// The client's primary remote track, once media has arrived on it.
type PrimaryRx = Option<(
    Arc<rvoip_webrtc::media::WebRtcMediaStream>,
    mpsc::Receiver<MediaFrame>,
)>;

/// Fan `payload` out from `publisher` until it arrives on the client's
/// primary remote track. Frames with other payloads are skipped.
async fn primary_media_arrives(
    harness: &Harness,
    primary: &mut PrimaryRx,
    sid: &SessionId,
    publisher: &ConnectionId,
    stream: &StreamId,
    payload: &'static [u8],
) {
    let orchestrator = Arc::clone(&harness.orchestrator);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut timestamp = 0u32;
    if primary.is_none() {
        let remote = loop {
            assert!(tokio::time::Instant::now() < deadline, "no primary media");
            timestamp += 960;
            orchestrator
                .fanout_frame(sid, publisher, stream, frame(payload, timestamp))
                .await;
            if let Some(track) = harness.peer.try_recv_remote_track().await {
                break track;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let inbound = from_tracks(
            StreamId::new(),
            opus(),
            harness.peer.local_audio_track().expect("client track"),
            harness.peer.local_audio_ssrc().expect("client ssrc"),
            111,
            Some(remote),
        );
        let frames = inbound.try_frames_in().expect("frames in");
        *primary = Some((inbound, frames));
    }
    let (_, frames) = primary.as_mut().expect("primary receiver");
    loop {
        assert!(tokio::time::Instant::now() < deadline, "no primary media");
        timestamp += 960;
        orchestrator
            .fanout_frame(sid, publisher, stream, frame(payload, timestamp))
            .await;
        if let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(100), frames.recv()).await
        {
            if &frame.payload[..] == payload {
                break;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_never_answers_is_asked_once() {
    let mut harness = connect(ReOffers::Ignore).await;
    let orchestrator = Arc::clone(&harness.orchestrator);
    let sid = SessionId::new();
    let (publisher_a, stream_a) = (ConnectionId::new(), StreamId::new());
    let (publisher_b, stream_b) = (ConnectionId::new(), StreamId::new());
    for (publisher, stream) in [(&publisher_a, &stream_a), (&publisher_b, &stream_b)] {
        orchestrator.add_subscription(
            sid.clone(),
            harness.connection.clone(),
            publisher.clone(),
            stream.clone(),
        );
    }

    // The first publisher triggers a re-offer the client ignores; after the
    // timeout its media falls back to the primary track.
    let mut primary = None;
    primary_media_arrives(
        &harness,
        &mut primary,
        &sid,
        &publisher_a,
        &stream_a,
        FROM_A,
    )
    .await;
    // A later publisher must not wait out the timeout again: no re-offer,
    // and its media reaches the primary track right away.
    let started = tokio::time::Instant::now();
    primary_media_arrives(
        &harness,
        &mut primary,
        &sid,
        &publisher_b,
        &stream_b,
        FROM_B,
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "second publisher waited {:?}",
        started.elapsed()
    );

    let mut seen = Vec::new();
    while let Ok(event) = harness.seen.try_recv() {
        seen.push(event);
    }
    assert_eq!(
        seen.iter()
            .filter(|event| matches!(event, Seen::ReOffer))
            .count(),
        1,
        "one re-offer, then no more: {seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|event| matches!(event, Seen::Track { .. } | Seen::Opened { .. })),
        "nothing announced without an answer: {seen:?}"
    );
}
