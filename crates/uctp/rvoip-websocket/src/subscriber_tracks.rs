//! Subscriber tracks on the WebSocket+WebRTC fallback.
//!
//! On QUIC and WebTransport a subscriber tells publishers apart by the
//! `stream_local_id` in each datagram. Here media rides WebRTC, so each
//! subscribed publisher Stream gets its own send-only audio track on the
//! subscriber's PeerConnection. The exchange follows
//! CONVERSATION_PROTOCOL.md "Subscriber tracks on WebSocket+WebRTC":
//!
//! 1. the server adds the track and re-offers with `connection.update`
//!    `renegotiate-media` carrying the SDP offer;
//! 2. the client answers with a correlated `connection.update`
//!    `renegotiate-media` carrying its SDP answer;
//! 3. the server announces `connection.update` `subscriber-track` with the
//!    track's `mid`, `ssrc` and `stream_local_id`, and only then forwards
//!    media on it.
//!
//! A client that acks the re-offer without an answer does not support
//! subscriber tracks. The server rolls the offer back, stops re-offering on
//! that Connection, and keeps the behaviour it had before subscriber tracks
//! existed: the Stream's media goes to the Connection's primary audio
//! track. A client that does not answer in time is treated the same way, so
//! later publishers do not each wait out the timeout again.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rvoip_core::capability::CodecInfo;
use rvoip_core::connection::Direction;
use rvoip_core::error::{Result as RvoipResult, RvoipError};
use rvoip_core::ids::{ConnectionId, StreamId};
use rvoip_core::stream::{MediaFrame, MediaStream, QualitySnapshot, StreamKind};
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads;
use rvoip_uctp::payloads::connection::WebRtcSubstrateSetup;
use rvoip_uctp::types::MessageType;
use rvoip_webrtc::media::{from_tracks, WebRtcMediaStream};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::adapter::Route;
use crate::media_bridge::WebRtcMediaBridge;

/// How long the server waits for the client's answer to a re-offer, and for
/// the first negotiation to finish before it re-offers.
const RENEGOTIATION_TIMEOUT: Duration = Duration::from_secs(10);
const FRAME_QUEUE: usize = 64;

/// Per-Connection subscriber-track state: one renegotiation at a time, and
/// whether the client turned subscriber tracks down.
#[derive(Default)]
pub(crate) struct SubscriberTrackRoute {
    renegotiation: tokio::sync::Mutex<()>,
    unsupported: AtomicBool,
}

impl SubscriberTrackRoute {
    pub(crate) fn unsupported(&self) -> bool {
        self.unsupported.load(Ordering::Acquire)
    }
}

enum Target {
    /// Negotiation is under way; frames are dropped.
    Pending,
    /// The track is announced; frames go to it.
    Track(Arc<WebRtcMediaStream>),
    /// The client has no subscriber tracks; frames go to the Connection's
    /// primary audio stream, as before subscriber tracks existed.
    Primary,
    Closed,
}

struct Shared {
    target: Mutex<Target>,
    route: Route,
    bridge: Arc<WebRtcMediaBridge>,
    tracks: Arc<SubscriberTrackRoute>,
    track_id: String,
    local_id: u16,
    publisher_stream: StreamId,
}

/// A subscriber-side stream carrying one publisher Stream to a WebSocket
/// subscriber. Fan-out writes frames into it; they reach the subscriber on
/// the Stream's own WebRTC track once that is negotiated and announced.
pub(crate) struct SubscriberTrackStream {
    id: StreamId,
    kind: StreamKind,
    codec: CodecInfo,
    out_tx: mpsc::Sender<MediaFrame>,
    shared: Arc<Shared>,
}

/// The payload type the answer accepted for `codec` in the section `mid`.
fn negotiated_payload_type(answer: &str, mid: &str, codec: &CodecInfo) -> Option<u8> {
    let mid_line = format!("a=mid:{mid}");
    let section = answer
        .split("\nm=")
        .find(|section| section.lines().any(|line| line.trim() == mid_line))?;
    let mut lines = section.lines();
    // `audio <port> <proto> <pt> <pt> ...`: the payload types offered here.
    let formats: Vec<&str> = lines
        .next()?
        .trim()
        .trim_start_matches("m=")
        .split_whitespace()
        .skip(3)
        .collect();
    section.lines().find_map(|line| {
        let (pt, encoding) = line.trim().strip_prefix("a=rtpmap:")?.split_once(' ')?;
        if !formats.contains(&pt) {
            return None;
        }
        let mut parts = encoding.split('/');
        let name = parts.next()?;
        let rate: u32 = parts.next()?.parse().ok()?;
        (name.eq_ignore_ascii_case(&codec.name) && rate == codec.clock_rate_hz)
            .then(|| pt.parse().ok())
            .flatten()
    })
}

/// Why a subscriber track was not set up.
struct Failure {
    reason: &'static str,
    /// The `stream_local_id` went out in `stream.opened`, so it must not
    /// be reused.
    id_sent: bool,
}

impl From<&'static str> for Failure {
    fn from(reason: &'static str) -> Self {
        Self {
            reason,
            id_sent: false,
        }
    }
}

/// Start a subscriber track toward `subscriber`. Returns at once; the
/// re-offer, answer and announcement run in the background.
pub(crate) fn start(
    subscriber: ConnectionId,
    route: Route,
    bridge: Arc<WebRtcMediaBridge>,
    tracks: Arc<SubscriberTrackRoute>,
    publisher_stream: StreamId,
    kind: StreamKind,
    codec: CodecInfo,
    local_id: u16,
) -> Arc<SubscriberTrackStream> {
    let id = StreamId::new();
    let (out_tx, out_rx) = mpsc::channel(FRAME_QUEUE);
    let shared = Arc::new(Shared {
        target: Mutex::new(Target::Pending),
        route,
        bridge,
        tracks,
        track_id: format!("rvoip-sub-{local_id}"),
        local_id,
        publisher_stream,
    });
    let stream = Arc::new(SubscriberTrackStream {
        id: id.clone(),
        kind,
        codec: codec.clone(),
        out_tx,
        shared: Arc::clone(&shared),
    });
    tokio::spawn(pump(Arc::clone(&shared), out_rx));
    tokio::spawn(async move {
        let outcome = add_track(&shared, &id, kind, codec).await;
        let mut target = shared.target.lock();
        match outcome {
            Ok(media) => {
                if matches!(*target, Target::Closed) {
                    drop(target);
                    // Closed while negotiating: undo the track.
                    tokio::spawn(remove_track(Arc::clone(&shared), Some(media)));
                } else {
                    *target = Target::Track(media);
                }
            }
            Err(failure) => {
                debug!(
                    ?subscriber,
                    reason = failure.reason,
                    "rvoip-websocket: subscriber track not added; using the primary track"
                );
                if !failure.id_sent {
                    shared
                        .route
                        .coordinator
                        .release_stream_local_id(shared.local_id);
                }
                if !matches!(*target, Target::Closed) {
                    *target = Target::Primary;
                }
            }
        }
    });
    stream
}

async fn pump(shared: Arc<Shared>, mut frames: mpsc::Receiver<MediaFrame>) {
    while let Some(frame) = frames.recv().await {
        let sink = {
            let target = shared.target.lock();
            match &*target {
                Target::Pending => continue,
                Target::Closed => return,
                Target::Track(media) => media.frames_out(),
                Target::Primary => {
                    let Some(primary) = shared
                        .route
                        .streams
                        .iter()
                        .map(|entry| Arc::clone(entry.value()))
                        .find(|stream| stream.kind() == frame.kind)
                    else {
                        continue;
                    };
                    match primary.try_frames_out() {
                        Ok(sender) => sender,
                        Err(_) => continue,
                    }
                }
            }
        };
        // Fan-out never blocks on one subscriber.
        let _ = sink.try_send(frame);
    }
}

fn wire_connection(route: &Route) -> Result<String, &'static str> {
    rvoip_uctp::adapter_helpers::require_bound_wire_connection(&route.binding)
        .map(|id| id.to_string())
        .map_err(|_| "connection has no bound wire id")
}

/// Re-offer, apply the client's answer, and return the answer SDP.
async fn renegotiate(shared: &Shared) -> Result<String, &'static str> {
    let peer = shared.bridge.peer();
    let offer = peer
        .create_renegotiation_offer()
        .await
        .map_err(|_| "re-offer failed")?;
    let connid = wire_connection(&shared.route)?;
    let request = UctpEnvelope::new(
        MessageType::ConnectionUpdate,
        serde_json::to_value(payloads::connection::ConnectionUpdate {
            action: "renegotiate-media".into(),
            streams: Vec::new(),
            codec_preferences: Vec::new(),
            details: serde_json::json!({
                "substrate_setup": WebRtcSubstrateSetup::new(offer),
            }),
        })
        .map_err(|_| "encode re-offer")?,
    )
    .with_sid(shared.route.sid.clone())
    .with_connid(connid);
    let reply = rvoip_uctp::substrate::send_and_wait(
        &shared.route.out_tx,
        shared.route.pending.as_ref(),
        request,
        RENEGOTIATION_TIMEOUT,
    )
    .await;
    let answer = match reply {
        Ok(reply) if reply.msg_type == MessageType::ConnectionUpdate => reply
            .decode_payload::<payloads::connection::ConnectionUpdate>()
            .ok()
            .and_then(|update| update.details.get("substrate_setup").cloned())
            .and_then(|setup| serde_json::from_value::<WebRtcSubstrateSetup>(setup).ok()),
        Ok(reply) if reply.msg_type == MessageType::Error => {
            let _ = peer.rollback_local().await;
            return Err("client refused the re-offer");
        }
        Ok(_) => None,
        Err(_) => {
            // A client that does not answer in time is not asked again:
            // otherwise every later publisher would wait out the timeout.
            let _ = peer.rollback_local().await;
            shared.tracks.unsupported.store(true, Ordering::Release);
            return Err("no reply to the re-offer");
        }
    };
    let Some(answer) = answer.filter(|setup| setup.kind == "websocket+webrtc") else {
        // A plain ack (or a codec-only reply): the client does not
        // implement server-initiated renegotiation.
        let _ = peer.rollback_local().await;
        shared.tracks.unsupported.store(true, Ordering::Release);
        return Err("client does not support subscriber tracks");
    };
    if peer.set_remote_answer(&answer.sdp).await.is_err() {
        let _ = peer.rollback_local().await;
        return Err("client answer could not be applied");
    }
    Ok(answer.sdp)
}

async fn announce(
    shared: &Shared,
    mid: &str,
    ssrc: u32,
    removed: bool,
) -> Result<(), &'static str> {
    let mut details = serde_json::json!({
        "mid": mid,
        "ssrc": ssrc,
        "stream_local_id": shared.local_id,
    });
    if removed {
        details["removed"] = serde_json::Value::Bool(true);
    }
    let envelope = UctpEnvelope::new(
        MessageType::ConnectionUpdate,
        serde_json::to_value(payloads::connection::ConnectionUpdate {
            action: "subscriber-track".into(),
            streams: vec![shared.publisher_stream.to_string()],
            codec_preferences: Vec::new(),
            details,
        })
        .map_err(|_| "encode announcement")?,
    )
    .with_sid(shared.route.sid.clone())
    .with_connid(wire_connection(&shared.route)?);
    shared
        .route
        .out_tx
        .send(envelope)
        .await
        .map_err(|_| "signaling closed")
}

async fn add_track(
    shared: &Arc<Shared>,
    id: &StreamId,
    kind: StreamKind,
    codec: CodecInfo,
) -> Result<Arc<WebRtcMediaStream>, Failure> {
    if kind != StreamKind::Audio {
        return Err("only audio subscriber tracks are supported".into());
    }
    let _turn = shared.tracks.renegotiation.lock().await;
    if shared.tracks.unsupported() {
        return Err("client does not support subscriber tracks".into());
    }
    let peer = shared.bridge.peer();
    // The browser's own offer/answer must finish before the server offers.
    // Waiting is bounded once per Connection: on timeout the Connection is
    // marked so later publishers fall back at once.
    if peer.wait_connected(RENEGOTIATION_TIMEOUT).await.is_err() {
        shared.tracks.unsupported.store(true, Ordering::Release);
        return Err("connection never came up".into());
    }
    let deadline = tokio::time::Instant::now() + RENEGOTIATION_TIMEOUT;
    while !peer.signaling_is_stable().await {
        if tokio::time::Instant::now() >= deadline {
            shared.tracks.unsupported.store(true, Ordering::Release);
            return Err("signaling never became stable".into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let track = peer
        .add_local_audio_track_with_id(shared.track_id.clone(), codec.clone())
        .await
        .map_err(|_| "could not add the track")?;
    let answer = match renegotiate(shared).await {
        Ok(answer) => answer,
        Err(reason) => {
            let _ = peer
                .remove_local_audio_track_with_id(&shared.track_id)
                .await;
            return Err(reason.into());
        }
    };
    // From here the track is negotiated: any failure must take it off the
    // PeerConnection again, or the client keeps an orphaned section.
    match open_and_announce(shared, id, &codec, &track, &answer).await {
        Ok(media) => Ok(media),
        Err(failure) => {
            if peer
                .remove_local_audio_track_with_id(&shared.track_id)
                .await
                .unwrap_or(false)
            {
                if let Err(reason) = renegotiate(shared).await {
                    debug!(
                        reason,
                        "rvoip-websocket: failed subscriber track not renegotiated away"
                    );
                }
            }
            Err(failure)
        }
    }
}

/// Send `stream.opened` and the `subscriber-track` announcement for a
/// negotiated track, and build the stream that writes into it.
async fn open_and_announce(
    shared: &Shared,
    id: &StreamId,
    codec: &CodecInfo,
    track: &rvoip_webrtc::LocalAudioTrack,
    answer: &str,
) -> Result<Arc<WebRtcMediaStream>, Failure> {
    let peer = shared.bridge.peer();
    let mid = peer
        .local_audio_mid_with_id(&shared.track_id)
        .await
        .ok_or("track has no mid")?;
    let payload_type =
        negotiated_payload_type(answer, &mid, codec).ok_or("answer did not accept the codec")?;

    // The subscriber's handle for the Stream, as on the other substrates.
    let connid = wire_connection(&shared.route)?;
    let opened = UctpEnvelope::new(
        MessageType::StreamOpened,
        serde_json::to_value(payloads::stream::StreamOpened {
            stream: payloads::stream::StreamInfo {
                strm_id: id.to_string(),
                kind: "audio".into(),
                codec: serde_json::json!({
                    "name": codec.name,
                    "params": {
                        "sample_rate": codec.clock_rate_hz,
                        "channels": codec.channels,
                    }
                }),
                direction: "recvonly".into(),
                stream_local_id: shared.local_id,
                opened_at: chrono::Utc::now(),
            },
        })
        .map_err(|_| "encode stream.opened")?,
    )
    .with_sid(shared.route.sid.clone())
    .with_connid(connid);
    // A send that fails never queued the envelope, so the id stays unseen.
    shared
        .route
        .out_tx
        .send(opened)
        .await
        .map_err(|_| "signaling closed")?;
    announce(shared, &mid, track.ssrc, false)
        .await
        .map_err(|reason| Failure {
            reason,
            id_sent: true,
        })?;

    Ok(from_tracks(
        id.clone(),
        codec.clone(),
        Arc::clone(&track.track),
        track.ssrc,
        payload_type,
        None,
    ))
}

/// Take the track off the subscriber's PeerConnection: re-offer with its
/// m-line inactive, then announce `removed: true`.
async fn remove_track(shared: Arc<Shared>, media: Option<Arc<WebRtcMediaStream>>) {
    if let Some(media) = media {
        let _ = media.close().await;
    }
    let _turn = shared.tracks.renegotiation.lock().await;
    if shared.route.route_cancel.is_cancelled() {
        return;
    }
    let peer = shared.bridge.peer();
    let Some(track) = peer.local_audio_track_with_id(&shared.track_id) else {
        return;
    };
    let mid = peer.local_audio_mid_with_id(&shared.track_id).await;
    if peer
        .remove_local_audio_track_with_id(&shared.track_id)
        .await
        .is_err()
    {
        return;
    }
    let Some(mid) = mid else {
        return;
    };
    match renegotiate(&shared).await {
        Ok(_) => {
            if let Err(reason) = announce(&shared, &mid, track.ssrc, true).await {
                warn!(
                    reason,
                    "rvoip-websocket: subscriber track removal not announced"
                );
            }
        }
        Err(reason) => {
            debug!(
                reason,
                "rvoip-websocket: subscriber track removal not renegotiated"
            );
        }
    }
}

#[async_trait::async_trait]
impl MediaStream for SubscriberTrackStream {
    fn id(&self) -> StreamId {
        self.id.clone()
    }
    fn kind(&self) -> StreamKind {
        self.kind
    }
    fn codec(&self) -> CodecInfo {
        self.codec.clone()
    }
    fn direction(&self) -> Direction {
        Direction::Outbound
    }
    fn frames_in(&self) -> mpsc::Receiver<MediaFrame> {
        // Subscriber streams only send.
        let (_tx, rx) = mpsc::channel(1);
        rx
    }
    fn try_frames_in(&self) -> RvoipResult<mpsc::Receiver<MediaFrame>> {
        Err(RvoipError::InvalidState(
            "a WebSocket subscriber stream only sends",
        ))
    }
    fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
        self.out_tx.clone()
    }
    fn quality_snapshot(&self) -> QualitySnapshot {
        match &*self.shared.target.lock() {
            Target::Track(media) => media.quality_snapshot(),
            _ => QualitySnapshot::default(),
        }
    }
    async fn close(self: Arc<Self>) -> RvoipResult<()> {
        let previous = std::mem::replace(&mut *self.shared.target.lock(), Target::Closed);
        match previous {
            Target::Track(media) => {
                tokio::spawn(remove_track(Arc::clone(&self.shared), Some(media)));
            }
            Target::Pending | Target::Primary | Target::Closed => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codec(name: &str, clock_rate_hz: u32) -> CodecInfo {
        CodecInfo {
            name: name.into(),
            clock_rate_hz,
            channels: 2,
            fmtp: None,
            payload_type: None,
        }
    }

    const ANSWER: &str = "v=0\r\n\
        o=- 1 2 IN IP4 127.0.0.1\r\n\
        s=-\r\n\
        t=0 0\r\n\
        m=audio 9 UDP/TLS/RTP/SAVPF 111 0\r\n\
        a=mid:0\r\n\
        a=rtpmap:111 opus/48000/2\r\n\
        a=rtpmap:0 PCMU/8000\r\n\
        m=audio 9 UDP/TLS/RTP/SAVPF 109\r\n\
        a=mid:3\r\n\
        a=recvonly\r\n\
        a=rtpmap:109 opus/48000/2\r\n\
        a=rtpmap:0 PCMU/8000\r\n";

    #[test]
    fn payload_type_comes_from_the_answered_section() {
        // The section for mid 3 answered opus at 109, not the usual 111.
        assert_eq!(
            negotiated_payload_type(ANSWER, "3", &codec("opus", 48_000)),
            Some(109)
        );
        assert_eq!(
            negotiated_payload_type(ANSWER, "0", &codec("OPUS", 48_000)),
            Some(111)
        );
        assert_eq!(
            negotiated_payload_type(ANSWER, "0", &codec("pcmu", 8_000)),
            Some(0)
        );
    }

    #[test]
    fn a_codec_the_answer_did_not_accept_has_no_payload_type() {
        // PCMU has an rtpmap in mid 3 but is not on its m-line.
        assert_eq!(
            negotiated_payload_type(ANSWER, "3", &codec("pcmu", 8_000)),
            None
        );
        assert_eq!(
            negotiated_payload_type(ANSWER, "3", &codec("opus", 16_000)),
            None
        );
        assert_eq!(
            negotiated_payload_type(ANSWER, "7", &codec("opus", 48_000)),
            None
        );
    }
}
