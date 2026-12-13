//! Hold and resume support shared by the UCTP substrate adapters.
//!
//! CONVERSATION_PROTOCOL.md §7.4 carries hold and resume as
//! `connection.update` with `action = "hold"` or `action = "resume"`. An
//! adapter keeps one [`MediaHoldGate`] per route. The gate is held while
//! either side has put the Connection on hold; while it is held the
//! adapter's outbound media pumps drop server media instead of sending it to
//! the peer. Inbound media is never gated here: the peer decides what it
//! sends.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use rvoip_core::capability::CodecInfo;
use rvoip_core::connection::Direction;
use rvoip_core::error::{Result as CoreResult, RvoipError};
use rvoip_core::ids::StreamId;
use rvoip_core::stream::{MediaFrame, MediaReceiverReservation, MediaStream, QualitySnapshot};
use tokio::sync::mpsc;

use crate::envelope::UctpEnvelope;
use crate::payloads::connection::ConnectionUpdate;
use crate::types::MessageType;

/// `connection.update` action that puts a Connection on hold.
pub const HOLD_ACTION: &str = "hold";
/// `connection.update` action that takes a Connection off hold.
pub const RESUME_ACTION: &str = "resume";
/// `connection.update` action that mutes the sender's Streams.
pub const MUTE_ACTION: &str = "mute";
/// `connection.update` action that unmutes the sender's Streams.
pub const UNMUTE_ACTION: &str = "unmute";

#[derive(Default)]
struct HoldFlags {
    local: AtomicBool,
    remote: AtomicBool,
    /// Serializes local hold/resume updates so the gate and the last
    /// `connection.update` sent to the peer always agree.
    update: tokio::sync::Mutex<()>,
}

/// Shared hold state for one UCTP route.
///
/// Cloning shares the same state. A new gate is not held, so media flows
/// exactly as before until one side asks for hold.
#[derive(Clone, Default)]
pub struct MediaHoldGate {
    flags: Arc<HoldFlags>,
}

impl std::fmt::Debug for MediaHoldGate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MediaHoldGate")
            .field("local", &self.is_local_hold())
            .field("remote", &self.is_remote_hold())
            .finish()
    }
}

impl MediaHoldGate {
    /// A gate that is not held.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a local hold (`true`) or resume (`false`). Returns the previous
    /// local state.
    pub fn set_local_hold(&self, held: bool) -> bool {
        self.flags.local.swap(held, Ordering::AcqRel)
    }

    /// Record a peer hold (`true`) or resume (`false`). Returns the previous
    /// peer state.
    pub fn set_remote_hold(&self, held: bool) -> bool {
        self.flags.remote.swap(held, Ordering::AcqRel)
    }

    /// Whether this side has put the Connection on hold.
    pub fn is_local_hold(&self) -> bool {
        self.flags.local.load(Ordering::Acquire)
    }

    /// Whether the peer has put the Connection on hold.
    pub fn is_remote_hold(&self) -> bool {
        self.flags.remote.load(Ordering::Acquire)
    }

    /// Whether outbound media must be dropped: either side holds.
    pub fn is_held(&self) -> bool {
        self.is_local_hold() || self.is_remote_hold()
    }
}

/// Build a `connection.update` envelope carrying only `action`.
pub fn connection_update_envelope(sid: &str, wire_connid: &str, action: &str) -> UctpEnvelope {
    let payload = ConnectionUpdate {
        action: action.into(),
        streams: Vec::new(),
        codec_preferences: Vec::new(),
        details: serde_json::Value::Null,
    };
    UctpEnvelope::new(
        MessageType::ConnectionUpdate,
        serde_json::to_value(payload).expect("ConnectionUpdate is serializable"),
    )
    .with_sid(sid.to_owned())
    .with_connid(wire_connid.to_owned())
}

/// Put a route on hold or take it off hold: update the gate, then tell the
/// peer with `connection.update`. On a send failure the gate is restored.
///
/// Concurrent calls on the same gate are serialized, so a racing `hold` and
/// `resume` leave the gate matching the last update the peer was sent, and
/// a rollback never overwrites another call's state.
pub async fn send_hold_update(
    out_tx: &mpsc::Sender<UctpEnvelope>,
    gate: &MediaHoldGate,
    sid: &str,
    wire_connid: &str,
    hold: bool,
) -> CoreResult<()> {
    let _update = gate.flags.update.lock().await;
    let previous = gate.set_local_hold(hold);
    let action = if hold { HOLD_ACTION } else { RESUME_ACTION };
    let envelope = connection_update_envelope(sid, wire_connid, action);
    if out_tx.send(envelope).await.is_err() {
        gate.set_local_hold(previous);
        return Err(RvoipError::Adapter("peer signaling channel closed".into()));
    }
    Ok(())
}

/// A [`MediaStream`] whose outbound frames pass through a [`MediaHoldGate`].
///
/// Used by substrates whose media stream comes from another crate and has no
/// gate of its own (the WebSocket WebRTC bridge). Outbound frames are relayed
/// to the inner stream's sender and dropped while the gate is held; every
/// other call goes to the inner stream.
pub struct HoldGatedMediaStream {
    inner: Arc<dyn MediaStream>,
    out_tx: mpsc::Sender<MediaFrame>,
}

impl HoldGatedMediaStream {
    /// Wrap `inner`. Must be called inside a Tokio runtime: it spawns the
    /// relay task, which ends when the wrapper and every sender it handed out
    /// are dropped, or when the inner stream stops accepting frames.
    pub fn wrap(inner: Arc<dyn MediaStream>, gate: MediaHoldGate) -> Arc<Self> {
        let inner_tx = inner.frames_out();
        let capacity = inner_tx.max_capacity().max(1);
        let (out_tx, mut out_rx) = mpsc::channel::<MediaFrame>(capacity);
        tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if gate.is_held() {
                    metrics::counter!(
                        "uctp_datagram_drops_total",
                        "direction" => "out",
                        "transport" => "websocket",
                        "reason" => "held"
                    )
                    .increment(1);
                    continue;
                }
                if inner_tx.send(frame).await.is_err() {
                    break;
                }
            }
        });
        Arc::new(Self { inner, out_tx })
    }
}

#[async_trait]
impl MediaStream for HoldGatedMediaStream {
    fn id(&self) -> StreamId {
        self.inner.id()
    }

    fn kind(&self) -> rvoip_core::stream::StreamKind {
        self.inner.kind()
    }

    fn codec(&self) -> CodecInfo {
        self.inner.codec()
    }

    fn direction(&self) -> Direction {
        self.inner.direction()
    }

    fn source_ready(&self) -> bool {
        self.inner.source_ready()
    }

    #[allow(deprecated)]
    fn frames_in(&self) -> mpsc::Receiver<MediaFrame> {
        self.inner.frames_in()
    }

    fn try_frames_in(&self) -> CoreResult<mpsc::Receiver<MediaFrame>> {
        self.inner.try_frames_in()
    }

    fn reserve_frames_in(&self) -> CoreResult<MediaReceiverReservation> {
        self.inner.reserve_frames_in()
    }

    fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
        self.out_tx.clone()
    }

    fn quality_snapshot(&self) -> QualitySnapshot {
        self.inner.quality_snapshot()
    }

    async fn close(self: Arc<Self>) -> CoreResult<()> {
        Arc::clone(&self.inner).close().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_holds_while_either_side_holds() {
        let gate = MediaHoldGate::new();
        assert!(!gate.is_held());
        assert!(!gate.set_local_hold(true));
        assert!(gate.is_held());
        gate.set_remote_hold(true);
        gate.set_local_hold(false);
        assert!(gate.is_held(), "peer hold still gates media");
        gate.set_remote_hold(false);
        assert!(!gate.is_held());
    }

    #[test]
    fn update_envelope_carries_action_and_route() {
        let env = connection_update_envelope("sess_a", "conn_b", HOLD_ACTION);
        assert!(env.msg_type == MessageType::ConnectionUpdate);
        assert_eq!(env.sid.as_deref(), Some("sess_a"));
        assert_eq!(env.connid.as_deref(), Some("conn_b"));
        let payload: ConnectionUpdate = env.decode_payload().unwrap();
        assert_eq!(payload.action, "hold");
        assert!(payload.streams.is_empty());
    }

    #[tokio::test]
    async fn send_hold_update_restores_gate_when_peer_is_gone() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let gate = MediaHoldGate::new();
        assert!(send_hold_update(&tx, &gate, "s", "c", true).await.is_err());
        assert!(!gate.is_held());
    }
}
