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
//! track.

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

fn payload_type_for(codec: &CodecInfo) -> u8 {
    match codec.name.to_ascii_lowercase().as_str() {
        "pcmu" | "g.711-mu" => 0,
        "pcma" | "g.711-a" => 8,
        // Opus is registered at PT 111 by the WebRTC media engine.
        _ => 111,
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
            Err(reason) => {
                debug!(
                    ?subscriber,
                    reason, "rvoip-websocket: subscriber track not added; using the primary track"
                );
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

/// Re-offer, apply the client's answer, and return the reply's verdict.
async fn renegotiate(shared: &Shared) -> Result<(), &'static str> {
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
            let _ = peer.rollback_local().await;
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
    Ok(())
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
) -> Result<Arc<WebRtcMediaStream>, &'static str> {
    if kind != StreamKind::Audio {
        return Err("only audio subscriber tracks are supported");
    }
    let _turn = shared.tracks.renegotiation.lock().await;
    if shared.tracks.unsupported() {
        return Err("client does not support subscriber tracks");
    }
    let peer = shared.bridge.peer();
    // The browser's own offer/answer must finish before the server offers.
    peer.wait_connected(RENEGOTIATION_TIMEOUT)
        .await
        .map_err(|_| "connection never came up")?;
    let deadline = tokio::time::Instant::now() + RENEGOTIATION_TIMEOUT;
    while !peer.signaling_is_stable().await {
        if tokio::time::Instant::now() >= deadline {
            return Err("signaling never became stable");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let track = peer
        .add_local_audio_track_with_id(shared.track_id.clone(), codec.clone())
        .await
        .map_err(|_| "could not add the track")?;
    if let Err(reason) = renegotiate(shared).await {
        let _ = peer
            .remove_local_audio_track_with_id(&shared.track_id)
            .await;
        return Err(reason);
    }
    let mid = peer
        .local_audio_mid_with_id(&shared.track_id)
        .await
        .ok_or("track has no mid")?;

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
    shared
        .route
        .out_tx
        .send(opened)
        .await
        .map_err(|_| "signaling closed")?;
    announce(shared, &mid, track.ssrc, false).await?;

    Ok(from_tracks(
        id.clone(),
        codec.clone(),
        track.track,
        track.ssrc,
        payload_type_for(&codec),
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
        Ok(()) => {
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
