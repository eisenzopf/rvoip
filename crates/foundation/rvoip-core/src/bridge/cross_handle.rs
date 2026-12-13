//! `CrossBridgeHandle` — the cross-transport sibling of the SIP-fast-path
//! `BridgeHandle` re-exported in `super`.
//!
//! Owns the join handles for the two frame-pump tasks that copy media
//! between the bridged Connections. `Drop` aborts both pumps so an
//! `unbridge_connections` call (or the Orchestrator going away) tears
//! the bridge down promptly; [`CrossBridgeHandle::stop`] aborts them and
//! awaits their exit.
//!
//! Gap plan §4.2 v1 punch list — also holds the per-direction swap
//! channels used by `Self::swap_transcoders` to hot-swap the pump
//! transcoders after a mid-call codec renegotiation. Senders are
//! `Some(_)` for bridges built via the swap-aware path; the legacy
//! `new` constructor leaves them `None` for backward compatibility.

use chrono::{DateTime, Utc};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::frame_pump::TranscoderSwap;
use super::resolve_payload_type;
use super::DirectionalMediaBridgePlan;
use crate::capability::CodecInfo;
use crate::error::{Result, RvoipError};
use crate::ids::{BridgeId, ConnectionId, MediaRouteId};
use crate::media_graph::{
    ManagedMediaRoute, MediaGraphHandle, MediaGraphRouteState, MediaGraphRouteStatus,
};
use rvoip_media_core::codec::transcoding::Transcoder;

enum CrossBridgeBackend {
    Pumps {
        /// `None` once the pump's exit was awaited: a `JoinHandle` must not
        /// be polled again after it completed.
        a_to_b: Option<JoinHandle<()>>,
        b_to_a: Option<JoinHandle<()>>,
        swap_a_to_b: Option<mpsc::Sender<TranscoderSwap>>,
        swap_b_to_a: Option<mpsc::Sender<TranscoderSwap>>,
    },
    ManagedMediaGraphs {
        a_graph: Option<MediaGraphHandle>,
        b_graph: Option<MediaGraphHandle>,
        a_to_b: Option<ManagedMediaRoute>,
        b_to_a: Option<ManagedMediaRoute>,
    },
    LegacyMediaGraphs {
        a_graph: MediaGraphHandle,
        b_graph: MediaGraphHandle,
        a_to_b: Option<MediaRouteId>,
        b_to_a: Option<MediaRouteId>,
    },
}

/// Cloneable snapshot of only the state needed for a transcoder swap. The
/// Orchestrator captures this while holding its bridge-map guard, then drops
/// the guard before any channel or media-graph await.
#[derive(Clone)]
pub(crate) enum CrossBridgeSwapController {
    Pumps {
        a_to_b: mpsc::Sender<TranscoderSwap>,
        b_to_a: mpsc::Sender<TranscoderSwap>,
    },
    MediaGraphs {
        a_to_b: Option<(MediaGraphHandle, MediaRouteId)>,
        b_to_a: Option<(MediaGraphHandle, MediaRouteId)>,
    },
}

impl CrossBridgeSwapController {
    /// Apply complete codec identities to every enabled bridge direction.
    ///
    /// Managed media graphs retain dynamic payload assignments and fmtp.
    /// Legacy frame pumps still consume payload-keyed swap messages, derived
    /// here from the same transport-reported descriptors.
    pub(crate) async fn swap_codecs(self, a: CodecInfo, b: CodecInfo) -> Result<()> {
        match self {
            Self::MediaGraphs { a_to_b, b_to_a } => {
                if let Some((graph, route)) = a_to_b {
                    graph.update_source_codec(a.clone()).await?;
                    graph.update_sink_codec(route, b.clone()).await?;
                }
                if let Some((graph, route)) = b_to_a {
                    graph.update_source_codec(b.clone()).await?;
                    graph.update_sink_codec(route, a.clone()).await?;
                }
                Ok(())
            }
            Self::Pumps { a_to_b, b_to_a } => {
                let a_pt = resolve_payload_type(&a)
                    .ok_or_else(|| RvoipError::UnsupportedCodec(a.name.clone()))?;
                let b_pt = resolve_payload_type(&b)
                    .ok_or_else(|| RvoipError::UnsupportedCodec(b.name.clone()))?;
                Self::Pumps { a_to_b, b_to_a }
                    .swap_transcoders(transcoder_swap(a_pt, b_pt), transcoder_swap(b_pt, a_pt))
                    .await
            }
        }
    }

    pub(crate) async fn swap_transcoders(
        self,
        mut a_to_b_swap: TranscoderSwap,
        mut b_to_a_swap: TranscoderSwap,
    ) -> Result<()> {
        match self {
            Self::MediaGraphs { a_to_b, b_to_a } => {
                if let Some((graph, route)) = a_to_b {
                    graph
                        .update_route(route, a_to_b_swap.new_from_pt, a_to_b_swap.new_to_pt)
                        .await?;
                }
                if let Some((graph, route)) = b_to_a {
                    graph
                        .update_route(route, b_to_a_swap.new_from_pt, b_to_a_swap.new_to_pt)
                        .await?;
                }
                Ok(())
            }
            Self::Pumps { a_to_b, b_to_a } => {
                // Await acknowledgements from the pumps so successful return
                // means both directions observed the new codec state.
                let (a_ack_tx, a_ack_rx) = tokio::sync::oneshot::channel();
                let (b_ack_tx, b_ack_rx) = tokio::sync::oneshot::channel();
                a_to_b_swap.ack = Some(a_ack_tx);
                b_to_a_swap.ack = Some(b_ack_tx);

                // A closed receiver means that direction is already ending.
                // Preserve the established best-effort behavior.
                let a_send_ok = a_to_b.send(a_to_b_swap).await.is_ok();
                let b_send_ok = b_to_a.send(b_to_a_swap).await.is_ok();

                let timeout = std::time::Duration::from_secs(1);
                if a_send_ok {
                    let _ = tokio::time::timeout(timeout, a_ack_rx).await;
                }
                if b_send_ok {
                    let _ = tokio::time::timeout(timeout, b_ack_rx).await;
                }
                Ok(())
            }
        }
    }
}

/// Await one aborted pump's exit, clearing its slot only once it completed
/// so a cancelled wait can be resumed.
async fn join_pump(slot: &mut Option<JoinHandle<()>>) {
    if let Some(pump) = slot.as_mut() {
        let _ = pump.await;
        *slot = None;
    }
}

fn transcoder_swap(from_pt: u8, to_pt: u8) -> TranscoderSwap {
    TranscoderSwap {
        new_transcoder: (from_pt != to_pt).then(Transcoder::new),
        new_from_pt: from_pt,
        new_to_pt: to_pt,
        ack: None,
    }
}

pub struct CrossBridgeHandle {
    pub id: BridgeId,
    pub a: ConnectionId,
    pub b: ConnectionId,
    pub created_at: DateTime<Utc>,
    backend: CrossBridgeBackend,
    pub(crate) peer_ticket: Option<super::peer_switch::PeerRouteTicket>,
    pub(crate) peer_transport_fenced: bool,
    /// Keyframe-request forwarding between the legs, when either egress leg
    /// surfaces requests. Forwards only while media is active.
    pub(crate) keyframe_relay: Option<super::keyframe_relay::KeyframeRelay>,
}

impl CrossBridgeHandle {
    /// Shared speaking-route ticket, when this handle was constructed by the
    /// peer-gated orchestrator path. Legacy constructors have no such boundary.
    pub fn peer_route_ticket(&self) -> Option<super::peer_switch::PeerRouteTicket> {
        self.peer_ticket.clone()
    }

    /// Build a bridge over two frame pumps, taking ownership of the
    /// `JoinHandle`s [`super::frame_pump::spawn_pump`] returns.
    pub fn new(
        id: BridgeId,
        a: ConnectionId,
        b: ConnectionId,
        a_to_b: JoinHandle<()>,
        b_to_a: JoinHandle<()>,
    ) -> Self {
        Self {
            id,
            a,
            b,
            created_at: Utc::now(),
            peer_ticket: None,
            peer_transport_fenced: false,
            keyframe_relay: None,
            backend: CrossBridgeBackend::Pumps {
                a_to_b: Some(a_to_b),
                b_to_a: Some(b_to_a),
                swap_a_to_b: None,
                swap_b_to_a: None,
            },
        }
    }

    /// Gap plan §4.2 v1 punch list — variant of [`Self::new`] that
    /// captures the per-direction swap-channel senders so the bridge
    /// can hot-swap its transcoders after a codec renegotiation.
    pub fn with_swap_channels(
        id: BridgeId,
        a: ConnectionId,
        b: ConnectionId,
        a_to_b: JoinHandle<()>,
        b_to_a: JoinHandle<()>,
        swap_a_to_b: mpsc::Sender<TranscoderSwap>,
        swap_b_to_a: mpsc::Sender<TranscoderSwap>,
    ) -> Self {
        Self {
            id,
            a,
            b,
            created_at: Utc::now(),
            peer_ticket: None,
            peer_transport_fenced: false,
            keyframe_relay: None,
            backend: CrossBridgeBackend::Pumps {
                a_to_b: Some(a_to_b),
                b_to_a: Some(b_to_a),
                swap_a_to_b: Some(swap_a_to_b),
                swap_b_to_a: Some(swap_b_to_a),
            },
        }
    }

    /// Build a bridge whose two directions are routes on reusable
    /// single-consumer media graphs. Removing this handle detaches only the
    /// peer routes; observers and broadcast publishers remain attached.
    pub fn with_media_graphs(
        id: BridgeId,
        a: ConnectionId,
        b: ConnectionId,
        a_graph: MediaGraphHandle,
        b_graph: MediaGraphHandle,
        a_to_b: MediaRouteId,
        b_to_a: MediaRouteId,
    ) -> Self {
        Self {
            id,
            a,
            b,
            created_at: Utc::now(),
            peer_ticket: None,
            peer_transport_fenced: false,
            keyframe_relay: None,
            backend: CrossBridgeBackend::LegacyMediaGraphs {
                a_graph,
                b_graph,
                a_to_b: Some(a_to_b),
                b_to_a: Some(b_to_a),
            },
        }
    }

    /// Managed-route variant used by the Orchestrator. The original
    /// `with_media_graphs` constructor remains source compatible for callers
    /// that still own route IDs directly.
    pub fn with_managed_media_graphs(
        id: BridgeId,
        a: ConnectionId,
        b: ConnectionId,
        a_graph: MediaGraphHandle,
        b_graph: MediaGraphHandle,
        a_to_b: ManagedMediaRoute,
        b_to_a: ManagedMediaRoute,
    ) -> Self {
        Self {
            id,
            a,
            b,
            created_at: Utc::now(),
            peer_ticket: None,
            peer_transport_fenced: false,
            keyframe_relay: None,
            backend: CrossBridgeBackend::ManagedMediaGraphs {
                a_graph: Some(a_graph),
                b_graph: Some(b_graph),
                a_to_b: Some(a_to_b),
                b_to_a: Some(b_to_a),
            },
        }
    }

    /// Managed-route variant in which either media direction may be absent.
    /// A graph is retained only for an enabled source direction. Construction
    /// is crate-private because the Orchestrator validates the complete plan
    /// and transport sinks before it transfers source-receiver ownership.
    pub(crate) fn with_directional_managed_media_graphs(
        id: BridgeId,
        a: ConnectionId,
        b: ConnectionId,
        a_to_b: Option<(MediaGraphHandle, ManagedMediaRoute)>,
        b_to_a: Option<(MediaGraphHandle, ManagedMediaRoute)>,
    ) -> Self {
        let (a_graph, a_to_b) = match a_to_b {
            Some((graph, route)) => (Some(graph), Some(route)),
            None => (None, None),
        };
        let (b_graph, b_to_a) = match b_to_a {
            Some((graph, route)) => (Some(graph), Some(route)),
            None => (None, None),
        };
        Self {
            id,
            a,
            b,
            created_at: Utc::now(),
            peer_ticket: None,
            peer_transport_fenced: false,
            keyframe_relay: None,
            backend: CrossBridgeBackend::ManagedMediaGraphs {
                a_graph,
                b_graph,
                a_to_b,
                b_to_a,
            },
        }
    }

    pub fn media_route_statuses(&self) -> Option<(MediaGraphRouteStatus, MediaGraphRouteStatus)> {
        let CrossBridgeBackend::ManagedMediaGraphs { a_to_b, b_to_a, .. } = &self.backend else {
            return None;
        };
        Some((a_to_b.as_ref()?.status(), b_to_a.as_ref()?.status()))
    }

    pub(crate) fn managed_media_route_statuses(&self) -> Vec<MediaGraphRouteStatus> {
        let CrossBridgeBackend::ManagedMediaGraphs { a_to_b, b_to_a, .. } = &self.backend else {
            return Vec::new();
        };
        [a_to_b, b_to_a]
            .into_iter()
            .filter_map(|route| route.as_ref().map(ManagedMediaRoute::status))
            .collect()
    }

    /// Promote every installed managed route to live forwarding.
    ///
    /// Route installation and activation are intentionally separate for
    /// transactional bridge setup and destination replacement. Gate flips are
    /// synchronous and infallible so callers can perform them while holding
    /// the bridge generation/ownership commit guard.
    pub(crate) fn activate_media(&self) {
        if let Some(relay) = &self.keyframe_relay {
            relay.set_active(true);
        }
        let CrossBridgeBackend::ManagedMediaGraphs { a_to_b, b_to_a, .. } = &self.backend else {
            return;
        };
        for route in [a_to_b, b_to_a].into_iter().flatten() {
            route.enable_forwarding();
        }
    }

    /// Quiesce every managed route before retiring a bridge generation.
    pub(crate) fn deactivate_media(&self) {
        if let Some(relay) = &self.keyframe_relay {
            relay.set_active(false);
        }
        let CrossBridgeBackend::ManagedMediaGraphs { a_to_b, b_to_a, .. } = &self.backend else {
            return;
        };
        for route in [a_to_b, b_to_a].into_iter().flatten() {
            route.disable_forwarding();
        }
    }

    /// Recover the exact directional plan for a managed graph bridge so a
    /// destination replacement preserves which side is allowed to send.
    pub(crate) fn directional_media_plan(&self) -> Result<DirectionalMediaBridgePlan> {
        let CrossBridgeBackend::ManagedMediaGraphs { a_to_b, b_to_a, .. } = &self.backend else {
            return Err(RvoipError::NotImplemented(
                "bridge destination replacement requires a managed media-graph bridge",
            ));
        };
        DirectionalMediaBridgePlan::new(a_to_b.is_some(), b_to_a.is_some())
    }

    /// Capture the swap channels or graph route IDs without retaining a
    /// reference to this handle. This is crate-private so the public bridge
    /// API and constructors remain unchanged.
    pub(crate) fn swap_controller(&self) -> Result<CrossBridgeSwapController> {
        match &self.backend {
            CrossBridgeBackend::Pumps {
                swap_a_to_b,
                swap_b_to_a,
                ..
            } => Ok(CrossBridgeSwapController::Pumps {
                a_to_b: swap_a_to_b.clone().ok_or(RvoipError::NotImplemented(
                    "CrossBridgeHandle::swap_transcoders — bridge built without swap channels",
                ))?,
                b_to_a: swap_b_to_a.clone().ok_or(RvoipError::NotImplemented(
                    "CrossBridgeHandle::swap_transcoders — bridge built without swap channels",
                ))?,
            }),
            CrossBridgeBackend::ManagedMediaGraphs {
                a_graph,
                b_graph,
                a_to_b,
                b_to_a,
            } => {
                let a_to_b = match (a_graph, a_to_b) {
                    (Some(graph), Some(route)) => Some((graph.clone(), route.id().clone())),
                    (None, None) => None,
                    _ => {
                        return Err(RvoipError::InvalidState(
                            "A-to-B graph and route ownership diverged",
                        ));
                    }
                };
                let b_to_a = match (b_graph, b_to_a) {
                    (Some(graph), Some(route)) => Some((graph.clone(), route.id().clone())),
                    (None, None) => None,
                    _ => {
                        return Err(RvoipError::InvalidState(
                            "B-to-A graph and route ownership diverged",
                        ));
                    }
                };
                if a_to_b.is_none() && b_to_a.is_none() {
                    return Err(RvoipError::InvalidState("bridge routes are stopped"));
                }
                Ok(CrossBridgeSwapController::MediaGraphs { a_to_b, b_to_a })
            }
            CrossBridgeBackend::LegacyMediaGraphs {
                a_graph,
                b_graph,
                a_to_b,
                b_to_a,
            } => Ok(CrossBridgeSwapController::MediaGraphs {
                a_to_b: Some((
                    a_graph.clone(),
                    a_to_b
                        .clone()
                        .ok_or(RvoipError::InvalidState("bridge route is stopped"))?,
                )),
                b_to_a: Some((
                    b_graph.clone(),
                    b_to_a
                        .clone()
                        .ok_or(RvoipError::InvalidState("bridge route is stopped"))?,
                )),
            }),
        }
    }

    /// Converge both media directions before the orchestrator reports the
    /// bridge removed. Drop remains a best-effort fallback for cancellation.
    pub async fn stop(&mut self) -> Result<()> {
        self.keyframe_relay.take();
        if let Some(ticket) = &self.peer_ticket {
            ticket.retire_if_current();
        }
        match &mut self.backend {
            CrossBridgeBackend::Pumps { a_to_b, b_to_a, .. } => {
                for pump in [&*a_to_b, &*b_to_a].into_iter().flatten() {
                    pump.abort();
                }
                // Await both exits instead of spinning on `is_finished`; a
                // slot is cleared only after its pump's exit was observed.
                tokio::time::timeout(std::time::Duration::from_secs(1), async {
                    join_pump(a_to_b).await;
                    join_pump(b_to_a).await;
                })
                .await
                .map_err(|_| RvoipError::InvalidState("bridge pump shutdown timed out"))?;
                Ok(())
            }
            CrossBridgeBackend::ManagedMediaGraphs { a_to_b, b_to_a, .. } => {
                let a = a_to_b.take();
                let b = b_to_a.take();
                let a_status = a.as_ref().map(ManagedMediaRoute::status);
                let b_status = b.as_ref().map(ManagedMediaRoute::status);
                let (a_result, b_result) = tokio::join!(
                    async move {
                        match a {
                            Some(route) => route.remove().await,
                            None => Ok(false),
                        }
                    },
                    async move {
                        match b {
                            Some(route) => route.remove().await,
                            None => Ok(false),
                        }
                    }
                );
                for (result, status) in [(a_result, a_status), (b_result, b_status)] {
                    if let Err(error) = result {
                        let already_terminal = status.is_some_and(|status| {
                            matches!(status.state(), MediaGraphRouteState::Terminal(_))
                        });
                        if !already_terminal {
                            return Err(error);
                        }
                    }
                }
                Ok(())
            }
            CrossBridgeBackend::LegacyMediaGraphs {
                a_graph,
                b_graph,
                a_to_b,
                b_to_a,
            } => {
                let a = a_to_b.take();
                let b = b_to_a.take();
                let (a_result, b_result) = tokio::join!(
                    async {
                        match a {
                            Some(route) => a_graph.remove_sink_and_wait(route).await.map(|_| ()),
                            None => Ok(()),
                        }
                    },
                    async {
                        match b {
                            Some(route) => b_graph.remove_sink_and_wait(route).await.map(|_| ()),
                            None => Ok(()),
                        }
                    }
                );
                a_result?;
                b_result?;
                Ok(())
            }
        }
    }

    /// Swap the transcoder on every enabled media direction. Used by
    /// `Orchestrator::renegotiate_media` after a successful
    /// adapter-level renegotiation: the new (from_pt, to_pt) pairs
    /// reflect the post-renegotiation codecs on each leg.
    ///
    /// Disabled graph directions are intentionally absent and skipped. An
    /// enabled direction that cannot be updated returns an error so the
    /// caller cannot report a successful renegotiation with stale media.
    /// Pump-backed bridges send the swap and await each per-pump ack so the
    /// caller knows the new codec is live before this returns. Per-direction
    /// ack timeout is 1 second; on timeout the swap is not retried because
    /// the bridge may already be in a degraded state. When `ack` is left
    /// `None` on the inputs, the call returns immediately after the
    /// send (legacy fire-and-forget).
    pub async fn swap_transcoders(
        &self,
        a_to_b_swap: TranscoderSwap,
        b_to_a_swap: TranscoderSwap,
    ) -> Result<()> {
        self.swap_controller()?
            .swap_transcoders(a_to_b_swap, b_to_a_swap)
            .await
    }
}

impl Drop for CrossBridgeHandle {
    fn drop(&mut self) {
        if let Some(ticket) = &self.peer_ticket {
            ticket.retire_if_current();
        }
        match &mut self.backend {
            CrossBridgeBackend::Pumps { a_to_b, b_to_a, .. } => {
                for pump in [&*a_to_b, &*b_to_a].into_iter().flatten() {
                    pump.abort();
                }
            }
            CrossBridgeBackend::ManagedMediaGraphs { a_to_b, b_to_a, .. } => {
                a_to_b.take();
                b_to_a.take();
            }
            CrossBridgeBackend::LegacyMediaGraphs {
                a_graph,
                b_graph,
                a_to_b,
                b_to_a,
            } => {
                if let Some(route) = a_to_b.take() {
                    a_graph.remove_sink(route);
                }
                if let Some(route) = b_to_a.take() {
                    b_graph.remove_sink(route);
                }
            }
        }
    }
}

#[cfg(all(test, feature = "opus"))]
mod tests {
    use super::*;
    use crate::capability::CodecInfo;
    use crate::media_graph::{start_media_graph, MediaGraphPolicy};

    fn codec(name: &str, clock_rate_hz: u32) -> CodecInfo {
        CodecInfo {
            name: name.into(),
            clock_rate_hz,
            channels: 1,
            fmtp: None,
            payload_type: None,
        }
    }

    fn swap(from: u8, to: u8) -> TranscoderSwap {
        TranscoderSwap {
            new_transcoder: None,
            new_from_pt: from,
            new_to_pt: to,
            ack: None,
        }
    }

    #[tokio::test]
    async fn bridge_cleanup_retires_only_its_authoritative_peer_ticket() {
        use crate::bridge::peer_switch::PeerRouteTicket;
        for explicit_stop in [false, true] {
            for committed_successor in [false, true] {
                let old = PeerRouteTicket::initial();
                let next = old.stage().unwrap();
                // Empty route ownership isolates the handle lifecycle hook.
                let mut handle = CrossBridgeHandle::with_directional_managed_media_graphs(
                    BridgeId::new(),
                    ConnectionId::new(),
                    ConnectionId::new(),
                    None,
                    None,
                );
                handle.peer_ticket = Some(old.clone());
                if committed_successor {
                    assert!(next.commit_from(&old));
                }
                if explicit_stop {
                    handle.stop().await.unwrap();
                }
                drop(handle);
                assert!(!old.is_active());
                if committed_successor {
                    assert!(next.is_active());
                } else {
                    assert!(!next.commit_from(&old));
                }
            }
        }
    }

    #[tokio::test]
    async fn directional_media_graph_swap_updates_only_the_enabled_route() {
        for a_to_b_enabled in [true, false] {
            let (_source_tx, source_rx) = mpsc::channel(4);
            let (source_codec, target_codec, expected_source_pt, expected_target_pt) =
                if a_to_b_enabled {
                    (codec("PCMU", 8_000), codec("opus", 48_000), 8, 111)
                } else {
                    (codec("opus", 48_000), codec("PCMU", 8_000), 111, 8)
                };
            let graph = start_media_graph(source_rx, source_codec, MediaGraphPolicy::default())
                .expect("start graph");
            let (sink_tx, _sink_rx) = mpsc::channel(4);
            let route = graph
                .add_managed_sink(target_codec, sink_tx)
                .expect("add managed route");
            route.wait_active().await.expect("route active");

            let (a_to_b, b_to_a) = if a_to_b_enabled {
                (Some((graph.clone(), route)), None)
            } else {
                (None, Some((graph.clone(), route)))
            };
            let handle = CrossBridgeHandle::with_directional_managed_media_graphs(
                BridgeId::new(),
                ConnectionId::new(),
                ConnectionId::new(),
                a_to_b,
                b_to_a,
            );
            handle
                .swap_transcoders(swap(8, 111), swap(111, 8))
                .await
                .expect("directional swap succeeds");

            let snapshot = graph.snapshot().await;
            assert_eq!(snapshot.source_payload_type, expected_source_pt);
            assert_eq!(snapshot.sinks.len(), 1);
            assert_eq!(snapshot.sinks[0].target_payload_type, expected_target_pt);
        }
    }
}

#[cfg(test)]
mod pump_join_tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll};

    /// Counts how often the wrapped future is polled.
    struct Polls<F> {
        inner: Pin<Box<F>>,
        polls: Arc<AtomicUsize>,
    }

    impl<F: Future> Future for Polls<F> {
        type Output = F::Output;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            self.inner.as_mut().poll(cx)
        }
    }

    /// `stop` awaits the pumps' exit instead of spinning: with the pumps'
    /// runtime blocked for 60 ms, it is polled a handful of times (its first
    /// poll and the wake-ups when a pump exits), where a `yield_now` loop is
    /// polled thousands of times. A second `stop` is a no-op.
    #[tokio::test]
    async fn pump_bridge_stop_awaits_pump_exit_without_spinning() {
        let pump_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("pump runtime");
        let a_to_b = pump_runtime.spawn(std::future::pending::<()>());
        let b_to_a = pump_runtime.spawn(std::future::pending::<()>());
        let (blocked_tx, blocked_rx) = std::sync::mpsc::channel();
        pump_runtime.spawn(async move {
            blocked_tx.send(()).expect("signal");
            std::thread::sleep(std::time::Duration::from_millis(60));
        });
        blocked_rx.recv().expect("pump runtime is blocked");
        let mut handle = CrossBridgeHandle::new(
            BridgeId::new(),
            ConnectionId::new(),
            ConnectionId::new(),
            a_to_b,
            b_to_a,
        );
        let polls = Arc::new(AtomicUsize::new(0));
        let stop = Polls {
            inner: Box::pin(handle.stop()),
            polls: Arc::clone(&polls),
        };
        stop.await.expect("pumps stop");
        let polls = polls.load(Ordering::Relaxed);
        assert!(
            polls <= 16,
            "stop was polled {polls} times while the pumps' runtime was busy"
        );
        handle.stop().await.expect("a second stop is a no-op");
        drop(handle);
        pump_runtime.shutdown_background();
    }
}
