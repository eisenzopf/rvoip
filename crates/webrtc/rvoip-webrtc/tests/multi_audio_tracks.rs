//! Several local audio tracks on one peer connection.
//!
//! The offerer adds two tracks next to its primary audio track, renegotiates,
//! and sends a different payload on each. The answerer must see each one as
//! its own remote track, keyed by the stream id the offerer chose.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use rvoip_core::capability::CodecInfo;
use rvoip_core::ids::StreamId;
use rvoip_core::stream::{MediaFrame, MediaStream, StreamKind};
use rvoip_webrtc::config::WebRtcConfig;
use rvoip_webrtc::media::from_tracks;
use rvoip_webrtc::peer::{connect_loopback, RvoipPeerConnection};
use webrtc::media_stream::track_remote::TrackRemote;

const OPUS_PT: u8 = 111;

fn opus() -> CodecInfo {
    CodecInfo {
        name: "opus".into(),
        clock_rate_hz: 48_000,
        channels: 2,
        fmtp: None,
        payload_type: None,
    }
}

// Two distinct, valid Opus frames (TOC 0xF8/0xF0, 20 ms) so the receiver can
// tell the tracks apart by payload.
const PAYLOAD_A: &[u8] = &[0xF8, 0xFF, 0xFE];
const PAYLOAD_B: &[u8] = &[0xF0, 0xAA, 0x55, 0x01];

async fn renegotiate(offerer: &Arc<RvoipPeerConnection>, answerer: &Arc<RvoipPeerConnection>) {
    let offer = offerer.renegotiate_as_offerer().await.expect("re-offer");
    let answer = answerer
        .renegotiate_as_answerer(&offer)
        .await
        .expect("re-answer");
    offerer.set_remote_answer(&answer).await.expect("answer");
}

#[tokio::test]
async fn two_additional_audio_tracks_reach_the_peer_as_separate_tracks() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = WebRtcConfig::loopback();
    let (offerer, answerer) = connect_loopback(&config).await.expect("loopback");

    let primary_ssrc = offerer.local_audio_ssrc().expect("primary ssrc");
    let a = offerer
        .add_local_audio_track_with_id("publisher-a", opus())
        .await
        .expect("track a");
    let b = offerer
        .add_local_audio_track_with_id("publisher-b", opus())
        .await
        .expect("track b");
    assert_ne!(a.ssrc, b.ssrc);
    assert_ne!(a.ssrc, primary_ssrc);
    assert_ne!(b.ssrc, primary_ssrc);
    assert_eq!(
        offerer
            .local_audio_tracks()
            .iter()
            .map(|t| t.stream_id.as_str())
            .collect::<Vec<_>>(),
        ["publisher-a", "publisher-b"]
    );
    // The primary track is unchanged by the additions.
    assert_eq!(offerer.local_audio_ssrc(), Some(primary_ssrc));

    // Duplicate ids are refused.
    assert!(offerer
        .add_local_audio_track_with_id("publisher-a", opus())
        .await
        .is_err());

    renegotiate(&offerer, &answerer).await;

    let mid_a = offerer
        .local_audio_mid_with_id("publisher-a")
        .await
        .expect("mid a");
    let mid_b = offerer
        .local_audio_mid_with_id("publisher-b")
        .await
        .expect("mid b");
    assert_ne!(mid_a, mid_b);
    assert_eq!(offerer.local_audio_mid_with_id("missing").await, None);

    let stream_a = from_tracks(
        StreamId::new(),
        opus(),
        a.track.clone(),
        a.ssrc,
        OPUS_PT,
        None,
    );
    let stream_b = from_tracks(
        StreamId::new(),
        opus(),
        b.track.clone(),
        b.ssrc,
        OPUS_PT,
        None,
    );

    // Send on both tracks until the answerer has seen a remote track for each
    // stream id. The primary track sends nothing, so it never shows up.
    let mut remotes: HashMap<String, Arc<dyn TrackRemote>> = HashMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut ts = 0u32;
    while remotes.len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "answerer saw only {:?}",
            remotes.keys().collect::<Vec<_>>()
        );
        ts += 960;
        for (stream, payload) in [(&stream_a, PAYLOAD_A), (&stream_b, PAYLOAD_B)] {
            stream
                .frames_out()
                .send(MediaFrame {
                    stream_id: stream.id(),
                    kind: StreamKind::Audio,
                    payload: Bytes::from_static(payload),
                    timestamp_rtp: ts,
                    captured_at: chrono::Utc::now(),
                    payload_type: None,
                })
                .await
                .expect("send");
        }
        while let Some(track) = answerer.try_recv_remote_track().await {
            remotes.insert(track.stream_id().await.to_string(), track);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let answer_local = answerer.local_audio_track().expect("answerer track");
    let answer_ssrc = answerer.local_audio_ssrc().expect("answerer ssrc");
    for (stream_id, expected, source) in [
        ("publisher-a", PAYLOAD_A, &stream_a),
        ("publisher-b", PAYLOAD_B, &stream_b),
    ] {
        let remote = remotes.get(stream_id).cloned().expect("remote track");
        let inbound = from_tracks(
            StreamId::new(),
            opus(),
            answer_local.clone(),
            answer_ssrc,
            OPUS_PT,
            Some(remote),
        );
        let mut frames = inbound.try_frames_in().expect("frames in");
        let frame = loop {
            ts += 960;
            source
                .frames_out()
                .send(MediaFrame {
                    stream_id: source.id(),
                    kind: StreamKind::Audio,
                    payload: Bytes::from_static(expected),
                    timestamp_rtp: ts,
                    captured_at: chrono::Utc::now(),
                    payload_type: None,
                })
                .await
                .expect("send");
            if let Ok(Some(frame)) =
                tokio::time::timeout(Duration::from_millis(200), frames.recv()).await
            {
                break frame;
            }
            assert!(tokio::time::Instant::now() < deadline + Duration::from_secs(5));
        };
        assert_eq!(&frame.payload[..], expected, "payload for {stream_id}");
        inbound.close().await.ok();
    }

    // Removing a track forgets it.
    assert!(offerer
        .remove_local_audio_track_with_id("publisher-b")
        .await
        .expect("remove"));
    assert!(offerer.local_audio_track_with_id("publisher-b").is_none());
    assert!(!offerer
        .remove_local_audio_track_with_id("publisher-b")
        .await
        .expect("second remove"));

    stream_a.close().await.ok();
    stream_b.close().await.ok();
    offerer.close().await.ok();
    answerer.close().await.ok();
}

#[tokio::test]
async fn additional_audio_track_needs_the_primary_track_first() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = WebRtcConfig::loopback();
    let peer = RvoipPeerConnection::new(&config, rvoip_webrtc::peer::PeerRole::Offerer)
        .await
        .expect("peer");
    assert!(peer
        .add_local_audio_track_with_id("publisher-a", opus())
        .await
        .is_err());
    peer.add_local_audio_track().await.expect("primary");
    let pcmx = CodecInfo {
        name: "nonexistent".into(),
        ..opus()
    };
    assert!(peer
        .add_local_audio_track_with_id("publisher-a", pcmx)
        .await
        .is_err());
    assert!(peer
        .add_local_audio_track_with_id("", opus())
        .await
        .is_err());
    peer.add_local_audio_track_with_id("publisher-a", opus())
        .await
        .expect("after primary");
    peer.close().await.ok();
}

/// The side that answered the first offer adds a track and re-offers; the
/// side that made the first offer answers. This is how a server adds a
/// track toward a browser that opened the call.
#[tokio::test]
async fn answerer_adds_a_track_and_re_offers() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = WebRtcConfig::loopback();
    let (browser, server) = connect_loopback(&config).await.expect("loopback");

    // The first-offer roles still guard the role-specific helpers.
    assert!(server.renegotiate_as_offerer().await.is_err());

    let track = server
        .add_local_audio_track_with_id("subscriber-7", opus())
        .await
        .expect("track");
    let offer = server.create_renegotiation_offer().await.expect("re-offer");
    // A second offer while this one is pending is refused.
    assert!(server.create_renegotiation_offer().await.is_err());
    let mid = server
        .local_audio_mid_with_id("subscriber-7")
        .await
        .expect("mid assigned by the offer");
    let section = offer
        .split("m=")
        .find(|section| section.contains(&format!("a=mid:{mid}\r\n")))
        .expect("offer has the new section");
    assert!(section.contains("a=sendonly"), "{section}");
    assert!(
        section.contains(&format!("a=ssrc:{} ", track.ssrc)),
        "{section}"
    );

    let answer = browser
        .answer_renegotiation_offer(&offer)
        .await
        .expect("browser answers");
    server
        .set_remote_answer(&answer)
        .await
        .expect("apply answer");
    assert!(server.signaling_is_stable().await);
    assert!(browser.signaling_is_stable().await);

    let stream = from_tracks(
        StreamId::new(),
        opus(),
        track.track.clone(),
        track.ssrc,
        OPUS_PT,
        None,
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let remote = loop {
        assert!(tokio::time::Instant::now() < deadline, "no remote track");
        stream
            .frames_out()
            .send(MediaFrame {
                stream_id: stream.id(),
                kind: StreamKind::Audio,
                payload: Bytes::from_static(PAYLOAD_B),
                timestamp_rtp: 960,
                captured_at: chrono::Utc::now(),
                payload_type: None,
            })
            .await
            .expect("send");
        if let Some(track) = browser.try_recv_remote_track().await {
            if track.stream_id().await == "subscriber-7" {
                break track;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(remote.ssrcs().await.contains(&track.ssrc));

    // An unanswered re-offer can be rolled back.
    server
        .add_local_audio_track_with_id("subscriber-8", opus())
        .await
        .expect("second track");
    server.create_renegotiation_offer().await.expect("offer");
    server.rollback_local().await.expect("rollback");
    assert!(server.signaling_is_stable().await);

    stream.close().await.ok();
    browser.close().await.ok();
    server.close().await.ok();
}

/// The lines of the media section whose `a=mid` is `mid`.
fn section<'a>(sdp: &'a str, mid: &str) -> Vec<&'a str> {
    let mid_line = format!("a=mid:{mid}");
    sdp.split("\nm=")
        .find(|section| section.lines().any(|line| line.trim() == mid_line))
        .map(|section| section.lines().map(str::trim).collect())
        .unwrap_or_default()
}

async fn renegotiate_offer(
    offerer: &Arc<RvoipPeerConnection>,
    answerer: &Arc<RvoipPeerConnection>,
) -> String {
    let offer = offerer.renegotiate_as_offerer().await.expect("re-offer");
    let answer = answerer
        .renegotiate_as_answerer(&offer)
        .await
        .expect("re-answer");
    offerer.set_remote_answer(&answer).await.expect("answer");
    offer
}

#[tokio::test]
async fn a_track_added_after_a_removal_reuses_the_freed_section() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = WebRtcConfig::loopback();
    let (offerer, answerer) = connect_loopback(&config).await.expect("loopback");

    offerer
        .add_local_audio_track_with_id("publisher-a", opus())
        .await
        .expect("track a");
    let first = renegotiate_offer(&offerer, &answerer).await;
    let sections = first.matches("\nm=").count();
    let mid = offerer
        .local_audio_mid_with_id("publisher-a")
        .await
        .expect("mid a");

    assert!(offerer
        .remove_local_audio_track_with_id("publisher-a")
        .await
        .expect("remove"));
    let removed = renegotiate_offer(&offerer, &answerer).await;
    assert!(
        section(&removed, &mid).contains(&"a=inactive"),
        "removed section must be inactive: {:?}",
        section(&removed, &mid)
    );

    // Churn: add and remove several times. The section count must not grow
    // and each new track lands on the freed section.
    for round in 0..3 {
        let id = format!("publisher-{round}");
        let track = offerer
            .add_local_audio_track_with_id(id.clone(), opus())
            .await
            .expect("re-add");
        let offer = renegotiate_offer(&offerer, &answerer).await;
        assert_eq!(offer.matches("\nm=").count(), sections, "round {round}");
        assert_eq!(
            offerer.local_audio_mid_with_id(&id).await.as_deref(),
            Some(mid.as_str()),
            "round {round}"
        );
        let lines = section(&offer, &mid);
        assert!(lines.contains(&"a=sendonly"), "round {round}: {lines:?}");
        let ssrc = format!("a=ssrc:{} ", track.ssrc);
        assert!(
            lines.iter().any(|line| line.starts_with(&ssrc)),
            "round {round}: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with(&format!("a=msid:{id} "))),
            "round {round}: {lines:?}"
        );
        assert!(offerer
            .remove_local_audio_track_with_id(&id)
            .await
            .expect("remove"));
        renegotiate_offer(&offerer, &answerer).await;
    }

    offerer.close().await.ok();
    answerer.close().await.ok();
}

#[tokio::test]
async fn concurrent_adds_with_one_id_yield_one_track() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = WebRtcConfig::loopback();
    let (offerer, answerer) = connect_loopback(&config).await.expect("loopback");

    let attempts: Vec<_> = (0..8)
        .map(|_| {
            let offerer = Arc::clone(&offerer);
            tokio::spawn(async move {
                offerer
                    .add_local_audio_track_with_id("publisher-race", opus())
                    .await
            })
        })
        .collect();
    let mut won = 0;
    for attempt in attempts {
        if attempt.await.expect("join").is_ok() {
            won += 1;
        }
    }
    assert_eq!(won, 1, "exactly one concurrent add may win the id");
    assert_eq!(offerer.local_audio_tracks().len(), 1);
    let offer = renegotiate_offer(&offerer, &answerer).await;
    assert_eq!(
        offer.matches("a=msid:publisher-race ").count(),
        1,
        "one section for the id: {offer}"
    );

    offerer.close().await.ok();
    answerer.close().await.ok();
}
