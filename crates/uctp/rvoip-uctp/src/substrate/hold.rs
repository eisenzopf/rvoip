//! Hold and resume support shared by the UCTP substrate adapters.
//!
//! CONVERSATION_PROTOCOL.md §7.4 carries hold and resume as
//! `connection.update` with `action = "hold"` or `action = "resume"`. An
//! adapter keeps one [`MediaHoldGate`] per route. The gate is held while
//! either side has put the Connection on hold; while it is held the
//! adapter's outbound media pumps drop server media instead of sending it to
//! the peer. Inbound media is never gated here: the peer decides what it
//! sends.
//!
//! The per-frame cost of the gate is one relaxed atomic load
//! ([`MediaHoldGate::is_held`]); nothing is locked or allocated per frame.
//! Media stacks with their own send gate (the WebSocket WebRTC bridge)
//! subscribe with [`MediaHoldGate::on_change`] instead and pay nothing new
//! per frame.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use rvoip_core::error::{Result as CoreResult, RvoipError};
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

const LOCAL_HOLD: u8 = 0b01;
const REMOTE_HOLD: u8 = 0b10;

type HoldListener = Box<dyn Fn(bool) + Send + Sync>;

#[derive(Default)]
struct HoldFlags {
    /// `LOCAL_HOLD | REMOTE_HOLD` bits; zero while media flows.
    held: AtomicU8,
    /// Serializes local hold/resume updates so the gate and the last
    /// `connection.update` sent to the peer always agree.
    update: tokio::sync::Mutex<()>,
    /// Told the combined held state after every change. Control path only.
    listener: parking_lot::Mutex<Option<HoldListener>>,
}

impl HoldFlags {
    fn set(&self, bit: u8, held: bool) -> bool {
        let previous = if held {
            self.held.fetch_or(bit, Ordering::AcqRel)
        } else {
            self.held.fetch_and(!bit, Ordering::AcqRel)
        };
        // Report under the listener lock, reading the state again, so racing
        // changes reach the listener in an order that ends on the latest state.
        if let Some(listener) = self.listener.lock().as_ref() {
            listener(self.held.load(Ordering::Acquire) != 0);
        }
        previous & bit != 0
    }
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
        self.flags.set(LOCAL_HOLD, held)
    }

    /// Record a peer hold (`true`) or resume (`false`). Returns the previous
    /// peer state.
    pub fn set_remote_hold(&self, held: bool) -> bool {
        self.flags.set(REMOTE_HOLD, held)
    }

    /// Whether this side has put the Connection on hold.
    pub fn is_local_hold(&self) -> bool {
        self.flags.held.load(Ordering::Acquire) & LOCAL_HOLD != 0
    }

    /// Whether the peer has put the Connection on hold.
    pub fn is_remote_hold(&self) -> bool {
        self.flags.held.load(Ordering::Acquire) & REMOTE_HOLD != 0
    }

    /// Whether outbound media must be dropped: either side holds. One relaxed
    /// atomic load, cheap enough for a per-frame check.
    #[inline]
    pub fn is_held(&self) -> bool {
        self.flags.held.load(Ordering::Relaxed) != 0
    }

    /// Call `listener` with the combined held state now and after every
    /// change, replacing any earlier listener. For media stacks that gate
    /// sends themselves, so the frame path needs no extra check. The
    /// listener runs on the caller's thread while a lock is held: keep it
    /// short and do not touch this gate from it.
    pub fn on_change(&self, listener: impl Fn(bool) + Send + Sync + 'static) {
        let mut slot = self.flags.listener.lock();
        listener(self.flags.held.load(Ordering::Acquire) != 0);
        *slot = Some(Box::new(listener));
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

    #[test]
    fn listener_sees_the_initial_and_every_combined_state() {
        let gate = MediaHoldGate::new();
        gate.set_remote_hold(true);
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        gate.on_change(move |held| sink.lock().push(held));
        gate.set_local_hold(true);
        gate.set_remote_hold(false);
        gate.set_local_hold(false);
        assert_eq!(*seen.lock(), vec![true, true, true, false]);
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
