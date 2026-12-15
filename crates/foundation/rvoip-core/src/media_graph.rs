//! Bounded, one-source-to-many real-time media routing.
//!
//! A `MediaStream::frames_in()` receiver is intentionally single-take. The
//! media graph owns that receiver once and exposes dynamic sink routes so a
//! call peer, recorder, UCTP publisher, and MOQT publisher can observe the
//! same source without racing for frames.
//!
//! # Which codecs the graph carries
//!
//! PCMU and PCMA are always available. G.729, Opus, AMR-NB, and AMR-WB are
//! available through their matching crate features; `pcm_s16le` is the
//! internal linear format. Static codecs may resolve through
//! [`crate::bridge::codec_to_pt`]. Dynamic codecs use the payload type reported
//! by the transport, because that negotiated number is per call and is stamped
//! onto the frames the graph emits. AMR without a reported payload type is
//! therefore refused rather than mislabeled.
//!
//! The codec boundary and AMR payload-type decision are recorded in
//! `docs/MEDIA_GRAPH_CODECS.md`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock as StdRwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rvoip_media_core::codec::audio::{payload_type::PCM_S16LE, AudioCodec, PcmS16LeCodec};
#[cfg(feature = "g729")]
use rvoip_media_core::codec::audio::{G729Annexes, G729Codec, G729Config};
#[cfg(feature = "opus")]
use rvoip_media_core::codec::audio::{OpusApplication, OpusCodec, OpusConfig};
use rvoip_media_core::codec::factory::CodecFactory;
use rvoip_media_core::error::CodecError;
use rvoip_media_core::processing::format::{ConversionParams, FormatConverter, Resampler};
use rvoip_media_core::relay::controller::TelephoneEventFormat;
use rvoip_media_core::types::SampleRate;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::{AbortHandle, JoinHandle};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::bridge::codec_to_pt;
use crate::bridge::frame_pump::{bridge_telephone_event_payload_type, is_telephone_event_frame};
use crate::capability::CodecInfo;
use crate::error::{Result, RvoipError};
use crate::ids::MediaRouteId;
use crate::stream::{GatedFrameAdmission, GatedFrameInput, MediaFrame};

const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(1);
/// Error detail when the graph actor has already shut down.
pub(crate) const GRAPH_CLOSED: &str = "media graph is closed";
/// Error detail when the graph actor shut down before acknowledging a removal.
pub(crate) const GRAPH_REMOVAL_CANCELLED: &str = "media graph removal was cancelled";
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const SNAPSHOT_PUBLISH_INTERVAL: Duration = Duration::from_secs(1);
/// Maximum publication cadence for retained source-activity observations.
pub const MEDIA_GRAPH_ACTIVITY_OBSERVATION_INTERVAL: Duration = Duration::from_secs(1);
const RECENT_EVICTION_LIMIT: usize = 64;
const CONTROL_QUEUE_CAPACITY: usize = 256;
const SINK_EVENT_QUEUE_CAPACITY: usize = 256;

/// Default graph fanout ceiling. This admits the 1,000-listener direct UCTP
/// target while retaining 24 routes for the call peer, recorders, and other
/// operational observers.
pub const DEFAULT_MEDIA_GRAPH_MAX_SINKS: usize = 1_024;

/// Stable identifier for the lifetime of a media graph.
///
/// It is intentionally defined here rather than in the shared ID vocabulary:
/// a graph is an rvoip-core runtime concern, not a cross-adapter wire type.
#[derive(Clone, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct MediaGraphId(String);

impl MediaGraphId {
    pub fn new() -> Self {
        Self(format!("graph_{}", Uuid::new_v4().simple()))
    }

    pub fn from_string(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for MediaGraphId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for MediaGraphId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for MediaGraphId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MediaGraphId([redacted])")
    }
}

#[derive(Clone, Debug)]
pub struct MediaGraphPolicy {
    /// Maximum installed or queued sink routes. Admission is reserved before
    /// an add command enters the bounded control queue, so concurrent callers
    /// cannot oversubscribe the graph.
    pub max_sinks: usize,
    /// Frames buffered per sink before offers are dropped. **This is also a
    /// latency ceiling**, because a queue that fills does not drain back down
    /// on its own: for a real-time consumer, depth becomes added delay.
    ///
    /// It must absorb the gap between a source producing on its own schedule
    /// and a consumer not yet draining at line rate. Ten frames is 200 ms,
    /// which left almost no headroom while a freshly established peer started
    /// up: a bridge between a paced SIP leg and a WebSocket writer was
    /// observed dropping 36 of its first 50 offers because the writer's
    /// session task had not begun draining. 25 frames (500 ms) gives that
    /// headroom without letting a filled queue add a full second of delay.
    ///
    /// Note this is not the primary defence against establishment drops —
    /// [`Self::eviction_warmup`] is. Depth only reduces how much audio is lost
    /// while a consumer starts.
    pub sink_queue_frames: usize,
    /// Frames retained before the first sink is registered. The buffer is
    /// always bounded and drops its oldest frame on overflow.
    pub pre_sink_buffer_frames: usize,
    /// Rolling window over which a route's drop ratio is measured. After the
    /// warm-up, a route must also be observed in steady state for one full
    /// window before the ratio can evict it, so a single catch-up burst is not
    /// scored as chronic pressure.
    pub eviction_window: Duration,
    pub eviction_drop_ratio: f32,
    pub minimum_eviction_samples: usize,
    /// How long after a sink is installed its drops are excluded from the
    /// eviction window.
    ///
    /// Eviction exists to shed a *chronically* slow consumer. Without a
    /// warm-up it also sheds a healthy consumer that is merely slow to start,
    /// and with `minimum_eviction_samples` at 50 the heuristic can arm one
    /// second into a call. A live bridge was observed evicting a route after
    /// 36 drops in exactly 50 offers; tearing that route down unbridged the
    /// pair, which removed the *opposite* direction's route as well and left
    /// the caller in silence for the remaining 19 seconds.
    ///
    /// Drops during warm-up are still counted in `dropped_frames` and remain
    /// visible in [`MediaGraphSnapshot`]; only the eviction decision ignores
    /// them. Set to `Duration::ZERO` to arm immediately: that also skips the
    /// steady-state observation described on [`Self::eviction_window`].
    pub eviction_warmup: Duration,
    /// Lossless, ordered delivery for an exclusive application bridge.
    ///
    /// `None` (the default) keeps the real-time policy above: a full sink
    /// queue drops its oldest frame and a chronically slow consumer is
    /// evicted. `Some(stall)` instead stops reading the source while any sink
    /// queue (or, before the first sink, the pre-sink buffer) is full, so
    /// backpressure reaches the source's producer and no frame is dropped or
    /// reordered. A sink whose queue stays full for `stall` is evicted as a
    /// slow consumer, which fails the route observably instead of silently
    /// discarding speech. Explicit flushes (barge-in) still discard queued
    /// frames.
    ///
    /// One stalled sink holds every sink of the graph, so this is meant for
    /// unpaced protocol bridges such as Webex BYOVA to Vapi, not for fan-out
    /// to recorders or listeners. A stream asks for it through
    /// [`crate::stream::MediaStream::lossless_delivery_stall_timeout`].
    pub backpressure_stall_timeout: Option<Duration>,
}

impl Default for MediaGraphPolicy {
    fn default() -> Self {
        Self {
            max_sinks: DEFAULT_MEDIA_GRAPH_MAX_SINKS,
            // 500 ms: enough headroom for a bursty source and a slow-starting
            // consumer, bounded so a filled queue cannot become a second of
            // conversational delay. See the field documentation.
            sink_queue_frames: 25,
            pre_sink_buffer_frames: 10,
            eviction_window: Duration::from_secs(10),
            eviction_drop_ratio: 0.25,
            minimum_eviction_samples: 50,
            eviction_warmup: Duration::from_secs(3),
            backpressure_stall_timeout: None,
        }
    }
}

/// Latest coalesced proof that the graph consumed media from its single
/// authoritative source receiver.
///
/// `source_frames` is diagnostic only. Consumers that persist activity should
/// assign their own consecutive delivery generation because this retained
/// value can skip counts while they are backpressured.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MediaGraphActivityObservation {
    pub source_frames: u64,
    pub observed_at: DateTime<Utc>,
}

/// Current state of the graph's single source receiver.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaGraphSourceState {
    Open,
    Closed,
    Shutdown,
    Aborted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaGraphEvictionReason {
    SlowConsumer,
}

/// Why a managed media route reached its terminal state.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaGraphRouteTerminalReason {
    OwnerRemoved,
    TargetClosed,
    SlowConsumerEvicted,
    GraphShutdown,
    SourceClosed,
    GraphAborted,
}

/// Latest lifecycle state of a managed media route.
///
/// This is delivered through a Tokio watch channel, so observers retain one
/// bounded latest value rather than an unbounded event backlog.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaGraphRouteState {
    Pending,
    Active,
    Terminal(MediaGraphRouteTerminalReason),
}

/// Retained delivery evidence for one route. `settled` requires both terminal
/// routing and pump completion. Delivery means acceptance by the target channel,
/// not durable consumption by its receiver. A recording consumer must also drain
/// and validate its own target channel before finalization.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MediaRouteDeliverySnapshot {
    pub offered_frames: u64,
    pub delivered_frames: u64,
    pub settled: bool,
}

struct RouteDelivery {
    offered: AtomicU64,
    delivered: AtomicU64,
    pump_finished: AtomicBool,
    changed: watch::Sender<u64>,
}

impl Default for RouteDelivery {
    fn default() -> Self {
        let (changed, _) = watch::channel(0);
        Self {
            offered: AtomicU64::new(0),
            delivered: AtomicU64::new(0),
            pump_finished: AtomicBool::new(false),
            changed,
        }
    }
}

impl RouteDelivery {
    fn record_delivery(&self) {
        let delivered = self.delivered.fetch_add(1, Ordering::AcqRel) + 1;
        self.changed.send_replace(delivered);
    }

    /// Wait until this route's delivery task has ended, without polling: its
    /// [`DeliveryPumpGuard`] bumps `changed` after setting `pump_finished`.
    async fn wait_pump_finished(&self) {
        let mut changed = self.changed.subscribe();
        while !self.pump_finished.load(Ordering::SeqCst) {
            if changed.changed().await.is_err() {
                return;
            }
        }
    }
}

struct DeliveryPumpGuard(Arc<RouteDelivery>);
impl Drop for DeliveryPumpGuard {
    fn drop(&mut self) {
        self.0.pump_finished.store(true, Ordering::SeqCst);
        // Wake `wait_pump_finished`. Delivery observers re-check their own
        // counter, so the unchanged value is only a wake-up.
        self.0.changed.send_modify(|_| {});
    }
}

/// Cloneable lifecycle observer for one graph sink route.
///
/// Status observers do not own graph membership. Cloning this value never
/// extends the route's lifetime after its [`ManagedMediaRoute`] owner drops.
#[derive(Clone)]
pub struct MediaGraphRouteStatus {
    route_id: MediaRouteId,
    state: watch::Receiver<MediaGraphRouteState>,
    delivery: Arc<RouteDelivery>,
}

impl MediaGraphRouteStatus {
    /// Read bounded evidence retained after the graph has removed this route.
    pub fn delivery_snapshot(&self) -> MediaRouteDeliverySnapshot {
        let terminal = matches!(self.state(), MediaGraphRouteState::Terminal(_));
        let settled = terminal && self.delivery.pump_finished.load(Ordering::SeqCst);
        MediaRouteDeliverySnapshot {
            offered_frames: self.delivery.offered.load(Ordering::SeqCst),
            delivered_frames: self.delivery.delivered.load(Ordering::SeqCst),
            settled,
        }
    }

    pub fn id(&self) -> &MediaRouteId {
        &self.route_id
    }

    pub fn state(&self) -> MediaGraphRouteState {
        let state = *self.state.borrow();
        if matches!(state, MediaGraphRouteState::Terminal(_)) {
            return state;
        }
        let receiver = self.state.clone();
        if receiver.has_changed().is_err() {
            MediaGraphRouteState::Terminal(MediaGraphRouteTerminalReason::GraphAborted)
        } else {
            state
        }
    }

    /// Wait until the actor has installed the route. If the graph terminates
    /// first, return the retained terminal reason instead of hanging.
    pub async fn wait_active(&self) -> std::result::Result<(), MediaGraphRouteTerminalReason> {
        let mut receiver = self.state.clone();
        loop {
            match *receiver.borrow_and_update() {
                MediaGraphRouteState::Active => return Ok(()),
                MediaGraphRouteState::Terminal(reason) => return Err(reason),
                MediaGraphRouteState::Pending => {}
            }
            if receiver.changed().await.is_err() {
                return Err(MediaGraphRouteTerminalReason::GraphAborted);
            }
        }
    }

    pub async fn wait_terminal(&self) -> MediaGraphRouteTerminalReason {
        let mut receiver = self.state.clone();
        loop {
            if let MediaGraphRouteState::Terminal(reason) = *receiver.borrow_and_update() {
                return reason;
            }
            if receiver.changed().await.is_err() {
                return MediaGraphRouteTerminalReason::GraphAborted;
            }
        }
    }
}

/// Owning lease for a managed graph route.
///
/// Dropping this lease signals owner cancellation and best-effort queues a
/// fast removal command. The actor also observes cancellation during bounded
/// frame/periodic maintenance, so queue saturation cannot retain the route.
/// Callers may clone [`Self::status`] freely without keeping the route alive.
#[must_use = "dropping the managed route immediately removes its sink"]
pub struct ManagedMediaRoute {
    status: MediaGraphRouteStatus,
    commands: mpsc::Sender<Command>,
    owner_liveness: Arc<RouteOwnerLiveness>,
    delivery: Arc<RouteDelivery>,
    forwarding: Arc<RouteForwardingGate>,
    remove_on_drop: bool,
}

impl ManagedMediaRoute {
    pub fn id(&self) -> &MediaRouteId {
        self.status.id()
    }

    pub fn status(&self) -> MediaGraphRouteStatus {
        self.status.clone()
    }

    pub fn state(&self) -> MediaGraphRouteState {
        self.status.state()
    }

    /// Cut this lease off from its graph actor while its status still reads
    /// live: the race between graph teardown and the status update.
    #[cfg(test)]
    pub(crate) fn detach_from_graph_for_test(&mut self) {
        let (commands, _) = mpsc::channel(1);
        self.commands = commands;
    }

    pub async fn wait_active(&self) -> std::result::Result<(), MediaGraphRouteTerminalReason> {
        self.status.wait_active().await
    }

    pub async fn wait_terminal(&self) -> MediaGraphRouteTerminalReason {
        self.status.wait_terminal().await
    }

    /// Return the number of frames accepted by this route's target channel.
    ///
    /// The counter advances only after the cutover fence permits the frame and
    /// the target channel has reserved capacity. It therefore observes the
    /// graph-to-adapter delivery boundary rather than only a graph offer.
    pub fn delivered_frames(&self) -> u64 {
        self.delivery.delivered.load(Ordering::Acquire)
    }

    /// Wait until the target channel has accepted this route's first frame.
    ///
    /// If graph or target teardown wins first, return the retained terminal
    /// reason instead of leaving the caller blocked.
    pub async fn wait_for_first_delivery(
        &self,
    ) -> std::result::Result<(), MediaGraphRouteTerminalReason> {
        let mut delivery = self.delivery.changed.subscribe();
        loop {
            if self.delivered_frames() > 0 {
                return Ok(());
            }
            tokio::select! {
                changed = delivery.changed() => {
                    if changed.is_err() {
                        return Err(MediaGraphRouteTerminalReason::OwnerRemoved);
                    }
                }
                reason = self.status.wait_terminal() => return Err(reason),
            }
        }
    }

    /// Enable delivery for an installed route.
    ///
    /// Installation and forwarding are separate so an orchestrator can fully
    /// validate a replacement route before making it audible. The gate is
    /// deliberately synchronous and infallible: bridge ownership can switch
    /// old-off/new-on inside one generation-checked commit section.
    pub(crate) fn enable_forwarding(&self) {
        self.forwarding.set_enabled(true);
    }

    /// Stop all future delivery before returning.
    ///
    /// A sink worker takes the same cutover lock immediately before publishing
    /// to the adapter channel, so a worker that was waiting for capacity either
    /// publishes before this boundary or observes the disabled state and drops
    /// its frame afterward.
    pub(crate) fn disable_forwarding(&self) {
        self.forwarding.set_enabled(false);
    }

    /// Remove this route with actor acknowledgement. Clone [`Self::status`]
    /// first when the caller also wants to observe the retained terminal
    /// reason after consuming the owning lease.
    pub async fn remove(mut self) -> Result<bool> {
        let (ack, done) = oneshot::channel();
        tokio::time::timeout(
            SNAPSHOT_TIMEOUT,
            self.commands.send(Command::Remove {
                route_id: self.status.route_id.clone(),
                ack: Some(ack),
            }),
        )
        .await
        .map_err(|_| RvoipError::InvalidState("media graph command queue is full"))?
        .map_err(|_| RvoipError::InvalidState(GRAPH_CLOSED))?;
        self.remove_on_drop = false;
        tokio::time::timeout(SNAPSHOT_TIMEOUT, done)
            .await
            .map_err(|_| RvoipError::InvalidState("media graph removal timed out"))?
            .map_err(|_| RvoipError::InvalidState(GRAPH_REMOVAL_CANCELLED))
    }

    /// Detach a recording route and drain queued frames within two seconds.
    /// The target must be consumed concurrently. A false result means delivery
    /// was incomplete; the retained receipt describes any missing frames.
    pub async fn drain(self) -> Result<bool> {
        let (ack, done) = oneshot::channel();
        tokio::time::timeout(
            SNAPSHOT_TIMEOUT,
            self.commands.send(Command::Drain {
                route_id: self.status.route_id.clone(),
                ack,
            }),
        )
        .await
        .map_err(|_| RvoipError::InvalidState("recording drain queue timed out"))?
        .map_err(|_| RvoipError::InvalidState("recording graph is closed"))?;
        tokio::time::timeout(Duration::from_secs(3), done)
            .await
            .map_err(|_| RvoipError::InvalidState("recording drain timed out"))?
            .map_err(|_| RvoipError::InvalidState("recording drain cancelled"))
    }

    fn into_unmanaged_route_id(mut self) -> MediaRouteId {
        self.remove_on_drop = false;
        self.status.route_id.clone()
    }
}

impl Drop for ManagedMediaRoute {
    fn drop(&mut self) {
        if self.remove_on_drop {
            // The bounded control queue is only a fast path. The actor also
            // observes this signal during frame processing and its periodic
            // maintenance tick, so a full queue cannot retain an orphan.
            self.owner_liveness.cancel();
            let _ = self.commands.try_send(Command::Remove {
                route_id: self.status.route_id.clone(),
                ack: None,
            });
        }
    }
}

/// Last-known state for an active sink route.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaGraphSinkSnapshot {
    pub route_id: MediaRouteId,
    pub target_codec: CodecInfo,
    pub target_payload_type: u8,
    pub queue_depth: usize,
    pub queue_capacity: usize,
    pub offered_frames: u64,
    pub dropped_frames: u64,
    pub rolling_samples: usize,
    pub rolling_drops: usize,
    pub rolling_drop_ratio: f32,
}

/// Codec-group state. A source frame is transcoded at most once per group and
/// the resulting immutable payload is cloned cheaply into every member sink.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MediaGraphCodecGroupSnapshot {
    pub target_codec: CodecInfo,
    pub target_payload_type: u8,
    pub sink_routes: Vec<MediaRouteId>,
    pub transcoding: bool,
    pub source_frames_routed: u64,
    pub transcode_operations: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MediaGraphEvictionSnapshot {
    pub route_id: MediaRouteId,
    pub reason: MediaGraphEvictionReason,
    pub offered_frames: u64,
    pub dropped_frames: u64,
}

/// Point-in-time operational view of a graph.
///
/// The leading concurrent `MediaGraphHandle::snapshot` request places a
/// barrier on the graph command queue; concurrent followers coalesce onto the
/// retained view. `latest_snapshot_arc` is a cheap non-blocking last-known view
/// and remains available after the graph has stopped.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaGraphSnapshot {
    pub graph_id: MediaGraphId,
    pub source_state: MediaGraphSourceState,
    pub source_codec: CodecInfo,
    pub source_payload_type: u8,
    pub source_frames: u64,
    /// Frames consumed while the graph had no sinks. A non-zero value with
    /// `sinks` empty means media is being discarded, not that the source
    /// stopped.
    pub sinkless_frames: u64,
    pub sink_offers: u64,
    pub dropped_frames: u64,
    pub evictions: u64,
    pub transcode_operations: u64,
    pub transcode_errors: u64,
    pub sinks: Vec<MediaGraphSinkSnapshot>,
    pub codec_groups: Vec<MediaGraphCodecGroupSnapshot>,
    pub recent_evictions: Vec<MediaGraphEvictionSnapshot>,
}

#[derive(Clone)]
pub(crate) enum MediaSinkTarget {
    Legacy(mpsc::Sender<MediaFrame>),
    Peer(mpsc::Sender<rvoip_core_traits::peer_media::PeerMediaFrame>),
    /// A stream input whose consumer gate the route applies itself (see
    /// [`GatedFrameInput`]), so a frame goes straight into the consumer's
    /// channel instead of through the stream's own input pump.
    Gated(Arc<dyn GatedFrameInput>),
}

/// What an attempt to deliver a frame without waiting did (see
/// [`MediaSinkTarget::try_send_now`]).
enum InlineSend {
    /// The target took the frame. `true` when it crossed every fence (a
    /// delivery), `false` when a fence retired it, as the delivery task's
    /// `Ok(false)`.
    Delivered(bool),
    /// The route's peer generation does not own delivery: as a suppressed
    /// offer, nothing is counted.
    Suppressed,
    /// No room: the frame goes back to the caller, for the route's queue.
    Full(MediaFrame),
    /// The target is gone.
    Closed,
}

impl MediaSinkTarget {
    pub(crate) fn is_transport_fenced(&self) -> bool {
        matches!(self, Self::Peer(_))
    }
    pub(crate) fn for_stream(stream: &dyn crate::stream::MediaStream) -> Result<Self> {
        match stream.try_peer_frames_out() {
            Ok(sender) => Ok(Self::Peer(sender)),
            Err(RvoipError::NotImplemented(_)) => match stream.try_gated_frames_out() {
                Some(input) => Ok(Self::Gated(input)),
                None => stream.try_frames_out().map(Self::Legacy),
            },
            Err(error) => Err(error),
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        match self {
            Self::Legacy(tx) => tx.is_closed(),
            Self::Peer(tx) => tx.is_closed(),
            Self::Gated(input) => {
                input.channel().is_closed() || input.admission() == GatedFrameAdmission::Closed
            }
        }
    }

    /// Deliver without waiting, under the same fences as [`Self::send`]: the
    /// peer switch, the cutover gate and the target's own gate. A lane
    /// graph's actor uses it while the route's queue is idle, so frames keep
    /// the queue's order.
    fn try_send_now(
        &self,
        frame: MediaFrame,
        ticket: Option<&crate::bridge::peer_switch::PeerRouteTicket>,
        forwarding: &RouteForwardingGate,
    ) -> InlineSend {
        use crate::bridge::peer_switch::PeerTryReserve;
        match (self, ticket) {
            (Self::Legacy(tx), Some(ticket)) => match ticket.try_reserve(tx) {
                PeerTryReserve::Ready(permit) => {
                    permit.send(frame);
                    InlineSend::Delivered(true)
                }
                PeerTryReserve::Inactive => InlineSend::Suppressed,
                PeerTryReserve::Full => InlineSend::Full(frame),
                PeerTryReserve::Closed => InlineSend::Closed,
            },
            (Self::Legacy(tx), None) => forwarding.try_publish_now(tx, frame),
            (Self::Peer(tx), Some(ticket)) => match ticket.try_reserve(tx) {
                PeerTryReserve::Ready(permit) => {
                    permit.send(rvoip_core_traits::peer_media::PeerMediaFrame::new(
                        frame,
                        ticket.clone(),
                    ));
                    InlineSend::Delivered(true)
                }
                PeerTryReserve::Inactive => InlineSend::Suppressed,
                PeerTryReserve::Full => InlineSend::Full(frame),
                PeerTryReserve::Closed => InlineSend::Closed,
            },
            (Self::Peer(_), None) => InlineSend::Closed,
            (Self::Gated(input), Some(ticket)) => {
                if !ticket.is_active() {
                    return InlineSend::Suppressed;
                }
                match input.admission() {
                    GatedFrameAdmission::Closed => return InlineSend::Closed,
                    GatedFrameAdmission::Discard => return InlineSend::Delivered(true),
                    GatedFrameAdmission::Open => {}
                }
                match ticket.try_reserve(input.channel()) {
                    PeerTryReserve::Ready(permit) => {
                        permit.commit_with(|permit| input.commit(permit, frame));
                        InlineSend::Delivered(true)
                    }
                    PeerTryReserve::Inactive => InlineSend::Suppressed,
                    PeerTryReserve::Full => InlineSend::Full(frame),
                    PeerTryReserve::Closed => InlineSend::Closed,
                }
            }
            (Self::Gated(input), None) => forwarding.try_publish_gated(input.as_ref(), frame),
        }
    }

    async fn send(
        &self,
        frame: MediaFrame,
        ticket: Option<&crate::bridge::peer_switch::PeerRouteTicket>,
        forwarding: &RouteForwardingGate,
    ) -> std::result::Result<bool, ()> {
        match (self, ticket) {
            (Self::Legacy(tx), Some(ticket)) => ticket.forward(tx, frame).await.map_err(|_| ()),
            (Self::Legacy(tx), None) => forwarding.publish_fenced(tx, frame).await,
            (Self::Peer(tx), Some(ticket)) => {
                let frame =
                    rvoip_core_traits::peer_media::PeerMediaFrame::new(frame, ticket.clone());
                ticket.forward(tx, frame).await.map_err(|_| ())
            }
            (Self::Peer(_), None) => Err(()),
            (Self::Gated(input), Some(ticket)) => {
                if !ticket.is_active() {
                    return Ok(false);
                }
                match input.admission() {
                    GatedFrameAdmission::Closed => return Err(()),
                    // Taken and discarded, as the stream's own input pump
                    // takes a frame from its channel and drops it.
                    GatedFrameAdmission::Discard => return Ok(true),
                    GatedFrameAdmission::Open => {}
                }
                let forwarded = ticket
                    .forward_with(input.channel(), input.left_open(), |permit| {
                        input.commit(permit, frame)
                    })
                    .await
                    .map_err(|_| ())?;
                match forwarded {
                    // Committed or discarded under the gate, or discarded
                    // because the gate left `Open` while waiting for room:
                    // the stream accepted the frame either way.
                    crate::bridge::peer_switch::PeerForwarded::Committed(_)
                    | crate::bridge::peer_switch::PeerForwarded::Abandoned => Ok(true),
                    crate::bridge::peer_switch::PeerForwarded::Inactive => Ok(false),
                }
            }
            (Self::Gated(input), None) => forwarding.publish_gated(input.as_ref(), frame).await,
        }
    }
}

enum Command {
    Add {
        route_id: MediaRouteId,
        codec: CodecInfo,
        target: MediaSinkTarget,
        owner_liveness: Arc<RouteOwnerLiveness>,
        delivery: Arc<RouteDelivery>,
        forwarding: Arc<RouteForwardingGate>,
        admission: SinkAdmissionPermit,
        drain_on_close: bool,
        peer_ticket: Option<crate::bridge::peer_switch::PeerRouteTicket>,
    },
    Drain {
        route_id: MediaRouteId,
        ack: oneshot::Sender<bool>,
    },
    Remove {
        route_id: MediaRouteId,
        ack: Option<oneshot::Sender<bool>>,
    },
    /// Discard queued media on every sink. For barge-in: queued audio is stale
    /// the moment the far party starts speaking.
    Flush {
        ack: Option<oneshot::Sender<usize>>,
    },
    UpdateSourceCodec {
        codec: CodecInfo,
        source_pt: u8,
        ack: oneshot::Sender<Result<()>>,
    },
    UpdateSinkCodec {
        route_id: MediaRouteId,
        codec: CodecInfo,
        target_pt: u8,
        ack: oneshot::Sender<Result<()>>,
    },
    /// The RFC 4733 telephone-event format the source leg negotiated.
    SetSourceTelephoneEvent {
        telephone_event: Option<TelephoneEventFormat>,
        ack: oneshot::Sender<Result<()>>,
    },
    /// Compatibility command for the original payload-type based API.
    UpdateRoute {
        route_id: MediaRouteId,
        source_codec: CodecInfo,
        source_pt: u8,
        target_codec: CodecInfo,
        target_pt: u8,
        ack: oneshot::Sender<Result<()>>,
    },
    Snapshot(oneshot::Sender<Arc<MediaGraphSnapshot>>),
    Shutdown,
}

type RetainedSnapshot = Arc<StdRwLock<Arc<MediaGraphSnapshot>>>;
/// Sink delivery tasks by join handle, so graph teardown can await their exit.
type SinkTaskRegistry = Arc<Mutex<Vec<JoinHandle<()>>>>;
type RouteStatusRegistry = Arc<Mutex<HashMap<MediaRouteId, watch::Sender<MediaGraphRouteState>>>>;

#[derive(Default)]
struct RouteOwnerLiveness {
    cancelled: AtomicBool,
}

impl RouteOwnerLiveness {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Linearization gate for media-route cutover.
///
/// The atomic is the cheap source hot-path check. The mutex is taken only by
/// bridge cutover and by a sink worker after it has reserved target capacity;
/// it closes the race where an old worker is blocked in `send().await` while a
/// replacement is promoted.
struct RouteForwardingGate {
    enabled: AtomicBool,
    buffer_while_disabled: bool,
    cutover: Mutex<()>,
    activation: watch::Sender<bool>,
}

impl RouteForwardingGate {
    fn new(enabled: bool, buffer_while_disabled: bool) -> Self {
        let (activation, _) = watch::channel(enabled);
        Self {
            enabled: AtomicBool::new(enabled),
            buffer_while_disabled,
            cutover: Mutex::new(()),
            activation,
        }
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn set_enabled(&self, enabled: bool) {
        let _guard = self
            .cutover
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.enabled.store(enabled, Ordering::Release);
        self.activation.send_replace(enabled);
    }

    fn accepts_while_disabled(&self) -> bool {
        self.buffer_while_disabled
    }

    async fn wait_until_enabled(&self) {
        if self.is_enabled() {
            return;
        }
        let mut activation = self.activation.subscribe();
        while !*activation.borrow_and_update() {
            if activation.changed().await.is_err() {
                return;
            }
        }
    }

    /// Resolve once this route is quiesced.
    ///
    /// A closed activation channel means the gate outlived its route, which
    /// is not a cutover, so this never resolves in that case and lets the
    /// racing capacity reservation decide.
    async fn wait_until_disabled(&self) {
        let mut activation = self.activation.subscribe();
        loop {
            if !*activation.borrow_and_update() {
                return;
            }
            if activation.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    /// Publish one frame under the cutover gate.
    ///
    /// Reserving capacity and committing the frame are separate steps so a
    /// cutover can retire work that is only waiting for room in the target.
    /// The commit decision is taken under the same mutex as [`Self::set_enabled`],
    /// so a worker either publishes before the cutover or abandons its frame;
    /// it can never publish after one. A route that buffers while disabled is
    /// paused rather than retired, so it keeps its send.
    async fn publish_fenced<T>(
        &self,
        target: &mpsc::Sender<T>,
        frame: T,
    ) -> std::result::Result<bool, ()> {
        if self.buffer_while_disabled {
            return target.send(frame).await.map(|()| true).map_err(|_| ());
        }
        let permit = tokio::select! {
            biased;
            () = self.wait_until_disabled() => return Ok(false),
            capacity = target.reserve() => match capacity {
                Ok(permit) => permit,
                Err(_) => return Err(()),
            },
        };
        let _cutover = self
            .cutover
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.enabled.load(Ordering::Acquire) {
            return Ok(false);
        }
        permit.send(frame);
        Ok(true)
    }

    /// [`Self::publish_fenced`] into a gated stream input.
    ///
    /// The input's gate is checked first and rechecked at commit. A frame
    /// whose gate leaves `Open` while it waits for room is discarded and
    /// counts as accepted, as the stream's input pump would discard it.
    async fn publish_gated(
        &self,
        input: &dyn GatedFrameInput,
        frame: MediaFrame,
    ) -> std::result::Result<bool, ()> {
        match input.admission() {
            GatedFrameAdmission::Closed => return Err(()),
            GatedFrameAdmission::Discard => return Ok(true),
            GatedFrameAdmission::Open => {}
        }
        if self.buffer_while_disabled {
            let permit = tokio::select! {
                biased;
                () = input.left_open() => return Ok(true),
                capacity = input.channel().reserve() => match capacity {
                    Ok(permit) => permit,
                    Err(_) => return Err(()),
                },
            };
            input.commit(permit, frame);
            return Ok(true);
        }
        let permit = tokio::select! {
            biased;
            () = self.wait_until_disabled() => return Ok(false),
            () = input.left_open() => return Ok(true),
            capacity = input.channel().reserve() => match capacity {
                Ok(permit) => permit,
                Err(_) => return Err(()),
            },
        };
        let _cutover = self
            .cutover
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.enabled.load(Ordering::Acquire) {
            return Ok(false);
        }
        input.commit(permit, frame);
        Ok(true)
    }

    /// [`Self::publish_fenced`] without waiting.
    fn try_publish_now(&self, target: &mpsc::Sender<MediaFrame>, frame: MediaFrame) -> InlineSend {
        if self.buffer_while_disabled {
            return match target.try_send(frame) {
                Ok(()) => InlineSend::Delivered(true),
                Err(mpsc::error::TrySendError::Full(frame)) => InlineSend::Full(frame),
                Err(mpsc::error::TrySendError::Closed(_)) => InlineSend::Closed,
            };
        }
        if !self.is_enabled() {
            return InlineSend::Delivered(false);
        }
        let permit = match target.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(())) => return InlineSend::Full(frame),
            Err(mpsc::error::TrySendError::Closed(())) => return InlineSend::Closed,
        };
        let _cutover = self
            .cutover
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.enabled.load(Ordering::Acquire) {
            return InlineSend::Delivered(false);
        }
        permit.send(frame);
        InlineSend::Delivered(true)
    }

    /// [`Self::publish_gated`] without waiting.
    fn try_publish_gated(&self, input: &dyn GatedFrameInput, frame: MediaFrame) -> InlineSend {
        match input.admission() {
            GatedFrameAdmission::Closed => return InlineSend::Closed,
            GatedFrameAdmission::Discard => return InlineSend::Delivered(true),
            GatedFrameAdmission::Open => {}
        }
        if !self.buffer_while_disabled && !self.is_enabled() {
            return InlineSend::Delivered(false);
        }
        let permit = match input.channel().try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(())) => return InlineSend::Full(frame),
            Err(mpsc::error::TrySendError::Closed(())) => return InlineSend::Closed,
        };
        if self.buffer_while_disabled {
            input.commit(permit, frame);
            return InlineSend::Delivered(true);
        }
        let _cutover = self
            .cutover
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.enabled.load(Ordering::Acquire) {
            return InlineSend::Delivered(false);
        }
        input.commit(permit, frame);
        InlineSend::Delivered(true)
    }
}

struct SinkAdmissionState {
    in_use: AtomicUsize,
    maximum: usize,
}

impl SinkAdmissionState {
    fn new(maximum: usize) -> Self {
        Self {
            in_use: AtomicUsize::new(0),
            maximum,
        }
    }

    fn try_acquire(self: &Arc<Self>) -> Option<SinkAdmissionPermit> {
        let mut in_use = self.in_use.load(Ordering::Acquire);
        loop {
            if in_use >= self.maximum {
                return None;
            }
            match self.in_use.compare_exchange_weak(
                in_use,
                in_use + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(SinkAdmissionPermit {
                        state: Arc::clone(self),
                    });
                }
                Err(observed) => in_use = observed,
            }
        }
    }
}

struct SinkAdmissionPermit {
    state: Arc<SinkAdmissionState>,
}

impl Drop for SinkAdmissionPermit {
    fn drop(&mut self) {
        let previous = self.state.in_use.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous > 0, "media graph sink admission underflow");
    }
}

#[derive(Clone)]
pub struct MediaGraphHandle {
    graph_id: MediaGraphId,
    commands: mpsc::Sender<Command>,
    abort: AbortHandle,
    /// The actor's join handle, shared by every clone of this handle. A
    /// waiter awaits it under the lock and clears the slot once it has
    /// completed, because a `JoinHandle` must not be polled after that.
    actor_join: Arc<tokio::sync::Mutex<Option<JoinHandle<()>>>>,
    latest_snapshot: RetainedSnapshot,
    snapshot_in_flight: Arc<AtomicBool>,
    completion: watch::Receiver<Option<MediaGraphSourceState>>,
    activity: watch::Receiver<Option<MediaGraphActivityObservation>>,
    route_statuses: RouteStatusRegistry,
    sink_admission: Arc<SinkAdmissionState>,
}

struct MediaGraphShutdownGuard {
    actor: AbortHandle,
    armed: bool,
}

impl MediaGraphShutdownGuard {
    fn new(actor: AbortHandle) -> Self {
        Self { actor, armed: true }
    }

    fn complete(&mut self) {
        self.armed = false;
    }
}

impl Drop for MediaGraphShutdownGuard {
    fn drop(&mut self) {
        if self.armed {
            self.actor.abort();
        }
    }
}

impl MediaGraphHandle {
    pub fn id(&self) -> &MediaGraphId {
        &self.graph_id
    }

    /// Subscribe to a bounded retained source-activity observation.
    ///
    /// The graph publishes at most one value per configured observation
    /// interval and overwrites an unread value with the newest one. A slow
    /// observer therefore cannot stall or grow memory in the media path.
    pub fn subscribe_activity(&self) -> watch::Receiver<Option<MediaGraphActivityObservation>> {
        self.activity.clone()
    }

    pub fn add_sink(
        &self,
        codec: CodecInfo,
        target: mpsc::Sender<MediaFrame>,
    ) -> Result<MediaRouteId> {
        self.add_managed_sink(codec, target)
            .map(ManagedMediaRoute::into_unmanaged_route_id)
    }

    /// Add a sink and retain a bounded, cloneable lifecycle observer for it.
    /// The legacy [`Self::add_sink`] API remains a route-ID-only wrapper.
    pub fn add_managed_sink(
        &self,
        codec: CodecInfo,
        target: mpsc::Sender<MediaFrame>,
    ) -> Result<ManagedMediaRoute> {
        self.add_sink_internal(
            codec,
            MediaSinkTarget::Legacy(target),
            false,
            None,
            true,
            false,
        )
    }

    /// Recording-only route: source EOF drains its bounded queue before shutdown.
    /// Call `ManagedMediaRoute::drain` for explicit stop while consuming the target.
    pub fn add_recording_sink(
        &self,
        codec: CodecInfo,
        target: mpsc::Sender<MediaFrame>,
    ) -> Result<ManagedMediaRoute> {
        self.add_sink_internal(
            codec,
            MediaSinkTarget::Legacy(target),
            true,
            None,
            true,
            false,
        )
    }

    /// Install and validate a managed sink while keeping it silent.
    #[cfg(test)]
    pub(crate) fn add_dormant_managed_sink(
        &self,
        codec: CodecInfo,
        target: mpsc::Sender<MediaFrame>,
    ) -> Result<ManagedMediaRoute> {
        self.add_sink_internal(
            codec,
            MediaSinkTarget::Legacy(target),
            false,
            None,
            false,
            false,
        )
    }

    /// Install a silent route that retains a bounded setup window until its
    /// first activation.
    ///
    /// Initial bridges use this variant because a freshly activated source
    /// may produce immediately after outbound connection activation. The
    /// graph's existing bounded sink queue holds those frames until the bridge
    /// ownership commit enables forwarding. Replacement candidates use
    /// [`Self::add_dormant_managed_sink`] instead so pre-promotion media is
    /// discarded and can never be replayed to the candidate.
    #[cfg(test)]
    pub(crate) fn add_buffering_dormant_managed_sink(
        &self,
        codec: CodecInfo,
        target: mpsc::Sender<MediaFrame>,
    ) -> Result<ManagedMediaRoute> {
        self.add_sink_internal(
            codec,
            MediaSinkTarget::Legacy(target),
            false,
            None,
            false,
            true,
        )
    }

    /// Stage a speaking route behind a shared peer-switch boundary. Recording
    /// routes must use their independent recording sink, never this gate.
    pub fn add_peer_sink(
        &self,
        codec: CodecInfo,
        target: mpsc::Sender<MediaFrame>,
        ticket: crate::bridge::peer_switch::PeerRouteTicket,
    ) -> Result<ManagedMediaRoute> {
        self.add_peer_sink_target(codec, MediaSinkTarget::Legacy(target), ticket)
    }

    pub(crate) fn add_peer_sink_target(
        &self,
        codec: CodecInfo,
        target: MediaSinkTarget,
        ticket: crate::bridge::peer_switch::PeerRouteTicket,
    ) -> Result<ManagedMediaRoute> {
        self.add_sink_internal(codec, target, false, Some(ticket), true, false)
    }

    pub(crate) fn add_dormant_peer_sink_target(
        &self,
        codec: CodecInfo,
        target: MediaSinkTarget,
        ticket: crate::bridge::peer_switch::PeerRouteTicket,
        buffer_before_commit: bool,
    ) -> Result<ManagedMediaRoute> {
        self.add_sink_internal(
            codec,
            target,
            false,
            Some(ticket),
            false,
            buffer_before_commit,
        )
    }

    fn add_sink_internal(
        &self,
        codec: CodecInfo,
        target: MediaSinkTarget,
        drain_on_close: bool,
        peer_ticket: Option<crate::bridge::peer_switch::PeerRouteTicket>,
        forwarding_enabled: bool,
        buffer_while_disabled: bool,
    ) -> Result<ManagedMediaRoute> {
        admit_codec(&codec)?;
        let Some(admission) = self.sink_admission.try_acquire() else {
            metrics::counter!(
                "rvoip_media_graph_sink_admission_rejections_total",
                "reason" => "max-sinks"
            )
            .increment(1);
            return Err(RvoipError::AdmissionRejected(
                "media graph maximum sink count reached",
            ));
        };
        let route_id = MediaRouteId::new();
        let (status_tx, status_rx) = watch::channel(MediaGraphRouteState::Pending);
        let owner_liveness = Arc::new(RouteOwnerLiveness::default());
        let delivery = Arc::new(RouteDelivery::default());
        let forwarding = Arc::new(RouteForwardingGate::new(
            forwarding_enabled,
            buffer_while_disabled,
        ));
        self.route_statuses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(route_id.clone(), status_tx);
        if let Err(error) = self.commands.try_send(Command::Add {
            route_id: route_id.clone(),
            codec,
            target,
            owner_liveness: Arc::clone(&owner_liveness),
            delivery: Arc::clone(&delivery),
            forwarding: Arc::clone(&forwarding),
            admission,
            drain_on_close,
            peer_ticket,
        }) {
            self.route_statuses
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&route_id);
            return Err(map_try_send_error(error));
        }
        Ok(ManagedMediaRoute {
            status: MediaGraphRouteStatus {
                route_id,
                state: status_rx,
                delivery: Arc::clone(&delivery),
            },
            commands: self.commands.clone(),
            owner_liveness,
            delivery,
            forwarding,
            remove_on_drop: true,
        })
    }

    /// Queue a removal command. The return value reports whether the command
    /// was accepted, not whether the route existed. Use
    /// `remove_sink_and_wait` when route-existence acknowledgement matters.
    /// Discard queued media on every sink, returning how many frames went.
    ///
    /// For barge-in. Queued audio is stale the instant the far party starts
    /// speaking, and without this the jitter-buffer depth becomes the barge-in
    /// latency floor. Best-effort: a full control queue means the flush is
    /// skipped rather than blocking the caller.
    pub fn flush_sinks(&self) -> bool {
        self.commands.try_send(Command::Flush { ack: None }).is_ok()
    }

    /// As [`Self::flush_sinks`], awaiting the actor and reporting the count.
    pub async fn flush_sinks_and_wait(&self) -> Result<usize> {
        let (ack, done) = oneshot::channel();
        self.send_control(Command::Flush { ack: Some(ack) }).await?;
        done.await
            .map_err(|_| RvoipError::InvalidState("media graph actor stopped during flush"))
    }

    pub fn remove_sink(&self, route_id: MediaRouteId) -> bool {
        self.commands
            .try_send(Command::Remove {
                route_id,
                ack: None,
            })
            .is_ok()
    }

    pub async fn remove_sink_and_wait(&self, route_id: MediaRouteId) -> Result<bool> {
        let (ack, done) = oneshot::channel();
        self.send_control(Command::Remove {
            route_id,
            ack: Some(ack),
        })
        .await?;
        tokio::time::timeout(SNAPSHOT_TIMEOUT, done)
            .await
            .map_err(|_| RvoipError::InvalidState("media graph removal timed out"))?
            .map_err(|_| RvoipError::InvalidState(GRAPH_REMOVAL_CANCELLED))
    }

    /// Update the source codec and rebuild every codec group's transcoder.
    pub async fn update_source_codec(&self, codec: CodecInfo) -> Result<()> {
        let source_pt = admit_codec(&codec)?;
        let (ack, done) = oneshot::channel();
        self.send_control(Command::UpdateSourceCodec {
            codec,
            source_pt,
            ack,
        })
        .await?;
        await_update(done).await
    }

    /// Move one sink to the codec group represented by `codec`.
    pub async fn update_sink_codec(&self, route_id: MediaRouteId, codec: CodecInfo) -> Result<()> {
        let target_pt = admit_codec(&codec)?;
        let (ack, done) = oneshot::channel();
        self.send_control(Command::UpdateSinkCodec {
            route_id,
            codec,
            target_pt,
            ack,
        })
        .await?;
        await_update(done).await
    }

    /// Set the RFC 4733 telephone-event format the source leg negotiated,
    /// or `None` when it negotiated none.
    ///
    /// The graph passes source frames on the telephone-event payload type
    /// through to every sink untranscoded, and routes every other frame as
    /// the source codec's media. Which payload type that is follows the rule
    /// `rvoip-media-core` applies to an RTP session's receive path
    /// ([`crate::bridge::frame_pump::bridge_telephone_event_payload_type`]):
    ///
    /// - negotiated: its payload type, and no other (101 included);
    /// - none negotiated (the default until this is called): 101, unless 101
    ///   is the source codec's payload type, in which case none is.
    ///
    /// The format is kept across [`Self::update_source_codec`], which
    /// re-applies the rule to the new source payload type. Takes effect from
    /// the next source frame.
    pub async fn set_source_telephone_event(
        &self,
        telephone_event: Option<TelephoneEventFormat>,
    ) -> Result<()> {
        let (ack, done) = oneshot::channel();
        self.send_control(Command::SetSourceTelephoneEvent {
            telephone_event,
            ack,
        })
        .await?;
        await_update(done).await
    }

    /// Compatibility wrapper for callers that still renegotiate with RTP
    /// payload types. New code should call `update_source_codec` and
    /// `update_sink_codec` independently.
    pub async fn update_route(
        &self,
        route_id: MediaRouteId,
        source_pt: u8,
        target_pt: u8,
    ) -> Result<()> {
        let source_codec = codec_for_payload_type(source_pt)
            .ok_or_else(|| RvoipError::UnsupportedCodec(format!("rtp-payload-type-{source_pt}")))?;
        let target_codec = codec_for_payload_type(target_pt)
            .ok_or_else(|| RvoipError::UnsupportedCodec(format!("rtp-payload-type-{target_pt}")))?;
        let (ack, done) = oneshot::channel();
        self.send_control(Command::UpdateRoute {
            route_id,
            source_codec,
            source_pt,
            target_codec,
            target_pt,
            ack,
        })
        .await?;
        await_update(done).await
    }

    /// Return a command-barrier-consistent snapshot when this call leads a
    /// snapshot batch, a coalesced retained snapshot when another request is
    /// already pending, or the final retained snapshot after shutdown.
    pub async fn snapshot(&self) -> MediaGraphSnapshot {
        (*self.snapshot_arc().await).clone()
    }

    /// Arc-returning snapshot API for high-frequency diagnostics. Concurrent
    /// callers coalesce behind at most one actor request; followers receive the
    /// retained snapshot instead of growing the control queue.
    pub async fn snapshot_arc(&self) -> Arc<MediaGraphSnapshot> {
        if self
            .snapshot_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return self.latest_snapshot_arc();
        }
        let _request_guard = SnapshotRequestGuard(Arc::clone(&self.snapshot_in_flight));
        let (send, receive) = oneshot::channel();
        if self.commands.try_send(Command::Snapshot(send)).is_ok() {
            if let Ok(Ok(snapshot)) = tokio::time::timeout(SNAPSHOT_TIMEOUT, receive).await {
                return snapshot;
            }
        }
        self.latest_snapshot_arc()
    }

    /// Return the most recently published snapshot without waiting on the
    /// graph actor.
    pub fn latest_snapshot(&self) -> MediaGraphSnapshot {
        (*self.latest_snapshot_arc()).clone()
    }

    /// Cheap retained-snapshot access. The read lock is held only long enough
    /// to clone an Arc; callers never contend while inspecting its contents.
    pub fn latest_snapshot_arc(&self) -> Arc<MediaGraphSnapshot> {
        read_snapshot(&self.latest_snapshot)
    }

    pub fn shutdown(&self) {
        if matches!(
            self.commands.try_send(Command::Shutdown),
            Err(mpsc::error::TrySendError::Full(_))
        ) {
            // A saturated control plane must not make shutdown impossible.
            self.abort.abort();
        }
    }

    /// Request graceful shutdown and wait for both the graph actor and every
    /// sink-forwarding task to converge on a terminal state.
    pub async fn shutdown_and_wait(&self) -> Result<MediaGraphSourceState> {
        self.shutdown_and_wait_with_timeout(SHUTDOWN_TIMEOUT).await
    }

    async fn shutdown_and_wait_with_timeout(
        &self,
        graceful_timeout: Duration,
    ) -> Result<MediaGraphSourceState> {
        self.shutdown();
        // If teardown itself is cancelled, the removed graph must not keep
        // running without an owner. The terminal guard inside the actor
        // publishes Aborted state and cancels every sink task.
        let mut shutdown_guard = MediaGraphShutdownGuard::new(self.abort.clone());
        match tokio::time::timeout(graceful_timeout, self.wait_closed_unbounded()).await {
            Ok(result) => {
                shutdown_guard.complete();
                result
            }
            Err(_) => {
                // The graph has already been removed from its orchestrator
                // registry by teardown. Retaining a live actor here would
                // orphan its source receiver and sink tasks, so force abort
                // and own convergence before surfacing the failed graceful
                // shutdown to the caller.
                self.abort.abort();
                let result = match tokio::time::timeout(
                    SNAPSHOT_TIMEOUT,
                    self.wait_closed_unbounded(),
                )
                .await
                {
                    Ok(Ok(_)) => Err(RvoipError::InvalidState(
                        "media graph shutdown timed out; actor was aborted",
                    )),
                    Ok(Err(_)) => Err(RvoipError::InvalidState(
                        "media graph shutdown timed out; abort completion was dropped",
                    )),
                    Err(_) => Err(RvoipError::InvalidState(
                        "media graph shutdown timed out; actor abort did not converge",
                    )),
                };
                shutdown_guard.complete();
                result
            }
        }
    }

    /// Wait for graph and sink-task convergence without initiating shutdown.
    pub async fn wait_closed(&self) -> Result<MediaGraphSourceState> {
        tokio::time::timeout(SHUTDOWN_TIMEOUT, self.wait_closed_unbounded())
            .await
            .map_err(|_| RvoipError::InvalidState("media graph shutdown timed out"))?
    }

    async fn wait_closed_unbounded(&self) -> Result<MediaGraphSourceState> {
        let mut completion = self.completion.clone();
        let state = loop {
            if let Some(state) = *completion.borrow() {
                break state;
            }
            completion
                .changed()
                .await
                .map_err(|_| RvoipError::InvalidState("media graph completion was dropped"))?;
        };
        // Await the actor's exit rather than spinning on `is_finished`: the
        // actor may run on another runtime, and the spin kept this worker busy
        // for as long as that runtime took to finish it. Cancel-safe: the
        // handle stays in its slot until it has completed.
        let mut actor = self.actor_join.lock().await;
        if let Some(join) = actor.as_mut() {
            let _ = join.await;
            *actor = None;
        }
        Ok(state)
    }

    pub fn abort_handle(&self) -> AbortHandle {
        self.abort.clone()
    }

    async fn send_control(&self, command: Command) -> Result<()> {
        tokio::time::timeout(SNAPSHOT_TIMEOUT, self.commands.send(command))
            .await
            .map_err(|_| RvoipError::InvalidState("media graph command queue is full"))?
            .map_err(|_| RvoipError::InvalidState(GRAPH_CLOSED))
    }
}

struct SnapshotRequestGuard(Arc<AtomicBool>);

impl Drop for SnapshotRequestGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn map_try_send_error(error: mpsc::error::TrySendError<Command>) -> RvoipError {
    match error {
        mpsc::error::TrySendError::Full(_) => {
            RvoipError::InvalidState("media graph command queue is full")
        }
        mpsc::error::TrySendError::Closed(_) => RvoipError::InvalidState(GRAPH_CLOSED),
    }
}

fn payload_type_for_codec(codec: &CodecInfo) -> Option<u8> {
    // A reported payload type wins over the name table, which is what lets a
    // dynamic codec in at all: its number is chosen per call, so there is no
    // row that could describe it. AMR routinely negotiates two at once that
    // differ only in `octet-align`, and this key is stamped onto the frames
    // the graph emits — deriving it from the name would put the wrong number
    // on the wire for one of them.
    codec
        .payload_type
        .or_else(|| codec_to_pt(codec.name.trim()))
}

/// Validate codec identity before transferring ownership of a stream's
/// single-consumer receiver into a graph.
///
/// Having a payload type is necessary but not sufficient. Before this field
/// existed, a resolvable key implied a buildable codec, because keys came from
/// a table of five codecs the graph could all construct. Now a transport can
/// report any number, so admission has to end in a codec that actually exists
/// — otherwise a typo in a codec name would be accepted here and fail
/// somewhere downstream, which is the "quietly half-works" outcome the whole
/// boundary is meant to avoid.
///
/// The codec built here is discarded. That is one construction per stream
/// admission, not per frame.
pub fn validate_media_graph_codec(codec: &CodecInfo) -> Result<()> {
    admit_codec(codec).map(|_| ())
}

/// Resolve a codec's graph key and prove the codec behind it can be built.
///
/// Every entry point goes through here so the two checks cannot drift apart;
/// each one previously resolved the key alone, which was sufficient only while
/// keys came from a fixed table of buildable codecs.
fn admit_codec(codec: &CodecInfo) -> Result<u8> {
    let payload_type = payload_type_for_codec(codec)
        .ok_or_else(|| RvoipError::UnsupportedCodec(codec.name.clone()))?;
    create_configured_codec(codec, payload_type)
        .map(|_| payload_type)
        .map_err(|_| RvoipError::UnsupportedCodec(codec.name.clone()))
}

async fn await_update(done: oneshot::Receiver<Result<()>>) -> Result<()> {
    tokio::time::timeout(SNAPSHOT_TIMEOUT, done)
        .await
        .map_err(|_| RvoipError::InvalidState("media graph update timed out"))?
        .map_err(|_| RvoipError::InvalidState("media graph update was cancelled"))?
}

struct SinkQueueState {
    frames: VecDeque<MediaFrame>,
    closed: bool,
    /// The delivery task holds a frame it took from this queue and has not
    /// settled yet. Only tracked for a route with an inline target.
    in_flight: bool,
}

struct SinkQueue {
    peer_ticket: Option<crate::bridge::peer_switch::PeerRouteTicket>,
    capacity: usize,
    state: Mutex<SinkQueueState>,
    notify: Notify,
    /// The route's target, for the graph actor to deliver to directly while
    /// this queue is idle (a lane-inline graph). `None` for every route of
    /// any other graph.
    inline_target: Option<MediaSinkTarget>,
    /// Signalled whenever this queue frees a slot, so a backpressured graph
    /// actor resumes reading its source. `Some` only for a lossless graph
    /// (see [`MediaGraphPolicy::backpressure_stall_timeout`]), whose offers
    /// never drop: the actor stops reading the source while any queue is full.
    capacity_signal: Option<Arc<Notify>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OfferResult {
    Suppressed,
    Enqueued,
    DroppedOldest,
    Closed,
}

impl SinkQueue {
    #[cfg(test)]
    fn new(capacity: usize) -> Self {
        Self::with_peer_ticket(capacity, None)
    }

    #[cfg(test)]
    fn with_peer_ticket(
        capacity: usize,
        peer_ticket: Option<crate::bridge::peer_switch::PeerRouteTicket>,
    ) -> Self {
        Self::with_inline_target(capacity, peer_ticket, None, None)
    }

    fn with_inline_target(
        capacity: usize,
        peer_ticket: Option<crate::bridge::peer_switch::PeerRouteTicket>,
        inline_target: Option<MediaSinkTarget>,
        capacity_signal: Option<Arc<Notify>>,
    ) -> Self {
        let capacity = capacity.max(1);
        Self {
            peer_ticket,
            capacity,
            state: Mutex::new(SinkQueueState {
                frames: VecDeque::with_capacity(capacity),
                closed: false,
                in_flight: false,
            }),
            notify: Notify::new(),
            inline_target,
            capacity_signal,
        }
    }

    /// A lossless queue at or above capacity holds its graph's source.
    fn is_backpressured(&self) -> bool {
        self.capacity_signal.is_some() && self.depth() >= self.capacity
    }

    fn signal_capacity(&self) {
        if let Some(signal) = self.capacity_signal.as_ref() {
            signal.notify_one();
        }
    }

    /// Nothing queued and nothing being delivered, so a frame the actor
    /// delivers directly now cannot overtake an earlier one. Only the actor
    /// adds frames, so the answer cannot go stale towards "idle".
    fn is_idle(&self) -> bool {
        let state = self.state.lock().expect("media sink queue poisoned");
        !state.closed && !state.in_flight && state.frames.is_empty()
    }

    /// The delivery task settled the frame it took (delivered, retired by a
    /// fence, or skipped).
    fn finish_delivery(&self) {
        if self.inline_target.is_some() {
            self.state
                .lock()
                .expect("media sink queue poisoned")
                .in_flight = false;
        }
    }

    /// Enqueue without awaiting a slow sink. The oldest queued frame is
    /// discarded when full so the sink always sees the freshest media.
    fn offer(&self, frame: MediaFrame) -> OfferResult {
        if self
            .peer_ticket
            .as_ref()
            .is_some_and(|ticket| !ticket.is_active())
        {
            return OfferResult::Suppressed;
        }
        let result = {
            let mut state = self.state.lock().expect("media sink queue poisoned");
            if state.closed {
                return OfferResult::Closed;
            }
            // A lossless queue never discards: its actor stops reading the
            // source while the queue is full, so a transcoder's re-framed run
            // is the only way past capacity and it remains bounded.
            let result = if state.frames.len() >= self.capacity && self.capacity_signal.is_none() {
                state.frames.pop_front();
                OfferResult::DroppedOldest
            } else {
                OfferResult::Enqueued
            };
            state.frames.push_back(frame);
            result
        };
        self.notify.notify_one();
        result
    }

    /// Discard everything queued, returning how many frames were dropped.
    ///
    /// Used for barge-in: when the far party starts speaking, audio already
    /// queued for playout is stale and must not continue. Without this, the
    /// jitter buffer depth becomes the barge-in latency floor.
    fn flush(&self) -> usize {
        let mut state = self.state.lock().expect("media sink queue poisoned");
        let dropped = state.frames.len();
        state.frames.clear();
        drop(state);
        self.signal_capacity();
        dropped
    }

    async fn receive(&self) -> Option<MediaFrame> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let closed = {
                let mut state = self.state.lock().expect("media sink queue poisoned");
                if let Some(frame) = state.frames.pop_front() {
                    if self.inline_target.is_some() {
                        state.in_flight = true;
                    }
                    drop(state);
                    self.signal_capacity();
                    return Some(frame);
                }
                state.closed
            };
            if closed {
                return None;
            }
            notified.await;
        }
    }

    fn depth(&self) -> usize {
        self.state
            .lock()
            .expect("media sink queue poisoned")
            .frames
            .len()
    }

    fn seal(&self) {
        self.state.lock().expect("media sink queue poisoned").closed = true;
        self.notify.notify_waiters();
    }

    fn close(&self) {
        {
            let mut state = self.state.lock().expect("media sink queue poisoned");
            state.closed = true;
            state.frames.clear();
        }
        self.notify.notify_waiters();
        self.signal_capacity();
    }
}

struct SinkRuntime {
    target_codec: CodecInfo,
    target_pt: u8,
    group_key: CodecGroupKey,
    owner_liveness: Arc<RouteOwnerLiveness>,
    forwarding: Arc<RouteForwardingGate>,
    /// Releasing the runtime route returns one slot to the graph-wide
    /// admission budget. Pending add commands hold the same kind of permit.
    _admission: SinkAdmissionPermit,
    /// RTP clock ownership is per route, not per codec group. This lets a
    /// route retain its timestamp epoch when fmtp/payload changes move it
    /// between groups while payload transcoding remains shared by the group.
    clock: RtpClockTranslator,
    queue: Arc<SinkQueue>,
    task: AbortHandle,
    /// Anchor for [`MediaGraphPolicy::eviction_warmup`], set on this route's
    /// first offer rather than at installation. A route that has been offered
    /// nothing has not exercised its consumer, so a quiet first few seconds
    /// must not silently consume the warm-up and leave the first real burst
    /// scored as steady state.
    warmup_since: Option<Instant>,
    /// First post-warm-up offer of the current uninterrupted steady state.
    /// The drop ratio is judged only once this is a full `eviction_window`
    /// old; it restarts whenever the rolling window empties.
    observation_since: Option<Instant>,
    history: VecDeque<(Instant, bool)>,
    rolling_drops: usize,
    offered_frames: u64,
    dropped_frames: u64,
    delivery: Arc<RouteDelivery>,
    drain_on_close: bool,
}

impl SinkRuntime {
    fn record_offer(&mut self, now: Instant, dropped: bool, policy: &MediaGraphPolicy) -> bool {
        self.offered_frames = self.offered_frames.saturating_add(1);
        self.delivery.offered.fetch_add(1, Ordering::SeqCst);
        if dropped {
            self.dropped_frames = self.dropped_frames.saturating_add(1);
        }

        // Establishment backpressure must not arm eviction. The totals above
        // still record it, so a struggling start stays visible in the
        // snapshot; the rolling window simply does not admit it. Skipping the
        // push (rather than only the verdict) matters: `eviction_window` is
        // ten seconds, so history retained during warm-up would still evict on
        // the first offer after it expired.
        let warmup_since = *self.warmup_since.get_or_insert(now);
        if now.saturating_duration_since(warmup_since) < policy.eviction_warmup {
            return false;
        }

        while self
            .history
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > policy.eviction_window)
        {
            if self.history.pop_front().is_some_and(|(_, dropped)| dropped) {
                self.rolling_drops = self.rolling_drops.saturating_sub(1);
            }
        }
        // A quiet route must not age its steady state while offering nothing:
        // once the window has emptied (after warm-up, renegotiation, or a gap
        // longer than the window) the next offer starts a fresh observation.
        if self.history.is_empty() {
            self.observation_since = Some(now);
        }
        if dropped {
            self.rolling_drops = self.rolling_drops.saturating_add(1);
        }
        self.history.push_back((now, dropped));
        if self.history.len() < policy.minimum_eviction_samples {
            return false;
        }
        // The ratio is defined over `eviction_window`, so judge it only once a
        // full window of steady state has been observed. With 20 ms frames the
        // sample minimum fills in one second, and a consumer still catching up
        // when the warm-up ends would otherwise be evicted for one burst.
        // Queue capacity and drop-oldest still bound latency meanwhile. A zero
        // warm-up keeps its documented arm-immediately meaning.
        let observed = now.saturating_duration_since(*self.observation_since.get_or_insert(now));
        if !policy.eviction_warmup.is_zero() && observed < policy.eviction_window {
            return false;
        }
        self.rolling_drops as f32 / self.history.len() as f32 > policy.eviction_drop_ratio
    }

    fn rolling_drop_counts(&self) -> (usize, usize) {
        (self.history.len(), self.rolling_drops)
    }
}

impl Drop for SinkRuntime {
    fn drop(&mut self) {
        self.queue.close();
        self.task.abort();
    }
}

#[derive(Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct CodecGroupKey {
    // Peer routes cannot share buffered codec state with recordings or other
    // generations: inactive peer audio must never enter a reframer.
    peer_route: Option<MediaRouteId>,
    payload_type: u8,
    name: String,
    clock_rate_hz: u32,
    channels: u8,
    fmtp: Option<String>,
}

impl fmt::Debug for CodecGroupKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodecGroupKey")
            .field("payload_type", &self.payload_type)
            .field("name_present", &!self.name.is_empty())
            .field("name_bytes", &self.name.len())
            .field("clock_rate_hz", &self.clock_rate_hz)
            .field("channels", &self.channels)
            .field("fmtp_present", &self.fmtp.is_some())
            .finish()
    }
}

impl CodecGroupKey {
    fn new(codec: &CodecInfo, payload_type: u8) -> Self {
        Self {
            peer_route: None,
            payload_type,
            name: canonical_codec_name(codec, payload_type),
            clock_rate_hz: codec.clock_rate_hz,
            channels: codec.channels,
            fmtp: normalize_fmtp(codec.fmtp.as_deref()),
        }
    }
}

fn canonical_codec_name(codec: &CodecInfo, _payload_type: u8) -> String {
    match codec.name.trim().to_ascii_lowercase().as_str() {
        "pcmu" | "g.711-mu" | "g711-mu" | "g711-u" => "pcmu".into(),
        "pcma" | "g.711-a" | "g711-a" => "pcma".into(),
        "g729" | "g.729" => "g729".into(),
        "g729a" | "g.729a" => "g729a".into(),
        "g729ab" | "g729ba" => "g729ba".into(),
        "opus" => "opus".into(),
        "pcm_s16le" | "pcm-s16le" => "pcm_s16le".into(),
        name => name.into(),
    }
}

fn normalize_fmtp(fmtp: Option<&str>) -> Option<String> {
    let mut parameters: Vec<_> = fmtp
        .unwrap_or_default()
        .split(';')
        .filter_map(|parameter| {
            let parameter = parameter.trim();
            if parameter.is_empty() {
                return None;
            }
            let normalized = match parameter.split_once('=') {
                Some((name, value)) => {
                    format!("{}={}", name.trim().to_ascii_lowercase(), value.trim())
                }
                None => parameter.to_ascii_lowercase(),
            };
            Some(normalized)
        })
        .collect();
    parameters.sort();
    (!parameters.is_empty()).then(|| parameters.join(";"))
}

#[cfg(feature = "g729")]
fn g729_annex_b(codec: &CodecInfo) -> rvoip_media_core::Result<bool> {
    let normalized_name = codec
        .name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect::<String>();
    match normalized_name.as_str() {
        "g729a" => return Ok(false),
        "g729ab" | "g729ba" => return Ok(true),
        _ => {}
    }
    for parameter in codec.fmtp.as_deref().unwrap_or_default().split(';') {
        let Some((name, value)) = parameter.trim().split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("annexb") {
            continue;
        }
        return match value.trim().trim_matches('"').to_ascii_lowercase().as_str() {
            "yes" | "true" | "1" => Ok(true),
            "no" | "false" | "0" => Ok(false),
            invalid => Err(CodecError::InvalidParameters {
                details: format!("invalid G.729 annexb value {invalid:?}"),
            }
            .into()),
        };
    }
    // RFC 4855: Annex B is enabled when its parameter is absent.
    Ok(true)
}

struct RtpClockTranslator {
    source_rate: u32,
    target_rate: u32,
    last_source: Option<u32>,
    last_target: u32,
    /// Always in `0..source_rate`.
    remainder: i64,
}

impl RtpClockTranslator {
    fn new(source_rate: u32, target_rate: u32) -> Self {
        Self {
            source_rate: source_rate.max(1),
            target_rate: target_rate.max(1),
            last_source: None,
            last_target: 0,
            remainder: 0,
        }
    }

    fn translate(&mut self, source_timestamp: u32) -> u32 {
        let Some(last_source) = self.last_source.replace(source_timestamp) else {
            self.last_target = source_timestamp;
            return source_timestamp;
        };
        // RTP timestamps are serial numbers (RFC 3550): the wrapping
        // difference is a signed offset, so a late frame steps back. Read as
        // unsigned it is almost a whole source-clock wrap ahead, which scaled
        // into the target clock would carry every later frame on the route
        // far into the future. Euclidean division keeps the carried remainder
        // non-negative, so a step back and forward again is exact.
        let source_delta = i64::from(source_timestamp.wrapping_sub(last_source) as i32);
        let numerator = source_delta
            .saturating_mul(i64::from(self.target_rate))
            .saturating_add(self.remainder);
        let target_delta = numerator.div_euclid(i64::from(self.source_rate));
        self.remainder = numerator.rem_euclid(i64::from(self.source_rate));
        self.last_target = self.last_target.wrapping_add(target_delta as u32);
        self.last_target
    }

    fn reconfigure(&mut self, source_rate: u32, target_rate: u32) {
        self.source_rate = source_rate.max(1);
        self.target_rate = target_rate.max(1);
        self.remainder = 0;
    }
}

/// One re-encoded payload and the source-domain RTP timestamp it belongs at.
///
/// A transcode yields a list of these rather than a single payload because a
/// fixed-frame target does not consume its input one packet at a time: 30 ms
/// in produces one 20 ms frame and 10 ms of remainder, and the packet after
/// it produces two.
struct TranscodedFrame {
    payload: Vec<u8>,
    timestamp_rtp: u32,
}

struct ConfiguredTranscodingSession {
    source_codec: Box<dyn AudioCodec>,
    target_codec: Box<dyn AudioCodec>,
    format_converter: FormatConverter,
    /// Decoded PCM at the target's rate and channel count, awaiting enough
    /// samples to fill one frame. Empty unless `required_samples` is set.
    pending: Vec<i16>,
    /// `Some` when the target rejects anything but an exact frame.
    required_samples: Option<usize>,
    /// Source-domain timestamp for the next frame emitted, tracked across
    /// calls because a buffered frame's audio began before the packet that
    /// completed it.
    next_timestamp: Option<u32>,
    /// First source-domain RTP timestamp not yet consumed. A mismatch means
    /// media was suppressed, lost, or restarted; partial target PCM from the
    /// old interval must not be joined to the new interval.
    expected_source_timestamp: Option<u32>,
    source_clock_rate: u32,
    target_clock_rate: u32,
    /// Resampler for a rate change without a channel change, keyed by
    /// (input rate, output rate). See [`Self::resample`].
    resampler: Option<((u32, u32), Resampler)>,
}

impl ConfiguredTranscodingSession {
    fn new(
        source: &CodecInfo,
        source_pt: u8,
        target: &CodecInfo,
        target_pt: u8,
    ) -> rvoip_media_core::Result<Self> {
        let required_samples = rvoip_media_core::codec::spec::AudioCodecSpec {
            name: target.name.clone(),
            payload_type: target_pt,
            clock_rate: target.clock_rate_hz,
            channels: target.channels,
            fmtp: target.fmtp.clone(),
        }
        .required_frame_samples();
        Ok(Self {
            source_codec: create_configured_codec(source, source_pt)?,
            target_codec: create_configured_codec(target, target_pt)?,
            format_converter: FormatConverter::new(),
            pending: Vec::new(),
            required_samples,
            next_timestamp: None,
            expected_source_timestamp: None,
            source_clock_rate: source.clock_rate_hz.max(1),
            target_clock_rate: target.clock_rate_hz.max(1),
            resampler: None,
        })
    }

    /// Change only the sample rate of `frame`.
    ///
    /// This is what [`FormatConverter::convert_frame`] does when the channel
    /// count already matches: one resampler per (input, output) rate pair at
    /// the same quality, kept across frames. It skips the converter's two
    /// whole-frame copies, and the output is bit-identical.
    fn resample(
        &mut self,
        frame: rvoip_media_core::types::AudioFrame,
        params: &ConversionParams,
    ) -> rvoip_media_core::Result<rvoip_media_core::types::AudioFrame> {
        let rates = (frame.sample_rate, params.target_sample_rate.as_hz());
        if self.resampler.as_ref().map(|(current, _)| *current) != Some(rates) {
            self.resampler = Some((rates, Resampler::new(rates.0, rates.1, params.quality)?));
        }
        let (_, resampler) = self
            .resampler
            .as_mut()
            .expect("resampler for these rates was just created");
        let samples = resampler.resample(&frame.samples)?;
        Ok(rvoip_media_core::types::AudioFrame::new(
            samples,
            rates.1,
            frame.channels,
            frame.timestamp,
        ))
    }

    /// Source-domain RTP ticks spanned by one target frame.
    ///
    /// Timestamps stay in the source domain because each sink applies its own
    /// clock translation afterwards; converting here would apply it twice.
    fn source_ticks_per_frame(&self, frame_samples: usize, channels: usize) -> u32 {
        let frames = (frame_samples / channels.max(1)) as u64;
        u32::try_from(
            frames * u64::from(self.source_clock_rate) / u64::from(self.target_clock_rate),
        )
        .unwrap_or(u32::MAX)
    }

    /// Drop audio held back waiting for a full target frame.
    ///
    /// A flush declares everything queued stale; that must include the
    /// re-framer's partial frame, or the first packet after a barge-in gets
    /// pre-interruption audio prepended to it. Clearing `next_timestamp`
    /// matters as much as clearing the samples: with pending audio gone, the
    /// next packet re-syncs to the sender's clock instead of continuing a
    /// timeline that ended at the flush.
    fn discard_pending(&mut self) {
        self.pending.clear();
        self.next_timestamp = None;
        self.expected_source_timestamp = None;
    }

    fn transcode(
        &mut self,
        encoded_data: &[u8],
        timestamp_rtp: u32,
    ) -> rvoip_media_core::Result<Vec<TranscodedFrame>> {
        if self.required_samples.is_some()
            && self
                .expected_source_timestamp
                .is_some_and(|expected| expected != timestamp_rtp)
        {
            // Padding would synthesize audio and can extend a caller's speech.
            // Discarding the incomplete target frame is deterministic and
            // keeps audio on opposite sides of a DTX/loss gap separate.
            self.pending.clear();
            self.next_timestamp = None;
        }
        let source_frame = self.source_codec.decode(encoded_data)?;
        if self.required_samples.is_some() {
            let channels = usize::from(source_frame.channels.max(1));
            let samples_per_channel = source_frame.samples.len() / channels;
            let source_ticks = u32::try_from(
                (samples_per_channel as u64) * u64::from(self.source_clock_rate)
                    / u64::from(source_frame.sample_rate.max(1)),
            )
            .unwrap_or(u32::MAX);
            self.expected_source_timestamp = Some(timestamp_rtp.wrapping_add(source_ticks));
        }
        let target_info = self.target_codec.get_info();
        let converted = if source_frame.sample_rate != target_info.sample_rate
            || source_frame.channels != target_info.channels
        {
            let target_rate = SampleRate::from_hz(target_info.sample_rate).ok_or_else(|| {
                CodecError::InvalidParameters {
                    details: format!("unsupported target clock rate {}", target_info.sample_rate),
                }
            })?;
            let params = ConversionParams::new(target_rate, target_info.channels);
            if source_frame.channels == target_info.channels {
                self.resample(source_frame, &params)?
            } else {
                self.format_converter
                    .convert_frame(&source_frame, &params)?
                    .frame
            }
        } else {
            source_frame
        };

        let Some(frame_samples) = self.required_samples else {
            // The target takes whatever it is handed. Exact-frame codecs
            // (G.729, Opus and AMR) took the buffered branch above. Unchanged
            // from before re-framing existed:
            // one payload out per payload in, at the input's own timestamp.
            return Ok(vec![TranscodedFrame {
                payload: self.target_codec.encode(&converted)?,
                timestamp_rtp,
            }]);
        };

        // Re-sync whenever nothing is held back, which is every packet in the
        // common case where source and target packet times already agree. It
        // keeps output timestamps identical to the input's rather than
        // free-running, so a stream that never needed buffering behaves
        // exactly as it did before, and a stream that resumes after a gap
        // picks up the sender's clock instead of drifting from it.
        if self.pending.is_empty() {
            self.next_timestamp = Some(timestamp_rtp);
        }
        self.pending.extend_from_slice(&converted.samples);

        let channels = converted.channels.max(1) as usize;
        let ticks = self.source_ticks_per_frame(frame_samples, channels);
        let mut out = Vec::new();
        while self.pending.len() >= frame_samples {
            let rest = self.pending.split_off(frame_samples);
            let whole = std::mem::replace(&mut self.pending, rest);
            let stamp = self.next_timestamp.unwrap_or(timestamp_rtp);
            let frame = rvoip_media_core::types::AudioFrame::new(
                whole,
                converted.sample_rate,
                converted.channels,
                stamp,
            );
            out.push(TranscodedFrame {
                payload: self.target_codec.encode(&frame)?,
                timestamp_rtp: stamp,
            });
            self.next_timestamp = Some(stamp.wrapping_add(ticks));
        }
        Ok(out)
    }
}

struct ConfiguredTranscoder {
    source_codec: CodecInfo,
    source_pt: u8,
    target_codec: CodecInfo,
    target_pt: u8,
    session: Option<ConfiguredTranscodingSession>,
}

impl ConfiguredTranscoder {
    fn new(source_codec: CodecInfo, source_pt: u8, target_codec: CodecInfo, target_pt: u8) -> Self {
        Self {
            source_codec,
            source_pt,
            target_codec,
            target_pt,
            session: None,
        }
    }

    fn transcode(
        &mut self,
        payload: &[u8],
        timestamp_rtp: u32,
    ) -> rvoip_media_core::Result<Vec<TranscodedFrame>> {
        if self.session.is_none() {
            self.session = Some(ConfiguredTranscodingSession::new(
                &self.source_codec,
                self.source_pt,
                &self.target_codec,
                self.target_pt,
            )?);
        }
        self.session
            .as_mut()
            .expect("configured transcoder session initialized")
            .transcode(payload, timestamp_rtp)
    }

    /// Forward a flush to the live session, if one was ever started.
    fn discard_pending(&mut self) {
        if let Some(session) = self.session.as_mut() {
            session.discard_pending();
        }
    }
}

fn create_configured_codec(
    codec: &CodecInfo,
    payload_type: u8,
) -> rvoip_media_core::Result<Box<dyn AudioCodec>> {
    let name = codec.name.trim();
    // 101 is a dynamic payload type like any other: frames on it are
    // telephone-event only when the source leg's negotiation says so (see
    // `MediaGraphHandle::set_source_telephone_event`).
    let dynamic_payload = (96..=127).contains(&payload_type);
    let invalid_payload_identity = || CodecError::InvalidParameters {
        details: format!(
            "codec {:?} cannot use RTP payload type {payload_type}",
            codec.name
        ),
    };

    if matches!(
        name.to_ascii_lowercase().as_str(),
        "pcmu" | "g.711-mu" | "g711-mu" | "g711-u"
    ) {
        if payload_type != 0 && !dynamic_payload {
            return Err(invalid_payload_identity().into());
        }
        return CodecFactory::create_codec(
            0,
            Some(codec.clock_rate_hz),
            Some(codec.channels.into()),
        );
    }
    if matches!(
        name.to_ascii_lowercase().as_str(),
        "pcma" | "g.711-a" | "g711-a"
    ) {
        if payload_type != 8 && !dynamic_payload {
            return Err(invalid_payload_identity().into());
        }
        return CodecFactory::create_codec(
            8,
            Some(codec.clock_rate_hz),
            Some(codec.channels.into()),
        );
    }
    if matches!(
        name.to_ascii_lowercase().as_str(),
        "g729" | "g.729" | "g729a" | "g.729a" | "g729ab" | "g729ba"
    ) {
        if payload_type != 18 && !dynamic_payload {
            return Err(invalid_payload_identity().into());
        }
        if codec.clock_rate_hz != 8_000 || codec.channels != 1 {
            return Err(CodecError::InvalidParameters {
                details: format!(
                    "G.729 requires 8000Hz mono, got {}Hz/{}ch",
                    codec.clock_rate_hz, codec.channels
                ),
            }
            .into());
        }
        #[cfg(feature = "g729")]
        {
            let annex_b = g729_annex_b(codec)?;
            return Ok(Box::new(G729Codec::new(
                SampleRate::Rate8000,
                1,
                G729Config {
                    annexes: G729Annexes {
                        annex_a: true,
                        annex_b,
                    },
                    frame_size_ms: 10.0,
                    enable_vad: annex_b,
                    enable_cng: annex_b,
                },
            )?));
        }
        #[cfg(not(feature = "g729"))]
        {
            return Err(CodecError::UnsupportedPayloadType { payload_type }.into());
        }
    }
    if name.eq_ignore_ascii_case("opus") {
        if !dynamic_payload {
            return Err(invalid_payload_identity().into());
        }
        #[cfg(feature = "opus")]
        {
            let sample_rate = SampleRate::from_hz(codec.clock_rate_hz).ok_or_else(|| {
                CodecError::InvalidParameters {
                    details: format!("unsupported Opus clock rate {}", codec.clock_rate_hz),
                }
            })?;
            let mut config = OpusConfig {
                application: OpusApplication::Voip,
                ..OpusConfig::default()
            };
            for parameter in normalize_fmtp(codec.fmtp.as_deref())
                .as_deref()
                .unwrap_or_default()
                .split(';')
            {
                if let Some(("maxaveragebitrate", value)) = parameter.split_once('=') {
                    if let Ok(bitrate) = value.parse::<u32>() {
                        if (6_000..=510_000).contains(&bitrate) {
                            config.bitrate = bitrate;
                        }
                    }
                }
                if parameter == "cbr=1" {
                    config.vbr = false;
                }
            }
            return Ok(Box::new(OpusCodec::new(
                sample_rate,
                codec.channels,
                config,
            )?));
        }
        #[cfg(not(feature = "opus"))]
        {
            return Err(CodecError::UnsupportedPayloadType { payload_type }.into());
        }
    }
    if name.eq_ignore_ascii_case("pcm_s16le") || name.eq_ignore_ascii_case("pcm-s16le") {
        if payload_type != PCM_S16LE {
            return Err(invalid_payload_identity().into());
        }
        return Ok(Box::new(PcmS16LeCodec::new(
            codec.clock_rate_hz,
            codec.channels,
        )?));
    }
    if name.eq_ignore_ascii_case("AMR") || name.eq_ignore_ascii_case("AMR-WB") {
        if !dynamic_payload {
            return Err(invalid_payload_identity().into());
        }
        // AMR fmtp is not decoration: `octet-align` decides the framing, so
        // build through the negotiated spec rather than a payload-number
        // table. Dynamic payload numbers are session-local and may coincide
        // with this graph's conventional Opus or internal PCM keys.
        return rvoip_media_core::codec::spec::AudioCodecSpec {
            name: codec.name.clone(),
            payload_type,
            clock_rate: codec.clock_rate_hz,
            channels: codec.channels,
            fmtp: codec.fmtp.clone(),
        }
        .build()
        .map_err(|_| CodecError::UnsupportedPayloadType { payload_type }.into());
    }

    Err(CodecError::UnsupportedPayloadType { payload_type }.into())
}

struct CodecGroup {
    target_codec: CodecInfo,
    target_pt: u8,
    transcoder: Option<ConfiguredTranscoder>,
    sinks: HashSet<MediaRouteId>,
    source_frames_routed: u64,
    transcode_operations: u64,
    /// `rvoip_media_graph_transcodes_total` for this target payload type,
    /// resolved once rather than formatting its label for every frame.
    transcodes_counter: metrics::Counter,
    /// Reused per-frame buffer for what this group emits, so routing a frame
    /// allocates no vector once it has reached its steady-state capacity.
    /// Always empty between frames.
    emitted: Vec<MediaFrame>,
}

impl CodecGroup {
    fn new(
        source_codec: &CodecInfo,
        source_pt: u8,
        target_codec: CodecInfo,
        target_pt: u8,
    ) -> Self {
        Self {
            transcoder: make_transcoder(source_codec, source_pt, &target_codec, target_pt),
            transcodes_counter: metrics::counter!(
                "rvoip_media_graph_transcodes_total",
                "target_payload_type" => target_pt.to_string()
            ),
            target_codec,
            target_pt,
            sinks: HashSet::new(),
            source_frames_routed: 0,
            transcode_operations: 0,
            emitted: Vec::new(),
        }
    }
}

fn make_transcoder(
    source_codec: &CodecInfo,
    source_pt: u8,
    target_codec: &CodecInfo,
    target_pt: u8,
) -> Option<ConfiguredTranscoder> {
    let source_key = CodecGroupKey::new(source_codec, source_pt);
    let target_key = CodecGroupKey::new(target_codec, target_pt);
    // Payload type deliberately not compared: it is a per-leg SDP artifact,
    // not a property of the encoded audio. A SIP leg that negotiated opus at
    // 96 bridging to a leg that resolved the default 111 carries identical
    // bytes; `route_source_frame` restamps the group's target PT on egress.
    // Requiring equal PTs here silently re-enabled a full decode/re-encode
    // the moment SIP legs started reporting their negotiated PT.
    let opus_payload_is_compatible = source_key.name == "opus"
        && target_key.name == "opus"
        && source_key.clock_rate_hz == target_key.clock_rate_hz
        && source_key.channels == target_key.channels;
    (source_key != target_key && !opus_payload_is_compatible).then(|| {
        ConfiguredTranscoder::new(
            source_codec.clone(),
            source_pt,
            target_codec.clone(),
            target_pt,
        )
    })
}

#[derive(Default)]
struct GraphStats {
    source_frames: u64,
    /// Frames consumed while the graph had no sinks at all. Distinguishes a
    /// blackholed media path from a quiet source.
    sinkless_frames: u64,
    /// Whether the current contiguous sinkless episode has already emitted
    /// its operator warning. Media arrives every few milliseconds, so logging
    /// every discarded frame would hide the diagnosis in its own flood.
    sinkless_episode_reported: bool,
    sink_offers: u64,
    dropped_frames: u64,
    evictions: u64,
    transcode_operations: u64,
    transcode_errors: u64,
    recent_evictions: VecDeque<MediaGraphEvictionSnapshot>,
    /// Lane-inline graphs only: offers the actor delivered directly, and
    /// offers that found the target full and went through the queue.
    inline_deliveries: u64,
    inline_fallbacks: u64,
}

impl GraphStats {
    fn record_eviction(&mut self, route_id: MediaRouteId, sink: &SinkRuntime) {
        self.evictions = self.evictions.saturating_add(1);
        let (window_samples, window_drops) = sink.rolling_drop_counts();
        // Evicting a route silently removes a media path for the rest of a
        // call. Previously this was recorded only in the snapshot, so an
        // operator not polling it saw a call go quiet with no explanation.
        // Counts only; no media content is logged.
        tracing::warn!(
            offered_frames = sink.offered_frames,
            dropped_frames = sink.dropped_frames,
            window_samples,
            window_drops,
            "evicting a media sink route as a slow consumer; \
             this removes a media path for the remainder of the call"
        );
        if self.recent_evictions.len() == RECENT_EVICTION_LIMIT {
            self.recent_evictions.pop_front();
        }
        self.recent_evictions.push_back(MediaGraphEvictionSnapshot {
            route_id,
            reason: MediaGraphEvictionReason::SlowConsumer,
            offered_frames: sink.offered_frames,
            dropped_frames: sink.dropped_frames,
        });
    }
}

/// Balances process-wide gauges by delta. A graph must never `set` a gauge to
/// its local count because doing so corrupts the aggregate when graphs overlap.
struct AggregateMetricsGuard {
    sinks: usize,
    codec_groups: usize,
}

impl AggregateMetricsGuard {
    fn new() -> Self {
        metrics::gauge!("rvoip_media_graphs_active").increment(1.0);
        Self {
            sinks: 0,
            codec_groups: 0,
        }
    }

    fn set_sink_count(&mut self, count: usize) {
        adjust_gauge("rvoip_media_graph_sinks", self.sinks, count);
        self.sinks = count;
    }

    fn set_codec_group_count(&mut self, count: usize) {
        adjust_gauge("rvoip_media_graph_codec_groups", self.codec_groups, count);
        self.codec_groups = count;
    }
}

impl Drop for AggregateMetricsGuard {
    fn drop(&mut self) {
        adjust_gauge("rvoip_media_graph_sinks", self.sinks, 0);
        adjust_gauge("rvoip_media_graph_codec_groups", self.codec_groups, 0);
        metrics::gauge!("rvoip_media_graphs_active").decrement(1.0);
    }
}

fn adjust_gauge(name: &'static str, old: usize, new: usize) {
    if new > old {
        metrics::gauge!(name).increment((new - old) as f64);
    } else if old > new {
        metrics::gauge!(name).decrement((old - new) as f64);
    }
}

/// Ensures an aborted actor retains an accurate terminal snapshot.
struct SnapshotTerminalGuard {
    /// Owned here so `Drop` can refuse new commands before it terminates the
    /// registered routes. A route registered in between would otherwise be
    /// queued to an actor that is gone and stay `Pending` forever.
    commands: mpsc::Receiver<Command>,
    snapshot: RetainedSnapshot,
    sink_tasks: SinkTaskRegistry,
    completion: watch::Sender<Option<MediaGraphSourceState>>,
    route_statuses: RouteStatusRegistry,
}

impl Drop for SnapshotTerminalGuard {
    fn drop(&mut self) {
        // A route registers its status before queueing its `Add`, so once the
        // queue is closed every accepted route is in the registry below and
        // every later one is refused.
        self.commands.close();
        let mut snapshot = (*read_snapshot(&self.snapshot)).clone();
        if snapshot.source_state == MediaGraphSourceState::Open {
            snapshot.source_state = MediaGraphSourceState::Aborted;
        }
        snapshot.sinks.clear();
        snapshot.codec_groups.clear();
        let terminal_state = snapshot.source_state;
        publish_snapshot(&self.snapshot, Arc::new(snapshot));

        let reason = match terminal_state {
            MediaGraphSourceState::Closed => MediaGraphRouteTerminalReason::SourceClosed,
            MediaGraphSourceState::Shutdown => MediaGraphRouteTerminalReason::GraphShutdown,
            MediaGraphSourceState::Open | MediaGraphSourceState::Aborted => {
                MediaGraphRouteTerminalReason::GraphAborted
            }
        };
        terminate_all_routes(&self.route_statuses, reason);

        let sink_tasks = self
            .sink_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain(..)
            .collect::<Vec<_>>();
        for task in &sink_tasks {
            task.abort();
        }
        let completion = self.completion.clone();
        if sink_tasks.iter().all(JoinHandle::is_finished) {
            let _ = completion.send(Some(terminal_state));
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                // Await each aborted task's exit instead of spinning on
                // `is_finished` with `yield_now`.
                for task in sink_tasks {
                    let _ = task.await;
                }
                let _ = completion.send(Some(terminal_state));
            });
        } else {
            // Runtime teardown itself guarantees the sink tasks can no longer
            // execute; publish terminal state for any remaining synchronous
            // observers.
            let _ = completion.send(Some(terminal_state));
        }
    }
}

fn activate_route(statuses: &RouteStatusRegistry, route_id: &MediaRouteId) {
    if let Some(status) = statuses
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(route_id)
    {
        status.send_replace(MediaGraphRouteState::Active);
    }
}

fn terminate_route(
    statuses: &RouteStatusRegistry,
    route_id: &MediaRouteId,
    reason: MediaGraphRouteTerminalReason,
) {
    if let Some(status) = statuses
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(route_id)
    {
        status.send_replace(MediaGraphRouteState::Terminal(reason));
    }
}

fn terminate_all_routes(statuses: &RouteStatusRegistry, reason: MediaGraphRouteTerminalReason) {
    let statuses = statuses
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .drain()
        .map(|(_, status)| status)
        .collect::<Vec<_>>();
    for status in statuses {
        status.send_replace(MediaGraphRouteState::Terminal(reason));
    }
}

fn prune_sink_tasks(registry: &SinkTaskRegistry) {
    registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|task| !task.is_finished());
}

/// Start a media graph task that owns `source` for its lifetime.
pub fn start_media_graph(
    source: mpsc::Receiver<MediaFrame>,
    source_codec: CodecInfo,
    policy: MediaGraphPolicy,
) -> Result<MediaGraphHandle> {
    start_media_graph_with_activity_interval(
        source,
        source_codec,
        policy,
        MEDIA_GRAPH_ACTIVITY_OBSERVATION_INTERVAL,
    )
}

/// [`start_media_graph`] with the graph's actor, and the route delivery tasks
/// it spawns, on `runtime` instead of the caller's runtime.
///
/// `runtime` is typically a stream's media lane (see
/// [`crate::stream::MediaStream::media_lane`]): the runtime that owns the
/// socket the graph reads from or writes to. This is placement only: the
/// graph behaves exactly as one started by [`start_media_graph`], and `None`
/// is [`start_media_graph`]. If `runtime` shuts down under a running graph,
/// the graph aborts and its routes terminate as for any aborted graph.
pub fn start_media_graph_on(
    source: mpsc::Receiver<MediaFrame>,
    source_codec: CodecInfo,
    policy: MediaGraphPolicy,
    runtime: Option<&tokio::runtime::Handle>,
) -> Result<MediaGraphHandle> {
    start_media_graph_placed(
        source,
        source_codec,
        policy,
        MEDIA_GRAPH_ACTIVITY_OBSERVATION_INTERVAL,
        runtime,
        false,
    )
}

/// [`start_media_graph_on`] for a bridge graph with lane-inline delivery
/// (see [`crate::Config::lane_inline_graph_delivery`]): the actor delivers a
/// routed frame to its target itself while the route's queue is idle, and
/// the route's delivery task only drains a backlog. What a target receives,
/// in which order and under which fences, is unchanged.
pub(crate) fn start_media_graph_lane_inline(
    source: mpsc::Receiver<MediaFrame>,
    source_codec: CodecInfo,
    policy: MediaGraphPolicy,
    runtime: &tokio::runtime::Handle,
) -> Result<MediaGraphHandle> {
    start_media_graph_placed(
        source,
        source_codec,
        policy,
        MEDIA_GRAPH_ACTIVITY_OBSERVATION_INTERVAL,
        Some(runtime),
        true,
    )
}

fn start_media_graph_with_activity_interval(
    source: mpsc::Receiver<MediaFrame>,
    source_codec: CodecInfo,
    policy: MediaGraphPolicy,
    activity_observation_interval: Duration,
) -> Result<MediaGraphHandle> {
    start_media_graph_placed(
        source,
        source_codec,
        policy,
        activity_observation_interval,
        None,
        false,
    )
}

fn start_media_graph_placed(
    mut source: mpsc::Receiver<MediaFrame>,
    source_codec: CodecInfo,
    policy: MediaGraphPolicy,
    activity_observation_interval: Duration,
    runtime: Option<&tokio::runtime::Handle>,
    lane_inline: bool,
) -> Result<MediaGraphHandle> {
    let graph_id = MediaGraphId::new();
    validate_media_graph_codec(&source_codec)?;
    if activity_observation_interval.is_zero() {
        return Err(RvoipError::InvalidState(
            "media graph activity observation interval is invalid",
        ));
    }
    let initial_source_pt = payload_type_for_codec(&source_codec)
        .expect("validated media graph codec has an RTP payload type");
    let initial_snapshot = MediaGraphSnapshot {
        graph_id: graph_id.clone(),
        source_state: MediaGraphSourceState::Open,
        source_codec: source_codec.clone(),
        source_payload_type: initial_source_pt,
        source_frames: 0,
        sinkless_frames: 0,
        sink_offers: 0,
        dropped_frames: 0,
        evictions: 0,
        transcode_operations: 0,
        transcode_errors: 0,
        sinks: Vec::new(),
        codec_groups: Vec::new(),
        recent_evictions: Vec::new(),
    };
    let latest_snapshot = Arc::new(StdRwLock::new(Arc::new(initial_snapshot)));
    let snapshot_for_task = Arc::clone(&latest_snapshot);
    let snapshot_in_flight = Arc::new(AtomicBool::new(false));
    let sink_tasks = Arc::new(Mutex::new(Vec::new()));
    let sink_tasks_for_actor = Arc::clone(&sink_tasks);
    let (completion_tx, completion_rx) = watch::channel(None);
    let (activity_tx, activity_rx) = watch::channel(None);
    let route_statuses: RouteStatusRegistry = Arc::new(Mutex::new(HashMap::new()));
    let route_statuses_for_actor = Arc::clone(&route_statuses);
    let sink_admission = Arc::new(SinkAdmissionState::new(policy.max_sinks));
    let graph_id_for_task = graph_id.clone();
    let (command_tx, command_rx) = mpsc::channel(CONTROL_QUEUE_CAPACITY);
    let (sink_event_tx, mut sink_event_rx) =
        mpsc::channel::<MediaRouteId>(SINK_EVENT_QUEUE_CAPACITY);

    // Construct the guard before spawning. If the task is aborted before its
    // first poll, dropping the unpolled future still terminalizes every route.
    let terminal_guard = SnapshotTerminalGuard {
        commands: command_rx,
        snapshot: Arc::clone(&snapshot_for_task),
        sink_tasks: Arc::clone(&sink_tasks_for_actor),
        completion: completion_tx,
        route_statuses: Arc::clone(&route_statuses_for_actor),
    };
    let actor = async move {
        let mut terminal_guard = terminal_guard;
        let commands = &mut terminal_guard.commands;
        let mut aggregate_metrics = AggregateMetricsGuard::new();
        let mut source_codec = source_codec;
        let mut source_pt = initial_source_pt;
        // RFC 4733 telephone-event: what the source leg negotiated, if the
        // owner said, and the payload type that makes a frame one.
        let mut source_telephone_event: Option<TelephoneEventFormat> = None;
        let mut telephone_event_pt = bridge_telephone_event_payload_type(None, source_pt);
        let mut source_state = MediaGraphSourceState::Open;
        let mut sinks: HashMap<MediaRouteId, SinkRuntime> = HashMap::new();
        let mut groups: HashMap<CodecGroupKey, CodecGroup> = HashMap::new();
        let mut stats = GraphStats::default();
        let counters = GraphCounters::new();
        let mut pre_sink_buffer = VecDeque::with_capacity(policy.pre_sink_buffer_frames);
        // Once a first sink has existed, later zero-sink periods deliberately
        // discard media rather than replaying stale RTP to a future attachment.
        let mut source_routing_started = false;
        let mut snapshot_dirty = false;
        let mut last_activity_at = None;
        let mut activity_pending = false;
        let mut snapshot_tick = tokio::time::interval(SNAPSHOT_PUBLISH_INTERVAL);
        snapshot_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut activity_tick = tokio::time::interval(activity_observation_interval);
        activity_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Consume interval's immediate first tick; the initial retained
        // snapshot was already published before spawning the actor.
        snapshot_tick.tick().await;
        activity_tick.tick().await;
        // Lossless graphs (see `MediaGraphPolicy::backpressure_stall_timeout`)
        // stop reading the source while a sink queue is full; every queue
        // signals this when it frees a slot.
        let capacity_signal = policy
            .backpressure_stall_timeout
            .map(|_| Arc::new(Notify::new()));
        let mut backpressured_since: Option<tokio::time::Instant> = None;

        loop {
            let backpressured = capacity_signal.is_some()
                && if source_routing_started {
                    sinks.values().any(|sink| sink.queue.is_backpressured())
                } else {
                    policy.pre_sink_buffer_frames > 0
                        && pre_sink_buffer.len() >= policy.pre_sink_buffer_frames
                };
            // Only a routed graph can stall on a consumer. Before the first
            // sink the source simply waits for one.
            let stall_deadline = if backpressured && source_routing_started {
                let since = *backpressured_since.get_or_insert_with(tokio::time::Instant::now);
                policy.backpressure_stall_timeout.map(|stall| since + stall)
            } else {
                backpressured_since = None;
                None
            };
            tokio::select! {
                _ = async {
                    match capacity_signal.as_ref() {
                        Some(signal) => signal.notified().await,
                        None => std::future::pending().await,
                    }
                }, if backpressured => {}
                _ = async {
                    match stall_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                }, if stall_deadline.is_some() => {
                    backpressured_since = None;
                    let stalled: Vec<MediaRouteId> = sinks
                        .iter()
                        .filter(|(_, sink)| sink.queue.is_backpressured())
                        .map(|(route_id, _)| route_id.clone())
                        .collect();
                    let mut terminal = Vec::new();
                    for route_id in stalled {
                        if let Some(sink) = sinks.get(&route_id) {
                            stats.record_eviction(route_id.clone(), sink);
                            metrics::counter!(
                                "rvoip_media_graph_evictions_total",
                                "reason" => "lossless-stall"
                            )
                            .increment(1);
                        }
                        if remove_sink(&route_id, &mut sinks, &mut groups) {
                            terminal.push(route_id);
                        }
                    }
                    aggregate_metrics.set_sink_count(sinks.len());
                    aggregate_metrics.set_codec_group_count(groups.len());
                    publish_actor_snapshot(
                        &snapshot_for_task,
                        &graph_id_for_task,
                        source_state,
                        &source_codec,
                        source_pt,
                        &sinks,
                        &groups,
                        &stats,
                    );
                    snapshot_dirty = false;
                    for route_id in terminal {
                        terminate_route(
                            &route_statuses_for_actor,
                            &route_id,
                            MediaGraphRouteTerminalReason::SlowConsumerEvicted,
                        );
                    }
                }
                command = commands.recv() => {
                    let Some(command) = command else {
                        source_state = MediaGraphSourceState::Shutdown;
                        break;
                    };
                    match command {
                        Command::Add {
                            route_id,
                            codec,
                            target,
                            owner_liveness,
                            delivery,
                            forwarding,
                            admission,
                            drain_on_close,
                            peer_ticket,
                        } => {
                            if owner_liveness.is_cancelled() {
                                terminate_route(
                                    &route_statuses_for_actor,
                                    &route_id,
                                    MediaGraphRouteTerminalReason::OwnerRemoved,
                                );
                                metrics::counter!(
                                    "rvoip_media_graph_owner_prunes_total",
                                    "phase" => "before-install"
                                )
                                .increment(1);
                                continue;
                            }
                            let Some(target_pt) = payload_type_for_codec(&codec) else {
                                terminate_route(
                                    &route_statuses_for_actor,
                                    &route_id,
                                    MediaGraphRouteTerminalReason::GraphAborted,
                                );
                                continue;
                            };
                            let first_sink = !source_routing_started;
                            let target_clock_rate_hz = codec.clock_rate_hz;
                            let status_route_id = route_id.clone();
                            let queue = Arc::new(SinkQueue::with_inline_target(
                                policy.sink_queue_frames,
                                peer_ticket.clone(),
                                lane_inline.then(|| target.clone()),
                                capacity_signal.clone(),
                            ));
                            let queue_for_task = Arc::clone(&queue);
                            let forwarding_for_task = Arc::clone(&forwarding);
                            let delivery_for_task = Arc::clone(&delivery);
                            let route_for_task = route_id.clone();
                            let event_tx = sink_event_tx.clone();
                            let delivery_guard = DeliveryPumpGuard(Arc::clone(&delivery));
                            let task = tokio::spawn(async move {
                                let _guard = delivery_guard;
                                while let Some(frame) = queue_for_task.receive().await {
                                    let result = if forwarding_for_task.accepts_while_disabled() {
                                        forwarding_for_task.wait_until_enabled().await;
                                        Some(
                                            target
                                                .send(frame, peer_ticket.as_ref(), &forwarding_for_task)
                                                .await,
                                        )
                                    } else if forwarding_for_task.is_enabled() {
                                        Some(
                                            target
                                                .send(frame, peer_ticket.as_ref(), &forwarding_for_task)
                                                .await,
                                        )
                                    } else {
                                        None
                                    };
                                    // The frame taken from the queue is
                                    // settled: the actor may deliver
                                    // directly again once the queue is empty.
                                    queue_for_task.finish_delivery();
                                    match result {
                                        Some(Ok(true)) => delivery_for_task.record_delivery(),
                                        Some(Ok(false)) | None => {}
                                        Some(Err(_)) => {
                                            let _ = event_tx.send(route_for_task.clone()).await;
                                            return;
                                        }
                                    }
                                }
                            });
                            let task_abort = task.abort_handle();
                            prune_sink_tasks(&sink_tasks_for_actor);
                            sink_tasks_for_actor
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .push(task);
                            let mut group_key = CodecGroupKey::new(&codec, target_pt);
                            if queue.peer_ticket.is_some() {
                                group_key.peer_route = Some(route_id.clone());
                            }
                            groups.entry(group_key.clone())
                                .or_insert_with(|| CodecGroup::new(
                                    &source_codec,
                                    source_pt,
                                    codec.clone(),
                                    target_pt,
                                ))
                                .sinks.insert(route_id.clone());
                            sinks.insert(route_id, SinkRuntime {
                                target_codec: codec,
                                target_pt,
                                group_key,
                                owner_liveness,
                                forwarding,
                                _admission: admission,
                                clock: RtpClockTranslator::new(
                                    source_codec.clock_rate_hz,
                                    target_clock_rate_hz,
                                ),
                                queue,
                                task: task_abort,
                                warmup_since: None,
                                observation_since: None,
                                history: VecDeque::new(),
                                rolling_drops: 0,
                                delivery,
                                drain_on_close,
                                offered_frames: 0,
                                dropped_frames: 0,
                            });
                            source_routing_started = true;
                            aggregate_metrics.set_sink_count(sinks.len());
                            aggregate_metrics.set_codec_group_count(groups.len());
                            publish_actor_snapshot(
                                &snapshot_for_task,
                                &graph_id_for_task,
                                source_state,
                                &source_codec,
                                source_pt,
                                &sinks,
                                &groups,
                                &stats,
                            );
                            snapshot_dirty = false;
                            activate_route(&route_statuses_for_actor, &status_route_id);

                            if first_sink {
                                let mut terminal = Vec::new();
                                while let Some(frame) = pre_sink_buffer.pop_front() {
                                    terminal.extend(route_source_frame(
                                        &graph_id_for_task,
                                        frame,
                                        source_pt,
                                        telephone_event_pt,
                                        &policy,
                                        &mut sinks,
                                        &mut groups,
                                        &mut stats,
                                        &counters,
                                    ));
                                }
                                snapshot_dirty = true;
                                if !terminal.is_empty() {
                                    aggregate_metrics.set_sink_count(sinks.len());
                                    aggregate_metrics.set_codec_group_count(groups.len());
                                    publish_actor_snapshot(
                                        &snapshot_for_task,
                                        &graph_id_for_task,
                                        source_state,
                                        &source_codec,
                                        source_pt,
                                        &sinks,
                                        &groups,
                                        &stats,
                                    );
                                    snapshot_dirty = false;
                                    for (route_id, reason) in terminal {
                                        terminate_route(
                                            &route_statuses_for_actor,
                                            &route_id,
                                            reason,
                                        );
                                    }
                                }
                            }
                        }
                        Command::Flush { ack } => {
                            // Barge-in: everything queued is stale. Drop it on
                            // every sink so playout stops now rather than
                            // after the jitter buffer drains. "Queued" also
                            // means audio a re-framing transcoder is holding
                            // for a full target frame — it predates the flush
                            // just as surely as anything in a sink queue, it
                            // is simply less than one frame of it. The ack
                            // still counts whole queued frames only.
                            for group in groups.values_mut() {
                                if let Some(transcoder) = group.transcoder.as_mut() {
                                    transcoder.discard_pending();
                                }
                            }
                            let dropped: usize =
                                sinks.values().map(|sink| sink.queue.flush()).sum();
                            if dropped > 0 {
                                metrics::counter!("rvoip_media_graph_flushed_frames_total")
                                    .increment(dropped as u64);
                            }
                            if let Some(ack) = ack {
                                let _ = ack.send(dropped);
                            }
                        }
                        Command::Drain { route_id, ack } => {
                            if !sinks.get(&route_id).is_some_and(|sink| sink.drain_on_close) {
                                let _ = ack.send(false);
                                continue;
                            }
                            let sink = sinks.remove(&route_id).expect("recording route checked");
                            if let Some(group) = groups.get_mut(&sink.group_key) { group.sinks.remove(&route_id); }
                            groups.retain(|_, group| !group.sinks.is_empty());
                            let statuses = Arc::clone(&route_statuses_for_actor);
                            sink.queue.seal();
                            tokio::spawn(async move {
                                let complete = wait_for_recording_delivery(&sink).await;
                                drop(sink);
                                terminate_route(&statuses, &route_id, MediaGraphRouteTerminalReason::OwnerRemoved);
                                let _ = ack.send(complete);
                            });
                            aggregate_metrics.set_sink_count(sinks.len());
                            aggregate_metrics.set_codec_group_count(groups.len());
                            snapshot_dirty = true;
                        }
                        Command::Remove { route_id, ack } => {
                            let removed = remove_sink(&route_id, &mut sinks, &mut groups);
                            prune_sink_tasks(&sink_tasks_for_actor);
                            aggregate_metrics.set_sink_count(sinks.len());
                            aggregate_metrics.set_codec_group_count(groups.len());
                            if removed {
                                publish_actor_snapshot(
                                    &snapshot_for_task,
                                    &graph_id_for_task,
                                    source_state,
                                    &source_codec,
                                    source_pt,
                                    &sinks,
                                    &groups,
                                    &stats,
                                );
                                snapshot_dirty = false;
                                terminate_route(
                                    &route_statuses_for_actor,
                                    &route_id,
                                    MediaGraphRouteTerminalReason::OwnerRemoved,
                                );
                            }
                            if let Some(ack) = ack {
                                let _ = ack.send(removed);
                            }
                        }
                        Command::UpdateSourceCodec { codec, source_pt: new_source_pt, ack } => {
                            source_codec = codec;
                            source_pt = new_source_pt;
                            telephone_event_pt = bridge_telephone_event_payload_type(
                                source_telephone_event,
                                source_pt,
                            );
                            rebuild_transcoders(
                                &source_codec,
                                source_pt,
                                &mut sinks,
                                &mut groups,
                            );
                            publish_actor_snapshot(
                                &snapshot_for_task,
                                &graph_id_for_task,
                                source_state,
                                &source_codec,
                                source_pt,
                                &sinks,
                                &groups,
                                &stats,
                            );
                            snapshot_dirty = false;
                            let _ = ack.send(Ok(()));
                        }
                        Command::SetSourceTelephoneEvent { telephone_event, ack } => {
                            source_telephone_event = telephone_event;
                            telephone_event_pt = bridge_telephone_event_payload_type(
                                source_telephone_event,
                                source_pt,
                            );
                            let _ = ack.send(Ok(()));
                        }
                        Command::UpdateSinkCodec { route_id, codec, target_pt, ack } => {
                            let result = update_sink_group(
                                &route_id,
                                codec,
                                target_pt,
                                &source_codec,
                                source_pt,
                                &mut sinks,
                                &mut groups,
                            );
                            aggregate_metrics.set_codec_group_count(groups.len());
                            if result.is_ok() {
                                publish_actor_snapshot(
                                    &snapshot_for_task,
                                    &graph_id_for_task,
                                    source_state,
                                    &source_codec,
                                    source_pt,
                                    &sinks,
                                    &groups,
                                    &stats,
                                );
                                snapshot_dirty = false;
                            }
                            let _ = ack.send(result);
                        }
                        Command::UpdateRoute {
                            route_id,
                            source_codec: new_source_codec,
                            source_pt: new_source_pt,
                            target_codec,
                            target_pt,
                            ack,
                        } => {
                            source_codec = new_source_codec;
                            source_pt = new_source_pt;
                            telephone_event_pt = bridge_telephone_event_payload_type(
                                source_telephone_event,
                                source_pt,
                            );
                            rebuild_transcoders(
                                &source_codec,
                                source_pt,
                                &mut sinks,
                                &mut groups,
                            );
                            // Preserve the original API's success-on-missing-route behavior.
                            if sinks.contains_key(&route_id) {
                                let _ = update_sink_group(
                                    &route_id,
                                    target_codec,
                                    target_pt,
                                    &source_codec,
                                    source_pt,
                                    &mut sinks,
                                    &mut groups,
                                );
                            }
                            aggregate_metrics.set_codec_group_count(groups.len());
                            publish_actor_snapshot(
                                &snapshot_for_task,
                                &graph_id_for_task,
                                source_state,
                                &source_codec,
                                source_pt,
                                &sinks,
                                &groups,
                                &stats,
                            );
                            snapshot_dirty = false;
                            let _ = ack.send(Ok(()));
                        }
                        Command::Snapshot(reply) => {
                            // The waiting caller may have timed out while media
                            // was being processed. Skip stale diagnostic work.
                            if reply.is_closed() {
                                continue;
                            }
                            let snapshot = Arc::new(build_snapshot(
                                &graph_id_for_task,
                                source_state,
                                &source_codec,
                                source_pt,
                                &sinks,
                                &groups,
                                &stats,
                            ));
                            publish_snapshot(&snapshot_for_task, Arc::clone(&snapshot));
                            snapshot_dirty = false;
                            let _ = reply.send(snapshot);
                        }
                        Command::Shutdown => {
                            source_state = MediaGraphSourceState::Shutdown;
                            break;
                        }
                    }
                }
                closed_route = sink_event_rx.recv() => {
                    if let Some(route_id) = closed_route {
                        let removed = remove_sink(&route_id, &mut sinks, &mut groups);
                        aggregate_metrics.set_sink_count(sinks.len());
                        aggregate_metrics.set_codec_group_count(groups.len());
                        if removed {
                            publish_actor_snapshot(
                                &snapshot_for_task,
                                &graph_id_for_task,
                                source_state,
                                &source_codec,
                                source_pt,
                                &sinks,
                                &groups,
                                &stats,
                            );
                            snapshot_dirty = false;
                            terminate_route(
                                &route_statuses_for_actor,
                                &route_id,
                                MediaGraphRouteTerminalReason::TargetClosed,
                            );
                        }
                    }
                }
                frame = source.recv(), if !backpressured => {
                    // A managed owner may have been dropped while the bounded
                    // control queue was full. Prune before routing the next
                    // frame so an orphan never receives further media.
                    let owner_removed =
                        prune_cancelled_owner_sinks(&mut sinks, &mut groups);
                    if !owner_removed.is_empty() {
                        aggregate_metrics.set_sink_count(sinks.len());
                        aggregate_metrics.set_codec_group_count(groups.len());
                        publish_actor_snapshot(
                            &snapshot_for_task,
                            &graph_id_for_task,
                            source_state,
                            &source_codec,
                            source_pt,
                            &sinks,
                            &groups,
                            &stats,
                        );
                        for route_id in owner_removed {
                            terminate_route(
                                &route_statuses_for_actor,
                                &route_id,
                                MediaGraphRouteTerminalReason::OwnerRemoved,
                            );
                        }
                    }
                    let Some(frame) = frame else {
                        if !pre_sink_buffer.is_empty() {
                            let dropped = pre_sink_buffer.len() as u64;
                            pre_sink_buffer.clear();
                            stats.dropped_frames =
                                stats.dropped_frames.saturating_add(dropped);
                            metrics::counter!(
                                "rvoip_media_graph_drops_total",
                                "reason" => "source-closed-before-sink"
                            )
                            .increment(dropped);
                        }
                        source_state = MediaGraphSourceState::Closed;
                        break;
                    };
                    stats.source_frames = stats.source_frames.saturating_add(1);
                    record_source_activity(
                        &mut last_activity_at,
                        &mut activity_pending,
                        Utc::now(),
                    );
                    snapshot_dirty = true;
                    counters.source_frames.increment(1);
                    if !source_routing_started {
                        if policy.pre_sink_buffer_frames > 0 {
                            if pre_sink_buffer.len() == policy.pre_sink_buffer_frames {
                                pre_sink_buffer.pop_front();
                                stats.dropped_frames = stats.dropped_frames.saturating_add(1);
                                metrics::counter!(
                                    "rvoip_media_graph_drops_total",
                                    "reason" => "pre-sink-buffer-full"
                                )
                                .increment(1);
                            }
                            pre_sink_buffer.push_back(frame);
                        } else {
                            stats.dropped_frames = stats.dropped_frames.saturating_add(1);
                            metrics::counter!(
                                "rvoip_media_graph_drops_total",
                                "reason" => "pre-sink-buffer-disabled"
                            )
                            .increment(1);
                        }
                    } else {
                        let terminal = route_source_frame(
                            &graph_id_for_task,
                            frame,
                            source_pt,
                            telephone_event_pt,
                            &policy,
                            &mut sinks,
                            &mut groups,
                            &mut stats,
                            &counters,
                        );
                        aggregate_metrics.set_sink_count(sinks.len());
                        aggregate_metrics.set_codec_group_count(groups.len());
                        if !terminal.is_empty() {
                            publish_actor_snapshot(
                                &snapshot_for_task,
                                &graph_id_for_task,
                                source_state,
                                &source_codec,
                                source_pt,
                                &sinks,
                                &groups,
                                &stats,
                            );
                            snapshot_dirty = false;
                            for (route_id, reason) in terminal {
                                terminate_route(
                                    &route_statuses_for_actor,
                                    &route_id,
                                    reason,
                                );
                            }
                        }
                    }
                }
                _ = snapshot_tick.tick() => {
                    // Periodic maintenance guarantees convergence even when
                    // the source is idle and Drop could not enqueue Remove.
                    let owner_removed =
                        prune_cancelled_owner_sinks(&mut sinks, &mut groups);
                    prune_sink_tasks(&sink_tasks_for_actor);
                    if !owner_removed.is_empty() {
                        aggregate_metrics.set_sink_count(sinks.len());
                        aggregate_metrics.set_codec_group_count(groups.len());
                    }
                    if snapshot_dirty || !owner_removed.is_empty() {
                        publish_snapshot(
                            &snapshot_for_task,
                            Arc::new(build_snapshot(
                                &graph_id_for_task,
                                source_state,
                                &source_codec,
                                source_pt,
                                &sinks,
                                &groups,
                                &stats,
                            )),
                        );
                        snapshot_dirty = false;
                    }
                    for route_id in owner_removed {
                        terminate_route(
                            &route_statuses_for_actor,
                            &route_id,
                            MediaGraphRouteTerminalReason::OwnerRemoved,
                        );
                    }
                }
                _ = activity_tick.tick() => {
                    publish_pending_activity(
                        &activity_tx,
                        &mut activity_pending,
                        last_activity_at,
                        stats.source_frames,
                    );
                }
            }
        }

        // Preserve the last accepted frame even when the source closes or a
        // graceful graph shutdown happens before the next coalescing tick.
        // Lifecycle ownership is revalidated by the Orchestrator before this
        // retained observation can become an authoritative event.
        publish_pending_activity(
            &activity_tx,
            &mut activity_pending,
            last_activity_at,
            stats.source_frames,
        );
        // Preserve immediate cancellation for playout. Recording routes opt in
        // to a single bounded drain window while their consumers keep reading.
        sinks.retain(|_, sink| sink.drain_on_close);
        for sink in sinks.values() {
            sink.queue.seal();
        }
        // Wait for the draining delivery tasks to end (their guards signal
        // it) instead of polling them every millisecond.
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            for sink in sinks.values() {
                sink.delivery.wait_pump_finished().await;
            }
        })
        .await;
        sinks.clear();
        groups.clear();
        aggregate_metrics.set_sink_count(0);
        aggregate_metrics.set_codec_group_count(0);
        publish_snapshot(
            &snapshot_for_task,
            Arc::new(build_snapshot(
                &graph_id_for_task,
                source_state,
                &source_codec,
                source_pt,
                &sinks,
                &groups,
                &stats,
            )),
        );
        if lane_inline {
            // Once per graph, not per frame.
            metrics::counter!("rvoip_media_graph_inline_deliveries_total")
                .increment(stats.inline_deliveries);
            metrics::counter!("rvoip_media_graph_inline_fallbacks_total")
                .increment(stats.inline_fallbacks);
        }
        debug!(graph_id = %graph_id_for_task, ?source_state, "rvoip media graph stopped");
    };
    // The route delivery tasks are spawned from inside the actor, so they run
    // on the actor's runtime too.
    let task = match runtime {
        Some(runtime) => runtime.spawn(actor),
        None => tokio::spawn(actor),
    };

    Ok(MediaGraphHandle {
        graph_id,
        commands: command_tx,
        abort: task.abort_handle(),
        actor_join: Arc::new(tokio::sync::Mutex::new(Some(task))),
        latest_snapshot,
        snapshot_in_flight,
        completion: completion_rx,
        activity: activity_rx,
        route_statuses,
        sink_admission,
    })
}

fn publish_pending_activity(
    sender: &watch::Sender<Option<MediaGraphActivityObservation>>,
    pending: &mut bool,
    observed_at: Option<DateTime<Utc>>,
    source_frames: u64,
) {
    if !std::mem::replace(pending, false) {
        return;
    }
    let observed_at = observed_at.expect("pending media activity has an observation time");
    sender.send_replace(Some(MediaGraphActivityObservation {
        source_frames,
        observed_at,
    }));
}

fn record_source_activity(
    last_observed_at: &mut Option<DateTime<Utc>>,
    pending: &mut bool,
    observed_at: DateTime<Utc>,
) {
    *last_observed_at =
        Some(last_observed_at.map_or(observed_at, |previous| previous.max(observed_at)));
    *pending = true;
}

fn publish_actor_snapshot(
    retained: &RetainedSnapshot,
    graph_id: &MediaGraphId,
    source_state: MediaGraphSourceState,
    source_codec: &CodecInfo,
    source_pt: u8,
    sinks: &HashMap<MediaRouteId, SinkRuntime>,
    groups: &HashMap<CodecGroupKey, CodecGroup>,
    stats: &GraphStats,
) {
    publish_snapshot(
        retained,
        Arc::new(build_snapshot(
            graph_id,
            source_state,
            source_codec,
            source_pt,
            sinks,
            groups,
            stats,
        )),
    );
}

/// Per-frame counters of one graph, resolved once when the graph starts
/// instead of looking each one up in the recorder for every frame.
struct GraphCounters {
    /// `rvoip_media_graph_source_frames_total`.
    source_frames: metrics::Counter,
    /// `rvoip_media_graph_frames_total`: frames offered to a sink.
    sink_offers: metrics::Counter,
}

impl GraphCounters {
    fn new() -> Self {
        Self {
            source_frames: metrics::counter!("rvoip_media_graph_source_frames_total"),
            sink_offers: metrics::counter!("rvoip_media_graph_frames_total"),
        }
    }
}

/// Route one already-accounted source frame. Payload transcoding remains once
/// per codec group, while each sink advances its own RTP clock so a group
/// re-key cannot reset that route's timestamp epoch.
fn route_source_frame(
    graph_id: &MediaGraphId,
    frame: MediaFrame,
    source_pt: u8,
    telephone_event_pt: Option<u8>,
    policy: &MediaGraphPolicy,
    sinks: &mut HashMap<MediaRouteId, SinkRuntime>,
    groups: &mut HashMap<CodecGroupKey, CodecGroup>,
    stats: &mut GraphStats,
    counters: &GraphCounters,
) -> Vec<(MediaRouteId, MediaGraphRouteTerminalReason)> {
    if groups.is_empty() {
        // Every route is gone but the source is still producing. Discarding is
        // deliberate — stale RTP must not be replayed to a future attachment —
        // but it must not be *unaccounted*. Without this, `source_frames`
        // climbs while `sink_offers` and `dropped_frames` stay frozen, which
        // reads as "the source went quiet" rather than "the media is being
        // blackholed". A live incident discarded several hundred frames this
        // way with no counter to point at.
        stats.sinkless_frames = stats.sinkless_frames.saturating_add(1);
        metrics::counter!("rvoip_media_graph_sinkless_frames_total").increment(1);
        if !stats.sinkless_episode_reported {
            stats.sinkless_episode_reported = true;
            tracing::warn!(
                graph_id = %graph_id,
                sinkless_frames = stats.sinkless_frames,
                "media graph has no sinks; discarding source frames until a route is attached"
            );
        }
        return Vec::new();
    }
    // A later loss of every route is a new operator-visible episode.
    stats.sinkless_episode_reported = false;
    let now = Instant::now();
    let mut evict = Vec::new();
    let mut closed = Vec::new();
    // RFC 4733 telephone-event passes through untranscoded, on the source
    // leg's telephone-event payload type only: a frame on any other payload
    // type, 101 included, is the source codec's media.
    let is_telephone_event = is_telephone_event_frame(&frame, telephone_event_pt);
    // The input frame moves into the last group that uses it; earlier groups
    // take a clone. With one group (the common bridge) nothing is cloned.
    let group_count = groups.len();
    let mut frame = Some(frame);

    for (group_index, group) in groups.values_mut().enumerate() {
        // Skip before transcoding, not merely before enqueueing the output.
        // Otherwise a partial packet received while staged could be emitted
        // after activation. Peer groups are isolated from observer groups.
        if group.sinks.iter().all(|route| {
            sinks.get(route).is_none_or(|sink| {
                sink.queue
                    .peer_ticket
                    .as_ref()
                    .is_some_and(|ticket| !ticket.is_active())
            })
        }) {
            continue;
        }
        group.source_frames_routed = group.source_frames_routed.saturating_add(1);

        let Some(input) = frame.as_ref() else {
            // Unreachable: the frame is only moved out for the last group.
            continue;
        };
        let last_group = group_index + 1 == group_count;
        // The input for this group's output: moved for the last group,
        // cloned otherwise.
        let take_input = |frame: &mut Option<MediaFrame>| -> MediaFrame {
            if last_group {
                frame
                    .take()
                    .expect("input frame present for the last group")
            } else {
                frame
                    .as_ref()
                    .expect("input frame present until the last group")
                    .clone()
            }
        };

        // What this group emits for this input. Usually one frame; a
        // fixed-frame target fed a different packet time can yield none (the
        // audio is held until a frame is full) or several.
        let mut grouped = std::mem::take(&mut group.emitted);
        debug_assert!(grouped.is_empty());
        if !is_telephone_event {
            if let Some(transcoder) = group.transcoder.as_mut() {
                group.transcode_operations = group.transcode_operations.saturating_add(1);
                stats.transcode_operations = stats.transcode_operations.saturating_add(1);
                group.transcodes_counter.increment(1);
                match transcoder.transcode(&input.payload, input.timestamp_rtp) {
                    Ok(transcoded) => {
                        let produced_count = transcoded.len();
                        for (produced_index, produced) in transcoded.into_iter().enumerate() {
                            let mut out = if produced_index + 1 == produced_count {
                                take_input(&mut frame)
                            } else {
                                frame
                                    .as_ref()
                                    .expect("input frame present while transcoding")
                                    .clone()
                            };
                            out.payload = produced.payload.into();
                            out.payload_type = Some(group.target_pt);
                            out.timestamp_rtp = produced.timestamp_rtp;
                            grouped.push(out);
                        }
                    }
                    Err(error) => {
                        stats.transcode_errors = stats.transcode_errors.saturating_add(1);
                        warn!(
                            %error,
                            source_pt,
                            target_pt = group.target_pt,
                            "media graph transcode failed"
                        );
                        metrics::counter!("rvoip_media_graph_transcode_errors_total").increment(1);
                        group.emitted = grouped;
                        continue;
                    }
                }
            } else {
                // Passthrough still egresses as the group's codec: restamp the
                // target PT so a bypassed opus↔opus bridge whose legs
                // negotiated different numbers delivers what the sink's SDP
                // promised. Same bytes, correct header.
                let mut out = take_input(&mut frame);
                out.payload_type = Some(group.target_pt);
                grouped.push(out);
            }
        } else {
            grouped.push(take_input(&mut frame));
        }

        // The last sink that takes this group's output gets the frames moved
        // into it; earlier sinks get clones. Same sinks, same order: with one
        // sink nothing is cloned.
        let receives = |route_id: &MediaRouteId| {
            sinks.get(route_id).is_some_and(|sink| {
                sink.forwarding.is_enabled() || sink.forwarding.accepts_while_disabled()
            })
        };
        let last_receiver = group
            .sinks
            .iter()
            .enumerate()
            .filter(|(_, route_id)| receives(route_id))
            .last()
            .map(|(index, _)| index);

        for (sink_index, route_id) in group.sinks.iter().enumerate() {
            let Some(sink) = sinks.get_mut(route_id) else {
                continue;
            };
            if !sink.forwarding.is_enabled() && !sink.forwarding.accepts_while_disabled() {
                continue;
            }
            let mut offer = |routed: MediaFrame| {
                offer_routed_frame(
                    routed,
                    is_telephone_event,
                    route_id,
                    sink,
                    now,
                    policy,
                    stats,
                    counters,
                    &mut closed,
                    &mut evict,
                )
            };
            if Some(sink_index) == last_receiver {
                for routed in grouped.drain(..) {
                    if !offer(routed) {
                        break;
                    }
                }
            } else {
                for produced in &grouped {
                    if !offer(produced.clone()) {
                        break;
                    }
                }
            }
        }
        grouped.clear();
        group.emitted = grouped;
    }

    closed.sort();
    closed.dedup();
    evict.sort();
    evict.dedup();
    let mut terminal = Vec::with_capacity(closed.len() + evict.len());
    for route_id in closed {
        if remove_sink(&route_id, sinks, groups) {
            terminal.push((route_id, MediaGraphRouteTerminalReason::TargetClosed));
        }
    }
    for route_id in evict {
        if let Some(sink) = sinks.get(&route_id) {
            stats.record_eviction(route_id.clone(), sink);
            metrics::counter!(
                "rvoip_media_graph_evictions_total",
                "reason" => "slow-consumer"
            )
            .increment(1);
        }
        if remove_sink(&route_id, sinks, groups) {
            terminal.push((route_id, MediaGraphRouteTerminalReason::SlowConsumerEvicted));
        }
    }
    terminal
}

/// Offer one routed frame to one sink. Returns `false` when the sink is
/// closed and must take no more of this input's frames.
#[allow(clippy::too_many_arguments)]
fn offer_routed_frame(
    mut routed: MediaFrame,
    is_telephone_event: bool,
    route_id: &MediaRouteId,
    sink: &mut SinkRuntime,
    now: Instant,
    policy: &MediaGraphPolicy,
    stats: &mut GraphStats,
    counters: &GraphCounters,
    closed: &mut Vec<MediaRouteId>,
    evict: &mut Vec<MediaRouteId>,
) -> bool {
    let produced_timestamp = routed.timestamp_rtp;
    if !is_telephone_event {
        // Translated from the produced frame's own timestamp, not
        // the input's: a re-framed run emits several, and they
        // must not all land on one instant.
        routed.timestamp_rtp = sink.clock.translate(produced_timestamp);
    }
    // A lane-inline route takes the frame directly while its queue
    // is idle (the delivery task holds nothing, so the order is
    // the queue's); a full target hands it back to the queue.
    let mut delivered_inline = false;
    let offer = match sink.queue.inline_target.as_ref() {
        Some(target) if sink.forwarding.is_enabled() && sink.queue.is_idle() => {
            match target.try_send_now(routed, sink.queue.peer_ticket.as_ref(), &sink.forwarding) {
                InlineSend::Delivered(delivered) => {
                    stats.inline_deliveries = stats.inline_deliveries.saturating_add(1);
                    delivered_inline = delivered;
                    OfferResult::Enqueued
                }
                InlineSend::Suppressed => OfferResult::Suppressed,
                InlineSend::Full(frame) => {
                    stats.inline_fallbacks = stats.inline_fallbacks.saturating_add(1);
                    sink.queue.offer(frame)
                }
                InlineSend::Closed => OfferResult::Closed,
            }
        }
        _ => sink.queue.offer(routed),
    };
    if offer == OfferResult::Suppressed {
        return true;
    }
    if offer == OfferResult::Closed {
        closed.push(route_id.clone());
        return false;
    }
    let dropped = offer == OfferResult::DroppedOldest;
    stats.sink_offers = stats.sink_offers.saturating_add(1);
    counters.sink_offers.increment(1);
    if dropped {
        stats.dropped_frames = stats.dropped_frames.saturating_add(1);
        metrics::counter!(
            "rvoip_media_graph_drops_total",
            "reason" => "queue-full"
        )
        .increment(1);
    }
    if sink.record_offer(now, dropped, policy) {
        evict.push(route_id.clone());
    }
    if delivered_inline {
        // After the offer is counted, as a delivery task records
        // a delivery only after the actor's offer.
        sink.delivery.record_delivery();
    }
    true
}

fn update_sink_group(
    route_id: &MediaRouteId,
    codec: CodecInfo,
    target_pt: u8,
    source_codec: &CodecInfo,
    source_pt: u8,
    sinks: &mut HashMap<MediaRouteId, SinkRuntime>,
    groups: &mut HashMap<CodecGroupKey, CodecGroup>,
) -> Result<()> {
    let Some(sink) = sinks.get_mut(route_id) else {
        return Err(RvoipError::InvalidState("media graph sink not found"));
    };
    if let Some(group) = groups.get_mut(&sink.group_key) {
        group.sinks.remove(route_id);
    }
    let mut group_key = CodecGroupKey::new(&codec, target_pt);
    if sink.queue.peer_ticket.is_some() {
        group_key.peer_route = Some(route_id.clone());
    }
    sink.clock
        .reconfigure(source_codec.clock_rate_hz, codec.clock_rate_hz);
    sink.target_codec = codec.clone();
    sink.target_pt = target_pt;
    sink.group_key = group_key.clone();
    // Re-arm the establishment warm-up. A renegotiated consumer (re-INVITE,
    // hold/resume, ICE restart, codec change) restarts its pacing and is slow
    // to drain again for exactly the reason it was at call setup. A one-shot
    // warm-up guards only the first seconds of a call; FreeSWITCH re-arms its
    // equivalent from every path that disturbs timing, and this is that path.
    //
    // Clearing the history alongside the anchor is required for the same
    // reason the warm-up skips the push: retained drops would otherwise evict
    // on the first offer after the new warm-up expired. The renegotiated media
    // likewise earns a fresh steady-state observation.
    sink.warmup_since = None;
    sink.observation_since = None;
    sink.history.clear();
    sink.rolling_drops = 0;
    groups.retain(|_, group| !group.sinks.is_empty());
    groups
        .entry(group_key)
        .or_insert_with(|| CodecGroup::new(source_codec, source_pt, codec, target_pt))
        .sinks
        .insert(route_id.clone());
    Ok(())
}

fn rebuild_transcoders(
    source_codec: &CodecInfo,
    source_pt: u8,
    sinks: &mut HashMap<MediaRouteId, SinkRuntime>,
    groups: &mut HashMap<CodecGroupKey, CodecGroup>,
) {
    for sink in sinks.values_mut() {
        sink.clock
            .reconfigure(source_codec.clock_rate_hz, sink.target_codec.clock_rate_hz);
    }
    for group in groups.values_mut() {
        group.transcoder = make_transcoder(
            source_codec,
            source_pt,
            &group.target_codec,
            group.target_pt,
        );
    }
}

async fn wait_for_recording_delivery(sink: &SinkRuntime) -> bool {
    if tokio::time::timeout(Duration::from_secs(2), sink.delivery.wait_pump_finished())
        .await
        .is_err()
    {
        return false;
    }
    sink.delivery.offered.load(Ordering::SeqCst) == sink.delivery.delivered.load(Ordering::SeqCst)
}

fn remove_sink(
    route_id: &MediaRouteId,
    sinks: &mut HashMap<MediaRouteId, SinkRuntime>,
    groups: &mut HashMap<CodecGroupKey, CodecGroup>,
) -> bool {
    let Some(sink) = sinks.remove(route_id) else {
        return false;
    };
    if let Some(group) = groups.get_mut(&sink.group_key) {
        group.sinks.remove(route_id);
    }
    groups.retain(|_, group| !group.sinks.is_empty());
    true
}

/// Remove managed routes whose sole owner has cancelled them. The scan is
/// bounded by `MediaGraphPolicy::max_sinks`; it never creates a fallback task
/// or channel when the control queue is saturated.
fn prune_cancelled_owner_sinks(
    sinks: &mut HashMap<MediaRouteId, SinkRuntime>,
    groups: &mut HashMap<CodecGroupKey, CodecGroup>,
) -> Vec<MediaRouteId> {
    let mut cancelled = sinks
        .iter()
        .filter_map(|(route_id, sink)| sink.owner_liveness.is_cancelled().then(|| route_id.clone()))
        .collect::<Vec<_>>();
    cancelled.sort();
    cancelled.retain(|route_id| remove_sink(route_id, sinks, groups));
    if !cancelled.is_empty() {
        metrics::counter!(
            "rvoip_media_graph_owner_prunes_total",
            "phase" => "installed"
        )
        .increment(cancelled.len() as u64);
    }
    cancelled
}

fn codec_for_payload_type(payload_type: u8) -> Option<CodecInfo> {
    let (name, clock_rate_hz) = match payload_type {
        0 => ("pcmu", 8_000),
        8 => ("pcma", 8_000),
        18 => ("g729", 8_000),
        111 => ("opus", 48_000),
        PCM_S16LE => ("pcm_s16le", 16_000),
        _ => return None,
    };
    Some(CodecInfo {
        name: name.into(),
        clock_rate_hz,
        channels: 1,
        fmtp: None,
        // This compatibility path starts from a bare graph key and can infer
        // only the conventional mappings above. Transport-negotiated dynamic
        // codecs arrive as a complete CodecInfo and do not pass through this
        // number-only lookup.
        payload_type: Some(payload_type),
    })
}

fn build_snapshot(
    graph_id: &MediaGraphId,
    source_state: MediaGraphSourceState,
    source_codec: &CodecInfo,
    source_pt: u8,
    sinks: &HashMap<MediaRouteId, SinkRuntime>,
    groups: &HashMap<CodecGroupKey, CodecGroup>,
    stats: &GraphStats,
) -> MediaGraphSnapshot {
    let mut sink_snapshots: Vec<_> = sinks
        .iter()
        .map(|(route_id, sink)| {
            let (rolling_samples, rolling_drops) = sink.rolling_drop_counts();
            MediaGraphSinkSnapshot {
                route_id: route_id.clone(),
                target_codec: sink.target_codec.clone(),
                target_payload_type: sink.target_pt,
                queue_depth: sink.queue.depth(),
                queue_capacity: sink.queue.capacity,
                offered_frames: sink.offered_frames,
                dropped_frames: sink.dropped_frames,
                rolling_samples,
                rolling_drops,
                rolling_drop_ratio: if rolling_samples == 0 {
                    0.0
                } else {
                    rolling_drops as f32 / rolling_samples as f32
                },
            }
        })
        .collect();
    sink_snapshots.sort_by(|a, b| a.route_id.cmp(&b.route_id));

    let mut codec_groups: Vec<_> = groups
        .values()
        .map(|group| {
            let mut sink_routes: Vec<_> = group.sinks.iter().cloned().collect();
            sink_routes.sort();
            MediaGraphCodecGroupSnapshot {
                target_codec: group.target_codec.clone(),
                target_payload_type: group.target_pt,
                sink_routes,
                transcoding: group.transcoder.is_some(),
                source_frames_routed: group.source_frames_routed,
                transcode_operations: group.transcode_operations,
            }
        })
        .collect();
    codec_groups.sort_by(|a, b| {
        (
            a.target_payload_type,
            a.target_codec.name.as_str(),
            a.target_codec.clock_rate_hz,
            a.target_codec.channels,
            a.target_codec.fmtp.as_deref(),
        )
            .cmp(&(
                b.target_payload_type,
                b.target_codec.name.as_str(),
                b.target_codec.clock_rate_hz,
                b.target_codec.channels,
                b.target_codec.fmtp.as_deref(),
            ))
    });

    MediaGraphSnapshot {
        graph_id: graph_id.clone(),
        source_state,
        source_codec: source_codec.clone(),
        source_payload_type: source_pt,
        source_frames: stats.source_frames,
        sinkless_frames: stats.sinkless_frames,
        sink_offers: stats.sink_offers,
        dropped_frames: stats.dropped_frames,
        evictions: stats.evictions,
        transcode_operations: stats.transcode_operations,
        transcode_errors: stats.transcode_errors,
        sinks: sink_snapshots,
        codec_groups,
        recent_evictions: stats.recent_evictions.iter().cloned().collect(),
    }
}

fn publish_snapshot(shared: &RetainedSnapshot, snapshot: Arc<MediaGraphSnapshot>) {
    *shared
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = snapshot;
}

fn read_snapshot(snapshot: &RetainedSnapshot) -> Arc<MediaGraphSnapshot> {
    Arc::clone(
        &snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes;
    use chrono::{Duration as ChronoDuration, Utc};

    use super::*;
    use crate::ids::StreamId;
    use crate::stream::StreamKind;

    fn codec(name: &str, clock_rate: u32) -> CodecInfo {
        CodecInfo {
            name: name.into(),
            clock_rate_hz: clock_rate,
            channels: 1,
            fmtp: None,
            payload_type: None,
        }
    }

    #[tokio::test]
    async fn every_sink_receives_every_frame_when_the_last_one_takes_ownership() {
        // Three same-codec sinks share one group (two get clones, one gets
        // the moved frame) and a transcoding group gets its own output.
        let (source_tx, source_rx) = mpsc::channel(8);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let mut same = Vec::new();
        let mut routes = Vec::new();
        for _ in 0..3 {
            let (tx, rx) = mpsc::channel(8);
            let route = graph.add_managed_sink(codec("pcmu", 8_000), tx).unwrap();
            wait_for_route_state(&route.status(), MediaGraphRouteState::Active).await;
            routes.push(route);
            same.push(rx);
        }
        let (tx, mut transcoded) = mpsc::channel(8);
        let route = graph.add_managed_sink(codec("pcma", 8_000), tx).unwrap();
        wait_for_route_state(&route.status(), MediaGraphRouteState::Active).await;
        routes.push(route);

        for value in 1..=4u8 {
            let input = frame(value);
            source_tx.send(input.clone()).await.unwrap();
            for rx in &mut same {
                let out = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(out.payload, input.payload);
                assert_eq!(out.stream_id, input.stream_id);
                assert_eq!(out.payload_type, Some(0));
            }
            let out = tokio::time::timeout(Duration::from_secs(2), transcoded.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(out.payload.len(), 160);
            assert_ne!(out.payload, input.payload);
            assert_eq!(out.stream_id, input.stream_id);
            assert_eq!(out.payload_type, Some(8));
        }
        drop(routes);
        graph.shutdown_and_wait().await.unwrap();
    }

    #[test]
    fn graph_diagnostics_never_render_ids_or_codec_parameters() {
        const CANARY: &str = "media-graph-canary\r\nAuthorization: exposed";
        let codec = CodecInfo {
            name: CANARY.into(),
            clock_rate_hz: 48_000,
            channels: 1,
            fmtp: Some(CANARY.into()),
            payload_type: None,
        };
        let graph_id = MediaGraphId::from_string(CANARY);
        let key = CodecGroupKey::new(&codec, 111);
        let snapshot = MediaGraphSnapshot {
            graph_id,
            source_state: MediaGraphSourceState::Open,
            source_codec: codec,
            source_payload_type: 111,
            source_frames: 1,
            sinkless_frames: 0,
            sink_offers: 0,
            dropped_frames: 0,
            evictions: 0,
            transcode_operations: 0,
            transcode_errors: 0,
            sinks: Vec::new(),
            codec_groups: Vec::new(),
            recent_evictions: Vec::new(),
        };
        for debug in [format!("{key:?}"), format!("{snapshot:?}")] {
            assert!(!debug.contains(CANARY), "graph value leaked: {debug}");
        }
    }

    fn frame(value: u8) -> MediaFrame {
        frame_at(value, value as u32 * 160)
    }

    fn frame_at(value: u8, timestamp_rtp: u32) -> MediaFrame {
        frame_at_pt(value, timestamp_rtp, 0)
    }

    fn frame_at_pt(value: u8, timestamp_rtp: u32, payload_type: u8) -> MediaFrame {
        MediaFrame {
            stream_id: StreamId::from_string("strm_media_graph_test"),
            kind: StreamKind::Audio,
            payload: Bytes::from(vec![value; 160]),
            timestamp_rtp,
            captured_at: Utc::now(),
            payload_type: Some(payload_type),
        }
    }

    async fn wait_until(mut predicate: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !predicate() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("condition did not become true");
    }

    async fn wait_for_route_state(status: &MediaGraphRouteStatus, expected: MediaGraphRouteState) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while status.state() != expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("route state did not converge");
    }

    #[tokio::test]
    async fn peer_transport_queue_rechecks_generation_after_graph_enqueue() {
        use crate::bridge::peer_switch::PeerRouteTicket;
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let old = PeerRouteTicket::initial();
        let next = old.stage().unwrap();
        let (old_tx, mut old_rx) = mpsc::channel(4);
        let (next_tx, mut next_rx) = mpsc::channel(4);
        let old_route = graph
            .add_peer_sink_target(
                codec("pcmu", 8_000),
                MediaSinkTarget::Peer(old_tx),
                old.clone(),
            )
            .unwrap();
        let next_route = graph
            .add_peer_sink_target(
                codec("pcmu", 8_000),
                MediaSinkTarget::Peer(next_tx),
                next.clone(),
            )
            .unwrap();
        old_route.wait_active().await.unwrap();
        next_route.wait_active().await.unwrap();
        source_tx.send(frame(7)).await.unwrap();
        let queued = tokio::time::timeout(Duration::from_secs(2), old_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(next.commit_from(&old));
        assert!(
            queued.into_delivery().is_none(),
            "old frame cannot be sent after dequeue"
        );
        source_tx.send(frame(8)).await.unwrap();
        let (fresh, guard) = tokio::time::timeout(Duration::from_secs(2), next_rx.recv())
            .await
            .unwrap()
            .unwrap()
            .into_delivery()
            .unwrap();
        assert_eq!(fresh.payload[0], 8);
        let later = next.stage().unwrap();
        assert!(!later.commit_from(&next));
        drop(guard);
        assert!(later.commit_from(&next));
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn inactive_peer_does_not_feed_shared_codec_buffers() {
        use crate::bridge::peer_switch::PeerRouteTicket;
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let old = PeerRouteTicket::initial();
        let next = old.stage().unwrap();
        let (peer_tx, mut peer_rx) = mpsc::channel(4);
        let (record_tx, mut record_rx) = mpsc::channel(4);
        let peer = graph
            .add_peer_sink(codec("pcma", 8_000), peer_tx, next.clone())
            .unwrap();
        let recording = graph
            .add_recording_sink(codec("pcma", 8_000), record_tx)
            .unwrap();
        peer.wait_active().await.unwrap();
        recording.wait_active().await.unwrap();
        source_tx.send(frame(7)).await.unwrap();
        record_rx.recv().await.unwrap();
        let before = graph.snapshot().await;
        assert_eq!(
            before.codec_groups.len(),
            2,
            "peer codec state is isolated from recording"
        );
        assert_eq!(
            before.transcode_operations, 1,
            "inactive peer never enters transcoder"
        );
        assert!(peer_rx.try_recv().is_err());
        assert!(next.commit_from(&old));
        source_tx.send(frame(8)).await.unwrap();
        let recorded = record_rx.recv().await.unwrap();
        let spoken = peer_rx.recv().await.unwrap();
        assert_eq!(spoken.payload, recorded.payload);
        assert_eq!(graph.snapshot().await.transcode_operations, 3);
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn peer_cutover_keeps_recording_and_does_not_replay_staged_audio() {
        use crate::bridge::peer_switch::PeerRouteTicket;
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let old = PeerRouteTicket::initial();
        let next = old.stage().unwrap();
        let (old_tx, mut old_rx) = mpsc::channel(4);
        let (next_tx, mut next_rx) = mpsc::channel(4);
        let (record_tx, mut record_rx) = mpsc::channel(4);
        let old_route = graph
            .add_peer_sink(codec("pcmu", 8_000), old_tx, old.clone())
            .unwrap();
        let next_route = graph
            .add_peer_sink(codec("pcmu", 8_000), next_tx, next.clone())
            .unwrap();
        let recording = graph
            .add_recording_sink(codec("pcmu", 8_000), record_tx)
            .unwrap();
        old_route.wait_active().await.unwrap();
        next_route.wait_active().await.unwrap();
        recording.wait_active().await.unwrap();
        source_tx.send(frame(7)).await.unwrap();
        assert_eq!(old_rx.recv().await.unwrap().payload[0], 7);
        assert_eq!(record_rx.recv().await.unwrap().payload[0], 7);
        assert!(next_rx.try_recv().is_err());
        assert!(next.commit_from(&old));
        source_tx.send(frame(8)).await.unwrap();
        assert_eq!(next_rx.recv().await.unwrap().payload[0], 8);
        assert_eq!(record_rx.recv().await.unwrap().payload[0], 8);
        assert!(old_rx.try_recv().is_err());
        assert!(next_rx.try_recv().is_err());
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn one_source_reaches_multiple_sinks() {
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let graph_id = graph.id().clone();
        let (a_tx, mut a_rx) = mpsc::channel(4);
        let (b_tx, mut b_rx) = mpsc::channel(4);
        graph.add_sink(codec("pcmu", 8_000), a_tx).unwrap();
        graph.add_sink(codec("pcmu", 8_000), b_tx).unwrap();
        let snapshot = graph.snapshot().await;
        assert_eq!(snapshot.graph_id, graph_id);
        assert_eq!(snapshot.sinks.len(), 2);
        assert_eq!(snapshot.codec_groups.len(), 1);

        source_tx.send(frame(7)).await.unwrap();
        assert_eq!(a_rx.recv().await.unwrap().payload[0], 7);
        assert_eq!(b_rx.recv().await.unwrap().payload[0], 7);
        graph.shutdown();
    }

    #[tokio::test]
    async fn source_activity_is_retained_and_coalesced_per_interval() {
        let (source_tx, source_rx) = mpsc::channel(64);
        for value in 0..32 {
            source_tx.try_send(frame(value)).unwrap();
        }
        let graph = start_media_graph_with_activity_interval(
            source_rx,
            codec("pcmu", 8_000),
            MediaGraphPolicy::default(),
            Duration::from_millis(40),
        )
        .unwrap();
        let mut activity = graph.subscribe_activity();
        tokio::time::timeout(Duration::from_secs(1), activity.changed())
            .await
            .expect("coalesced observation deadline")
            .expect("activity publisher remains live");
        let first = activity
            .borrow_and_update()
            .clone()
            .expect("activity observation");
        assert_eq!(first.source_frames, 32);
        assert!(
            tokio::time::timeout(Duration::from_millis(60), activity.changed())
                .await
                .is_err(),
            "idle ticks do not manufacture activity"
        );

        source_tx.send(frame(33)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), activity.changed())
            .await
            .expect("next observation deadline")
            .expect("activity publisher remains live");
        let second = activity
            .borrow_and_update()
            .clone()
            .expect("next activity observation");
        assert_eq!(second.source_frames, 33);
        assert!(second.observed_at >= first.observed_at);
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn dormant_managed_route_is_silent_until_promoted_and_after_quiesce() {
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(4);
        let route = graph
            .add_dormant_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        route.wait_active().await.unwrap();

        source_tx.send(frame(1)).await.unwrap();
        wait_until(|| graph.latest_snapshot().source_frames >= 1).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(25), target_rx.recv())
                .await
                .is_err(),
            "a prepared route forwarded before promotion"
        );

        route.enable_forwarding();
        source_tx.send(frame(2)).await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), target_rx.recv())
                .await
                .expect("promoted route did not forward")
                .expect("promoted route closed")
                .payload[0],
            2
        );

        route.disable_forwarding();
        source_tx.send(frame(3)).await.unwrap();
        wait_until(|| graph.latest_snapshot().source_frames >= 3).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(25), target_rx.recv())
                .await
                .is_err(),
            "a quiesced route forwarded after cutover"
        );
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn initial_bridge_route_buffers_setup_media_until_commit() {
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(4);
        let route = graph
            .add_buffering_dormant_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        route.wait_active().await.unwrap();

        source_tx.send(frame(1)).await.unwrap();
        wait_until(|| graph.latest_snapshot().source_frames >= 1).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(25), target_rx.recv())
                .await
                .is_err(),
            "an initial route forwarded before its bridge commit"
        );

        route.enable_forwarding();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), target_rx.recv())
                .await
                .expect("setup media was not released after bridge commit")
                .expect("initial route closed")
                .payload[0],
            1
        );
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn quiesce_fences_worker_waiting_for_target_capacity() {
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(1);
        target_tx.send(frame(99)).await.unwrap();
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        route.wait_active().await.unwrap();

        source_tx.send(frame(7)).await.unwrap();
        wait_until(|| {
            graph
                .latest_snapshot()
                .sinks
                .first()
                .is_some_and(|sink| sink.offered_frames >= 1)
        })
        .await;

        // The sink worker has taken the graph frame and is waiting for room in
        // the adapter channel. Quiesce must win before that pending publish.
        route.disable_forwarding();
        assert_eq!(target_rx.recv().await.unwrap().payload[0], 99);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), target_rx.recv())
                .await
                .is_err(),
            "a worker published its reserved frame after quiesce"
        );
        graph.shutdown_and_wait().await.unwrap();
    }

    #[test]
    fn zero_activity_observation_interval_is_rejected() {
        let (_source_tx, source_rx) = mpsc::channel(1);
        assert!(matches!(
            start_media_graph_with_activity_interval(
                source_rx,
                codec("pcmu", 8_000),
                MediaGraphPolicy::default(),
                Duration::ZERO,
            ),
            Err(RvoipError::InvalidState(
                "media graph activity observation interval is invalid"
            ))
        ));
    }

    #[test]
    fn activity_observation_time_does_not_move_backward() {
        let mut last_observed_at = None;
        let mut pending = false;
        let later = Utc::now();
        record_source_activity(&mut last_observed_at, &mut pending, later);
        assert!(pending);
        pending = false;

        record_source_activity(
            &mut last_observed_at,
            &mut pending,
            later - ChronoDuration::seconds(10),
        );
        assert!(pending);
        assert_eq!(last_observed_at, Some(later));
    }

    #[tokio::test]
    async fn buffered_first_frame_waits_for_initial_sink_registration() {
        let (source_tx, source_rx) = mpsc::channel(1);
        source_tx.send(frame(42)).await.unwrap();
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        // Give the actor opportunities to race the already-ready source. The
        // initial-route gate must keep the frame buffered.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let (target_tx, mut target_rx) = mpsc::channel(1);
        graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();

        let received = tokio::time::timeout(Duration::from_secs(1), target_rx.recv())
            .await
            .expect("initial media was not routed")
            .expect("initial sink closed");
        assert_eq!(received.payload[0], 42);
        graph.shutdown_and_wait().await.unwrap();
    }

    /// A lossless graph holds its source instead of dropping: a burst far
    /// larger than every queue reaches a slow consumer complete and in order.
    #[tokio::test]
    async fn lossless_graph_backpressures_a_burst_without_loss_or_reordering() {
        let policy = MediaGraphPolicy {
            sink_queue_frames: 2,
            backpressure_stall_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), policy).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(1);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        wait_for_route_state(&route.status(), MediaGraphRouteState::Active).await;
        let producer = tokio::spawn(async move {
            for index in 0..200u32 {
                source_tx
                    .send(frame_at((index % 251) as u8, index * 160))
                    .await
                    .unwrap();
            }
            // Keep the source open: closing it ends the graph and its routes.
            source_tx
        });
        for index in 0..200u32 {
            if index % 50 == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let received = tokio::time::timeout(Duration::from_secs(2), target_rx.recv())
                .await
                .expect("lossless delivery stalled")
                .expect("lossless sink closed");
            assert_eq!(received.payload[0], (index % 251) as u8);
        }
        let _source = producer.await.unwrap();
        let snapshot = graph.snapshot().await;
        assert_eq!(snapshot.dropped_frames, 0);
        assert_eq!(snapshot.evictions, 0);
        graph.shutdown_and_wait().await.unwrap();
    }

    /// A lossless consumer that stops draining fails its route after the
    /// stall budget instead of silently discarding media.
    #[tokio::test]
    async fn lossless_graph_evicts_a_stalled_sink_after_its_budget() {
        let policy = MediaGraphPolicy {
            sink_queue_frames: 2,
            backpressure_stall_timeout: Some(Duration::from_millis(100)),
            ..Default::default()
        };
        let (source_tx, source_rx) = mpsc::channel(64);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), policy).unwrap();
        let (target_tx, _target_rx) = mpsc::channel(1);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        wait_for_route_state(&route.status(), MediaGraphRouteState::Active).await;
        for value in 0..16 {
            source_tx.send(frame(value)).await.unwrap();
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), route.wait_terminal())
                .await
                .expect("stalled lossless sink was not evicted"),
            MediaGraphRouteTerminalReason::SlowConsumerEvicted
        );
        let snapshot = graph.snapshot().await;
        assert_eq!(snapshot.dropped_frames, 0);
        assert_eq!(snapshot.evictions, 1);
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn pre_sink_buffer_is_bounded_drop_oldest_and_flushes_in_order() {
        let policy = MediaGraphPolicy {
            sink_queue_frames: 4,
            pre_sink_buffer_frames: 3,
            ..Default::default()
        };
        let (source_tx, source_rx) = mpsc::channel(8);
        for value in 0..6 {
            source_tx.send(frame(value)).await.unwrap();
        }
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), policy).unwrap();

        // Establish that all six ready source frames reached the bounded
        // pre-sink buffer before registering the first sink.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if graph.snapshot().await.source_frames == 6 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("source did not drain into the pre-sink buffer");

        let (target_tx, mut target_rx) = mpsc::channel(8);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        wait_for_route_state(&route.status(), MediaGraphRouteState::Active).await;
        for expected in 3..6 {
            assert_eq!(target_rx.recv().await.unwrap().payload[0], expected);
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(20), target_rx.recv())
                .await
                .is_err()
        );
        assert_eq!(graph.snapshot().await.dropped_frames, 3);
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn closed_source_with_buffered_media_converges_and_accounts_for_drops() {
        let (source_tx, source_rx) = mpsc::channel(4);
        for value in 0..3 {
            source_tx.send(frame(value)).await.unwrap();
        }
        drop(source_tx);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();

        assert_eq!(
            graph.wait_closed().await.unwrap(),
            MediaGraphSourceState::Closed
        );
        let snapshot = graph.latest_snapshot();
        assert_eq!(snapshot.source_frames, 3);
        assert_eq!(snapshot.dropped_frames, 3);
        assert_eq!(snapshot.source_state, MediaGraphSourceState::Closed);
    }

    #[tokio::test]
    async fn removing_one_sink_does_not_stop_others() {
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (a_tx, mut a_rx) = mpsc::channel(4);
        let (b_tx, mut b_rx) = mpsc::channel(4);
        let a = graph.add_sink(codec("pcmu", 8_000), a_tx).unwrap();
        graph.add_sink(codec("pcmu", 8_000), b_tx).unwrap();
        graph.snapshot().await;
        graph.remove_sink(a);
        assert_eq!(graph.snapshot().await.sinks.len(), 1);

        source_tx.send(frame(9)).await.unwrap();
        let removed = tokio::time::timeout(Duration::from_millis(50), a_rx.recv()).await;
        assert!(matches!(removed, Ok(None) | Err(_)));
        assert_eq!(b_rx.recv().await.unwrap().payload[0], 9);
        graph.shutdown();
    }

    /// Runs its action once, synchronously, from inside the wake-up.
    struct RunOnWake<F: FnOnce() + Send>(Mutex<Option<F>>);

    impl<F: FnOnce() + Send> std::task::Wake for RunOnWake<F> {
        fn wake(self: Arc<Self>) {
            let action = self.0.lock().unwrap().take();
            if let Some(action) = action {
                action();
            }
        }
    }

    #[tokio::test]
    async fn route_added_while_the_graph_terminates_is_refused_not_left_pending() {
        let (_source_tx, source_rx) = mpsc::channel(8);
        let graph = start_media_graph(source_rx, codec("PCMU", 8_000), MediaGraphPolicy::default())
            .unwrap();
        let (first_tx, _first_rx) = mpsc::channel(8);
        let first = graph
            .add_managed_sink(codec("PCMU", 8_000), first_tx)
            .unwrap();
        first.wait_active().await.unwrap();

        // The actor wakes this waiter while it terminates its routes, after
        // it emptied the route registry: the exact point where a late route
        // used to be accepted although nobody would ever activate it.
        let late = Arc::new(Mutex::new(None));
        let (late_tx, _late_rx) = mpsc::channel(8);
        let waker = {
            let graph = graph.clone();
            let late = Arc::clone(&late);
            std::task::Waker::from(Arc::new(RunOnWake(Mutex::new(Some(move || {
                let added = graph.add_managed_sink(codec("PCMU", 8_000), late_tx);
                *late.lock().unwrap() = Some(added);
            })))))
        };
        let status = first.status();
        let terminal = status.wait_terminal();
        tokio::pin!(terminal);
        assert!(std::future::Future::poll(
            terminal.as_mut(),
            &mut std::task::Context::from_waker(&waker)
        )
        .is_pending());

        graph.shutdown_and_wait().await.unwrap();

        let late = late
            .lock()
            .unwrap()
            .take()
            .expect("late route was attempted");
        assert!(
            matches!(late, Err(RvoipError::InvalidState(GRAPH_CLOSED))),
            "a terminating graph accepted a route that can never become active"
        );
    }

    #[tokio::test]
    async fn acknowledged_removal_reports_route_existence() {
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(1);
        let route = graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();
        graph.snapshot().await;

        assert!(graph.remove_sink_and_wait(route.clone()).await.unwrap());
        assert!(graph.latest_snapshot().sinks.is_empty());
        assert!(!graph.remove_sink_and_wait(route).await.unwrap());
        assert!(target_rx.recv().await.is_none());
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn managed_owner_drop_removes_route_without_status_clone_ownership() {
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, _target_rx) = mpsc::channel(1);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        let status = route.status();
        let observer = status.clone();
        wait_for_route_state(&status, MediaGraphRouteState::Active).await;
        assert_eq!(graph.latest_snapshot().sinks.len(), 1);

        drop(route);
        assert_eq!(
            status.wait_terminal().await,
            MediaGraphRouteTerminalReason::OwnerRemoved
        );
        assert_eq!(
            observer.state(),
            MediaGraphRouteState::Terminal(MediaGraphRouteTerminalReason::OwnerRemoved)
        );
        assert!(graph.latest_snapshot().sinks.is_empty());
        assert!(graph
            .route_statuses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty());
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn managed_owner_drop_converges_when_control_queue_is_saturated() {
        let (source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(1);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        let status = route.status();
        wait_for_route_state(&status, MediaGraphRouteState::Active).await;

        // This test runs on Tokio's current-thread runtime. With no await in
        // this loop, the actor cannot drain commands while every bounded slot
        // is filled with a live snapshot request.
        let mut snapshot_receivers = Vec::with_capacity(CONTROL_QUEUE_CAPACITY);
        for _ in 0..CONTROL_QUEUE_CAPACITY {
            let (reply, receive) = oneshot::channel();
            assert!(graph.commands.try_send(Command::Snapshot(reply)).is_ok());
            snapshot_receivers.push(receive);
        }
        let (overflow, _receive) = oneshot::channel();
        assert!(matches!(
            graph.commands.try_send(Command::Snapshot(overflow)),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        assert_eq!(graph.commands.capacity(), 0);

        // Drop's Remove fast path is necessarily rejected, but cancellation
        // remains visible to the actor. Frame activity must prune the route
        // before routing this next packet.
        drop(route);
        source_tx.try_send(frame(77)).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), status.wait_terminal())
                .await
                .expect("cancelled route did not converge"),
            MediaGraphRouteTerminalReason::OwnerRemoved
        );

        let snapshot = graph.snapshot().await;
        assert!(snapshot.sinks.is_empty());
        assert!(snapshot.codec_groups.is_empty());
        assert_eq!(snapshot.sink_offers, 0);
        assert_eq!(graph.sink_admission.in_use.load(Ordering::Acquire), 0);
        assert!(graph
            .route_statuses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty());
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), target_rx.recv()).await,
            Ok(None)
        ));
        drop(snapshot_receivers);
        graph.shutdown_and_wait().await.unwrap();
    }

    #[test]
    fn default_sink_limit_reserves_direct_fanout_headroom() {
        assert_eq!(
            MediaGraphPolicy::default().max_sinks,
            DEFAULT_MEDIA_GRAPH_MAX_SINKS
        );
        assert_eq!(DEFAULT_MEDIA_GRAPH_MAX_SINKS, 1_024);
    }

    #[tokio::test]
    async fn sink_admission_accepts_the_boundary_rejects_one_more_and_recovers() {
        let policy = MediaGraphPolicy {
            max_sinks: 2,
            ..Default::default()
        };
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), policy).unwrap();
        let (first_tx, _first_rx) = mpsc::channel(1);
        let (second_tx, _second_rx) = mpsc::channel(1);
        let first = graph.add_sink(codec("pcmu", 8_000), first_tx).unwrap();
        graph.add_sink(codec("pcmu", 8_000), second_tx).unwrap();

        let (rejected_tx, _rejected_rx) = mpsc::channel(1);
        assert!(matches!(
            graph.add_sink(codec("pcmu", 8_000), rejected_tx),
            Err(RvoipError::AdmissionRejected(
                "media graph maximum sink count reached"
            ))
        ));
        let at_limit = graph.snapshot().await;
        assert_eq!(at_limit.sinks.len(), 2);
        assert_eq!(at_limit.codec_groups.len(), 1);
        assert_eq!(graph.sink_admission.in_use.load(Ordering::Acquire), 2);
        assert_eq!(
            graph
                .route_statuses
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            2
        );

        assert!(graph.remove_sink_and_wait(first).await.unwrap());
        assert_eq!(graph.sink_admission.in_use.load(Ordering::Acquire), 1);
        let (replacement_tx, _replacement_rx) = mpsc::channel(1);
        graph
            .add_sink(codec("pcmu", 8_000), replacement_tx)
            .unwrap();
        let recovered = graph.snapshot().await;
        assert_eq!(recovered.sinks.len(), 2);
        assert_eq!(recovered.codec_groups.len(), 1);
        assert_eq!(graph.sink_admission.in_use.load(Ordering::Acquire), 2);
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn repeated_managed_add_remove_does_not_retain_status_registry_entries() {
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();

        for iteration in 0..32 {
            let (target_tx, _target_rx) = mpsc::channel(1);
            let route = graph
                .add_managed_sink(codec("pcmu", 8_000), target_tx)
                .unwrap();
            let status = route.status();
            wait_for_route_state(&status, MediaGraphRouteState::Active).await;
            if iteration % 2 == 0 {
                drop(route);
            } else {
                assert!(route.remove().await.unwrap());
            }
            assert_eq!(
                status.wait_terminal().await,
                MediaGraphRouteTerminalReason::OwnerRemoved
            );
            assert!(graph
                .route_statuses
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_empty());
        }
        assert!(graph.latest_snapshot().sinks.is_empty());
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn target_close_reports_terminal_reason_and_late_status_clone() {
        let (source_tx, source_rx) = mpsc::channel(2);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, target_rx) = mpsc::channel(1);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        let status = route.status();
        wait_for_route_state(&status, MediaGraphRouteState::Active).await;
        drop(target_rx);
        source_tx.send(frame(1)).await.unwrap();

        assert_eq!(
            status.wait_terminal().await,
            MediaGraphRouteTerminalReason::TargetClosed
        );
        let late = status.clone();
        assert_eq!(
            late.state(),
            MediaGraphRouteState::Terminal(MediaGraphRouteTerminalReason::TargetClosed)
        );
        assert!(graph.latest_snapshot().sinks.is_empty());
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn full_queue_drops_oldest_frame() {
        let queue = SinkQueue::new(2);
        assert_eq!(queue.offer(frame(1)), OfferResult::Enqueued);
        assert_eq!(queue.offer(frame(2)), OfferResult::Enqueued);
        assert_eq!(queue.offer(frame(3)), OfferResult::DroppedOldest);
        assert_eq!(queue.depth(), 2);
        assert_eq!(queue.receive().await.unwrap().payload[0], 2);
        assert_eq!(queue.depth(), 1);
        assert_eq!(queue.receive().await.unwrap().payload[0], 3);
        queue.close();
        assert!(queue.receive().await.is_none());
    }

    #[tokio::test]
    async fn eviction_is_strictly_greater_than_twenty_five_percent_over_ten_seconds() {
        let policy = MediaGraphPolicy {
            max_sinks: DEFAULT_MEDIA_GRAPH_MAX_SINKS,
            sink_queue_frames: 1,
            pre_sink_buffer_frames: 10,
            eviction_window: Duration::from_secs(10),
            eviction_drop_ratio: 0.25,
            minimum_eviction_samples: 4,
            // This test covers the steady-state predicate, so arm immediately.
            eviction_warmup: Duration::ZERO,
            backpressure_stall_timeout: None,
        };
        let (target, _receiver) = mpsc::channel::<MediaFrame>(1);
        let task = tokio::spawn(async move { drop(target) });
        let target_codec = codec("pcmu", 8_000);
        let mut sink = SinkRuntime {
            group_key: CodecGroupKey::new(&target_codec, 0),
            target_codec,
            target_pt: 0,
            owner_liveness: Arc::new(RouteOwnerLiveness::default()),
            forwarding: Arc::new(RouteForwardingGate::new(true, false)),
            _admission: Arc::new(SinkAdmissionState::new(1)).try_acquire().unwrap(),
            clock: RtpClockTranslator::new(8_000, 8_000),
            queue: Arc::new(SinkQueue::new(1)),
            task: task.abort_handle(),
            warmup_since: None,
            observation_since: None,
            history: VecDeque::new(),
            rolling_drops: 0,
            delivery: Arc::new(RouteDelivery::default()),
            drain_on_close: false,
            offered_frames: 0,
            dropped_frames: 0,
        };
        let start = Instant::now();
        assert!(!sink.record_offer(start, true, &policy));
        assert!(!sink.record_offer(start + Duration::from_secs(1), false, &policy));
        assert!(!sink.record_offer(start + Duration::from_secs(2), false, &policy));
        // Exactly 25% is retained, not evicted.
        assert!(!sink.record_offer(start + Duration::from_secs(3), false, &policy));
        assert_eq!(sink.rolling_drop_counts(), (4, 1));
        // The sample at exactly the ten-second boundary remains in the window.
        assert!(!sink.record_offer(start + Duration::from_secs(10), false, &policy));
        // One nanosecond later the original drop is pruned, so the new drop is
        // only one of the five current samples.
        assert!(!sink.record_offer(
            start + Duration::from_secs(10) + Duration::from_nanos(1),
            true,
            &policy,
        ));
        assert_eq!(sink.rolling_drop_counts(), (5, 1));
        // Two of six current samples is 33%, which is strictly over policy.
        assert!(sink.record_offer(
            start + Duration::from_secs(10) + Duration::from_nanos(2),
            true,
            &policy,
        ));
        assert_eq!(sink.rolling_drop_counts(), (6, 2));
    }

    /// Build a `SinkRuntime` for the deterministic `record_offer` tests. Time
    /// is supplied by the caller, so these exercise the policy without sleeping.
    fn eviction_test_sink(policy_queue_frames: usize, installed_at: Instant) -> SinkRuntime {
        let (target, _receiver) = mpsc::channel::<MediaFrame>(1);
        let task = tokio::spawn(async move { drop(target) });
        let target_codec = codec("pcmu", 8_000);
        SinkRuntime {
            group_key: CodecGroupKey::new(&target_codec, 0),
            target_codec,
            target_pt: 0,
            owner_liveness: Arc::new(RouteOwnerLiveness::default()),
            forwarding: Arc::new(RouteForwardingGate::new(true, false)),
            _admission: Arc::new(SinkAdmissionState::new(1)).try_acquire().unwrap(),
            clock: RtpClockTranslator::new(8_000, 8_000),
            queue: Arc::new(SinkQueue::new(policy_queue_frames)),
            task: task.abort_handle(),
            warmup_since: Some(installed_at),
            observation_since: None,
            history: VecDeque::new(),
            rolling_drops: 0,
            delivery: Arc::new(RouteDelivery::default()),
            drain_on_close: false,
            offered_frames: 0,
            dropped_frames: 0,
        }
    }

    fn warmup_policy() -> MediaGraphPolicy {
        MediaGraphPolicy {
            eviction_window: Duration::from_secs(10),
            eviction_drop_ratio: 0.25,
            minimum_eviction_samples: 50,
            eviction_warmup: Duration::from_secs(3),
            ..MediaGraphPolicy::default()
        }
    }

    /// A bridged SIP leg does not drain at line rate until its RTP pacing is
    /// running. Against a bursty source that produced 36 drops in the first 50
    /// offers on a live call — a 72% ratio — which evicted the bridge's only
    /// route one second in and blackholed the remaining 19 seconds.
    #[tokio::test]
    async fn establishment_backpressure_does_not_evict() {
        let policy = warmup_policy();
        let start = Instant::now();
        let mut sink = eviction_test_sink(1, start);

        // The exact shape measured on a failing call: 50 offers inside the
        // first second, 36 of them dropped.
        for index in 0..50u32 {
            let at = start + Duration::from_millis(u64::from(index) * 20);
            let dropped = index % 50 < 36;
            assert!(
                !sink.record_offer(at, dropped, &policy),
                "offer {index} evicted a healthy sink during establishment"
            );
        }

        // The drops stay visible even though they did not arm eviction.
        assert_eq!(sink.dropped_frames, 36);
        assert_eq!(sink.offered_frames, 50);
        assert_eq!(
            sink.rolling_drop_counts(),
            (0, 0),
            "warm-up drops must stay out of the eviction window"
        );
    }

    /// The subtle half: warm-up drops must not be *retained* and then evict the
    /// instant the warm-up expires. `eviction_window` is ten seconds, so
    /// merely deferring the verdict would still kill the call at t+3s.
    #[tokio::test]
    async fn warmup_drops_do_not_evict_once_the_warmup_expires() {
        let policy = warmup_policy();
        let start = Instant::now();
        let mut sink = eviction_test_sink(1, start);

        for index in 0..50u32 {
            let at = start + Duration::from_millis(u64::from(index) * 20);
            sink.record_offer(at, index % 50 < 36, &policy);
        }

        // Healthy delivery once the consumer is up.
        let after = start + Duration::from_secs(4);
        for index in 0..100u32 {
            let at = after + Duration::from_millis(u64::from(index) * 20);
            assert!(
                !sink.record_offer(at, false, &policy),
                "a healthy sink was evicted by drops from its warm-up"
            );
        }
    }

    /// A renegotiated consumer restarts its pacing, so it must get a fresh
    /// establishment window. A one-shot warm-up would leave a re-INVITE or a
    /// hold/resume exposed to exactly the bug the warm-up exists to prevent.
    #[tokio::test]
    async fn renegotiation_rearms_the_establishment_warmup() {
        let policy = warmup_policy();
        let start = Instant::now();
        let mut sink = eviction_test_sink(1, start);

        // Steady state reached, then a rough patch that has armed the window.
        let after = start + Duration::from_secs(4);
        for index in 0..40u32 {
            sink.record_offer(
                after + Duration::from_millis(u64::from(index) * 20),
                true,
                &policy,
            );
        }
        assert!(
            sink.rolling_drop_counts().0 > 0,
            "window should be populated"
        );

        // Renegotiation: same reset update_sink_group performs.
        sink.warmup_since = None;
        sink.history.clear();
        sink.rolling_drops = 0;

        // A freshly restarted consumer drops heavily again and must survive it.
        let renegotiated = after + Duration::from_secs(10);
        for index in 0..50u32 {
            let at = renegotiated + Duration::from_millis(u64::from(index) * 20);
            assert!(
                !sink.record_offer(at, index % 50 < 36, &policy),
                "offer {index} evicted a consumer that had just renegotiated"
            );
        }
    }

    /// The heuristic must still do its job: a consumer that is slow *after*
    /// establishment is a real problem and is still shed, once a full
    /// `eviction_window` of steady state shows the pressure is chronic.
    #[tokio::test]
    async fn a_sink_that_is_slow_after_warmup_is_still_evicted() {
        let policy = warmup_policy();
        let start = Instant::now();
        let mut sink = eviction_test_sink(1, start);

        let after = start + Duration::from_secs(4);
        let mut evicted = false;
        for index in 0..600u32 {
            let at = after + Duration::from_millis(u64::from(index) * 20);
            // Half the offers dropped: far above the 25% policy.
            if sink.record_offer(at, index % 2 == 0, &policy) {
                assert!(
                    at.saturating_duration_since(after) >= policy.eviction_window,
                    "evicted after only {:?} of steady state",
                    at.saturating_duration_since(after)
                );
                evicted = true;
                break;
            }
        }
        assert!(
            evicted,
            "a chronically slow consumer must still be evicted after warm-up"
        );
    }

    /// A consumer that is still catching up when the warm-up expires drops a
    /// burst, then drains at line rate. With 20 ms frames the 50-sample
    /// minimum fills in one second, so a sample count alone scored that one
    /// burst as chronic pressure and evicted the route the moment the warm-up
    /// ended.
    #[tokio::test]
    async fn a_catch_up_burst_right_after_warmup_does_not_evict() {
        let policy = warmup_policy();
        let start = Instant::now();
        let mut sink = eviction_test_sink(1, start);

        let after = start + Duration::from_secs(4);
        for index in 0..50u32 {
            let at = after + Duration::from_millis(u64::from(index) * 20);
            assert!(
                !sink.record_offer(at, index < 36, &policy),
                "offer {index} evicted a consumer one burst into steady state"
            );
        }
        let recovered = after + Duration::from_secs(1);
        for index in 0..600u32 {
            let at = recovered + Duration::from_millis(u64::from(index) * 20);
            assert!(
                !sink.record_offer(at, false, &policy),
                "offer {index} evicted a consumer that recovered from its burst"
            );
        }
    }

    /// A route that falls quiet long enough for its whole window to expire
    /// (a held or muted source) starts a fresh observation when media resumes;
    /// it does not inherit the age of the steady state before the gap.
    #[tokio::test]
    async fn a_burst_after_a_quiet_gap_restarts_the_steady_state_observation() {
        let policy = warmup_policy();
        let start = Instant::now();
        let mut sink = eviction_test_sink(1, start);

        let after = start + Duration::from_secs(4);
        for index in 0..600u32 {
            let at = after + Duration::from_millis(u64::from(index) * 20);
            assert!(!sink.record_offer(at, false, &policy));
        }
        // Longer than `eviction_window` without an offer.
        let resumed = after + Duration::from_secs(12) + policy.eviction_window * 2;
        for index in 0..50u32 {
            let at = resumed + Duration::from_millis(u64::from(index) * 20);
            assert!(
                !sink.record_offer(at, index < 36, &policy),
                "offer {index} evicted a resumed route on its first burst"
            );
        }
    }

    /// Renegotiation clears the window and re-arms the warm-up, so the
    /// renegotiated media must also earn a fresh steady-state observation.
    #[tokio::test]
    async fn renegotiation_restarts_the_steady_state_observation() {
        let policy = warmup_policy();
        let start = Instant::now();
        let mut sink = eviction_test_sink(1, start);
        for index in 0..750u64 {
            let at = start + Duration::from_millis(index * 20);
            assert!(!sink.record_offer(at, false, &policy));
        }

        // Renegotiation: same reset update_sink_group performs.
        sink.warmup_since = None;
        sink.history.clear();
        sink.rolling_drops = 0;

        let resumed = start + Duration::from_secs(16);
        for index in 0..175u64 {
            let at = resumed + Duration::from_millis(index * 20);
            assert!(!sink.record_offer(at, false, &policy));
        }
        // Half a second past the new warm-up: 25 drops in 75 window samples.
        let burst = resumed + Duration::from_millis(3_500);
        for index in 0..50u32 {
            assert!(
                !sink.record_offer(burst, index >= 25, &policy),
                "renegotiated media inherited the old route's steady-state age"
            );
        }
    }

    /// `Duration::ZERO` preserves the original arm-immediately behaviour for
    /// callers that want it.
    #[tokio::test]
    async fn zero_warmup_arms_eviction_immediately() {
        let policy = MediaGraphPolicy {
            minimum_eviction_samples: 4,
            eviction_warmup: Duration::ZERO,
            ..MediaGraphPolicy::default()
        };
        let start = Instant::now();
        let mut sink = eviction_test_sink(1, start);
        assert!(!sink.record_offer(start, true, &policy));
        assert!(!sink.record_offer(start + Duration::from_millis(20), true, &policy));
        assert!(!sink.record_offer(start + Duration::from_millis(40), true, &policy));
        assert!(
            sink.record_offer(start + Duration::from_millis(60), true, &policy),
            "with no warm-up the fourth all-dropped offer must evict"
        );
    }

    /// Barge-in: queued playout audio is stale the instant the far party
    /// starts speaking. Without a flush, the jitter-buffer depth becomes the
    /// barge-in latency floor — the agent keeps talking over the interruption
    /// for a full buffer's worth of time.
    #[tokio::test]
    async fn flush_discards_queued_playout_for_barge_in() {
        let policy = MediaGraphPolicy {
            sink_queue_frames: 50,
            ..MediaGraphPolicy::default()
        };
        let (source_tx, source_rx) = mpsc::channel(64);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), policy).unwrap();
        // A consumer that is not reading, so frames accumulate in the queue.
        let (target_tx, _target_rx) = mpsc::channel(1);
        graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();
        graph.snapshot().await;

        for value in 0..20 {
            source_tx.send(frame(value)).await.unwrap();
        }
        wait_until(|| graph.latest_snapshot().sink_offers >= 20).await;

        let dropped = graph.flush_sinks_and_wait().await.expect("flush");
        assert!(
            dropped > 0,
            "flush must discard queued audio, dropped {dropped}"
        );

        // Flushing must not remove the route: the call continues, and fresh
        // audio still flows after the interruption.
        let snapshot = graph.snapshot().await;
        assert_eq!(snapshot.sinks.len(), 1, "flush must not evict the route");

        let before = graph.latest_snapshot().sink_offers;
        source_tx.send(frame(99)).await.unwrap();
        wait_until(|| graph.latest_snapshot().sink_offers > before).await;

        graph.shutdown();
    }

    /// A graph whose routes have all gone away still consumes its source. That
    /// discard is deliberate, but it must be countable: without this, a
    /// blackholed media path is indistinguishable from a source that stopped.
    #[tokio::test]
    async fn frames_discarded_with_no_sinks_are_counted() {
        let (source_tx, source_rx) = mpsc::channel(64);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), MediaGraphPolicy::default())
            .unwrap();
        let (target_tx, target_rx) = mpsc::channel(64);
        let route = graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();
        graph.snapshot().await;

        source_tx.send(frame(1)).await.unwrap();
        wait_until(|| graph.latest_snapshot().sink_offers >= 1).await;

        // Drop the only route, then keep the source running.
        drop(target_rx);
        assert!(graph.remove_sink_and_wait(route).await.unwrap());
        wait_until(|| graph.latest_snapshot().sinks.is_empty()).await;

        for value in 0..10 {
            source_tx.send(frame(value)).await.unwrap();
        }
        wait_until(|| graph.latest_snapshot().sinkless_frames >= 10).await;

        let snapshot = graph.snapshot().await;
        assert!(snapshot.sinks.is_empty());
        assert!(
            snapshot.sinkless_frames >= 10,
            "discarded frames must be counted, got {}",
            snapshot.sinkless_frames
        );
        assert!(
            snapshot.source_frames >= snapshot.sinkless_frames,
            "sinkless frames are a subset of source frames"
        );
        graph.shutdown();
    }

    #[tokio::test]
    async fn slow_sink_is_evicted_and_reported() {
        let policy = MediaGraphPolicy {
            max_sinks: DEFAULT_MEDIA_GRAPH_MAX_SINKS,
            sink_queue_frames: 1,
            pre_sink_buffer_frames: 10,
            eviction_window: Duration::from_secs(10),
            eviction_drop_ratio: 0.25,
            minimum_eviction_samples: 4,
            // This test covers the steady-state predicate, so arm immediately.
            eviction_warmup: Duration::ZERO,
            backpressure_stall_timeout: None,
        };
        let (source_tx, source_rx) = mpsc::channel(64);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), policy).unwrap();
        let (target_tx, _target_rx) = mpsc::channel(1);
        let route = graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();
        graph.snapshot().await;
        for value in 0..32 {
            source_tx.send(frame(value)).await.unwrap();
        }
        wait_until(|| graph.latest_snapshot().evictions == 1).await;
        let snapshot = graph.snapshot().await;
        assert!(snapshot.sinks.is_empty());
        assert!(snapshot.dropped_frames > 0);
        assert_eq!(snapshot.recent_evictions[0].route_id, route);
        assert_eq!(
            snapshot.recent_evictions[0].reason,
            MediaGraphEvictionReason::SlowConsumer
        );
        graph.shutdown();
    }

    #[tokio::test]
    async fn managed_slow_sink_reports_eviction_terminal_reason() {
        let policy = MediaGraphPolicy {
            max_sinks: DEFAULT_MEDIA_GRAPH_MAX_SINKS,
            sink_queue_frames: 1,
            pre_sink_buffer_frames: 10,
            eviction_window: Duration::from_secs(10),
            eviction_drop_ratio: 0.25,
            minimum_eviction_samples: 4,
            // This test covers the steady-state predicate, so arm immediately.
            eviction_warmup: Duration::ZERO,
            backpressure_stall_timeout: None,
        };
        let (source_tx, source_rx) = mpsc::channel(64);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), policy).unwrap();
        let (target_tx, _target_rx) = mpsc::channel(1);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        let status = route.status();
        wait_for_route_state(&status, MediaGraphRouteState::Active).await;
        for value in 0..32 {
            source_tx.send(frame(value)).await.unwrap();
        }

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), status.wait_terminal())
                .await
                .expect("slow sink was not evicted"),
            MediaGraphRouteTerminalReason::SlowConsumerEvicted
        );
        assert!(graph.latest_snapshot().sinks.is_empty());
        graph.shutdown_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn transcodes_once_per_codec_group_and_preserves_timestamps() {
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (a_tx, mut a_rx) = mpsc::channel(4);
        let (b_tx, mut b_rx) = mpsc::channel(4);
        graph.add_sink(codec("pcma", 8_000), a_tx).unwrap();
        graph.add_sink(codec("pcma", 8_000), b_tx).unwrap();
        graph.snapshot().await;

        source_tx.send(frame_at(0x7f, 42_424)).await.unwrap();
        let a = a_rx.recv().await.unwrap();
        let b = b_rx.recv().await.unwrap();
        assert_eq!(a.timestamp_rtp, 42_424);
        assert_eq!(b.timestamp_rtp, 42_424);
        assert_eq!(a.stream_id, b.stream_id);
        assert_eq!(a.payload, b.payload);
        let snapshot = graph.snapshot().await;
        assert_eq!(snapshot.transcode_operations, 1);
        assert_eq!(snapshot.codec_groups[0].transcode_operations, 1);
        assert_eq!(snapshot.codec_groups[0].sink_routes.len(), 2);
        graph.shutdown();
    }

    #[tokio::test]
    async fn frame_order_and_rtp_timestamp_continuity_are_preserved() {
        let (source_tx, source_rx) = mpsc::channel(8);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(8);
        graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();
        graph.snapshot().await;

        let timestamps = [u32::MAX - 159, 0, 160, 320];
        for (value, timestamp) in timestamps.into_iter().enumerate() {
            source_tx
                .send(frame_at(value as u8, timestamp))
                .await
                .unwrap();
        }
        for (value, timestamp) in timestamps.into_iter().enumerate() {
            let received = target_rx.recv().await.unwrap();
            assert_eq!(received.payload[0], value as u8);
            assert_eq!(received.timestamp_rtp, timestamp);
        }
        graph.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_add_remove_leaves_no_routes_or_groups() {
        let (_source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let mut tasks = Vec::new();
        for _ in 0..64 {
            let graph = graph.clone();
            tasks.push(tokio::spawn(async move {
                let (target, _receiver) = mpsc::channel(1);
                let route = graph.add_sink(codec("pcmu", 8_000), target).unwrap();
                assert!(graph.remove_sink(route));
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        let snapshot = graph.snapshot().await;
        assert!(snapshot.sinks.is_empty());
        assert!(snapshot.codec_groups.is_empty());
        graph.shutdown();
    }

    #[tokio::test]
    async fn recording_drain_preserves_queued_frames_on_stop_and_source_close() {
        for source_close in [false, true] {
            let (source, input) = mpsc::channel(1);
            let graph = start_media_graph(input, codec("pcmu", 8_000), Default::default()).unwrap();
            let (target, mut output) = mpsc::channel(1);
            let route = graph
                .add_recording_sink(codec("pcmu", 8_000), target)
                .unwrap();
            route.wait_active().await.unwrap();
            let status = route.status();
            for n in 0..20 {
                source.send(frame_at(0xff, n * 160)).await.unwrap();
                while graph.snapshot().await.source_frames < u64::from(n + 1) {
                    tokio::task::yield_now().await;
                }
            }
            assert!(graph.snapshot().await.sinks[0].queue_depth > 0);
            let consume = async {
                let mut received = 0;
                while output.recv().await.is_some() {
                    received += 1;
                }
                received
            };
            let received = if source_close {
                drop(source);
                let (closed, received) = tokio::join!(graph.wait_closed(), consume);
                closed.unwrap();
                drop(route);
                received
            } else {
                let (drained, received) = tokio::join!(route.drain(), consume);
                assert!(drained.unwrap());
                graph.shutdown_and_wait().await.unwrap();
                received
            };
            assert_eq!(received, 20);
            let receipt = status.delivery_snapshot();
            assert!(receipt.settled);
            assert_eq!(receipt.offered_frames, 20);
            assert_eq!(receipt.delivered_frames, 20);
        }
    }

    #[tokio::test]
    async fn recording_drain_times_out_without_claiming_complete_delivery() {
        let (source, input) = mpsc::channel(1);
        let graph = start_media_graph(input, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target, _output) = mpsc::channel(1);
        let route = graph
            .add_recording_sink(codec("pcmu", 8_000), target)
            .unwrap();
        route.wait_active().await.unwrap();
        let status = route.status();
        for n in 0..5 {
            source.send(frame_at(0xff, n * 160)).await.unwrap();
            while graph.snapshot().await.source_frames < u64::from(n + 1) {
                tokio::task::yield_now().await;
            }
        }
        assert!(!tokio::time::timeout(Duration::from_secs(4), route.drain())
            .await
            .unwrap()
            .unwrap());
        graph.shutdown_and_wait().await.unwrap();
        let receipt = status.delivery_snapshot();
        assert!(receipt.settled);
        assert!(receipt.delivered_frames < receipt.offered_frames);
    }

    #[tokio::test]
    async fn source_close_closes_sinks_and_retains_final_snapshot() {
        let (source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(1);
        graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();
        graph.snapshot().await;
        drop(source_tx);

        wait_until(|| graph.abort_handle().is_finished()).await;
        assert!(target_rx.recv().await.is_none());
        let snapshot = graph.snapshot().await;
        assert_eq!(snapshot.source_state, MediaGraphSourceState::Closed);
        assert!(snapshot.sinks.is_empty());
        assert!(snapshot.codec_groups.is_empty());
    }

    #[tokio::test]
    async fn empty_source_close_is_observed_before_first_sink() {
        let (source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        drop(source_tx);
        assert_eq!(
            graph.wait_closed().await.unwrap(),
            MediaGraphSourceState::Closed
        );
        assert!(graph.abort_handle().is_finished());
    }

    #[tokio::test]
    async fn shutdown_and_abort_cleanup_all_sink_tasks() {
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(1);
        graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();
        graph.snapshot().await;
        assert_eq!(
            graph.shutdown_and_wait().await.unwrap(),
            MediaGraphSourceState::Shutdown
        );
        assert!(graph.abort_handle().is_finished());
        assert!(target_rx.recv().await.is_none());
        assert_eq!(
            graph.snapshot().await.source_state,
            MediaGraphSourceState::Shutdown
        );

        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(1);
        graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();
        graph.snapshot().await;
        graph.abort_handle().abort();
        assert_eq!(
            graph.wait_closed().await.unwrap(),
            MediaGraphSourceState::Aborted
        );
        assert!(graph.abort_handle().is_finished());
        assert!(target_rx.recv().await.is_none());
        let snapshot = graph.snapshot().await;
        assert_eq!(snapshot.source_state, MediaGraphSourceState::Aborted);
        assert!(snapshot.sinks.is_empty());
        assert!(snapshot.codec_groups.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn graceful_shutdown_timeout_force_aborts_and_owns_actor_completion() {
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(1);
        graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();

        let error = graph
            .shutdown_and_wait_with_timeout(Duration::ZERO)
            .await
            .expect_err("zero graceful deadline must force the abort fallback");
        assert!(matches!(
            error,
            RvoipError::InvalidState("media graph shutdown timed out; actor was aborted")
        ));
        assert!(graph.abort_handle().is_finished());
        assert!(target_rx.recv().await.is_none());
        assert_eq!(
            graph.latest_snapshot().source_state,
            MediaGraphSourceState::Aborted
        );
    }

    #[tokio::test]
    async fn managed_routes_report_shutdown_source_close_and_abort() {
        // Graceful graph shutdown.
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, _target_rx) = mpsc::channel(1);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        let status = route.status();
        wait_for_route_state(&status, MediaGraphRouteState::Active).await;
        assert_eq!(
            graph.shutdown_and_wait().await.unwrap(),
            MediaGraphSourceState::Shutdown
        );
        assert_eq!(
            status.wait_terminal().await,
            MediaGraphRouteTerminalReason::GraphShutdown
        );

        // Natural source closure.
        let (source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, _target_rx) = mpsc::channel(1);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        let status = route.status();
        wait_for_route_state(&status, MediaGraphRouteState::Active).await;
        drop(source_tx);
        assert_eq!(
            status.wait_terminal().await,
            MediaGraphRouteTerminalReason::SourceClosed
        );
        assert_eq!(
            graph.wait_closed().await.unwrap(),
            MediaGraphSourceState::Closed
        );

        // Forced actor abort, including a status clone subscribing after the
        // terminal update has already been retained.
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, _target_rx) = mpsc::channel(1);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        let status = route.status();
        wait_for_route_state(&status, MediaGraphRouteState::Active).await;
        graph.abort_handle().abort();
        assert_eq!(
            status.wait_terminal().await,
            MediaGraphRouteTerminalReason::GraphAborted
        );
        let late = status.clone();
        assert_eq!(
            late.state(),
            MediaGraphRouteState::Terminal(MediaGraphRouteTerminalReason::GraphAborted)
        );
        assert_eq!(
            graph.wait_closed().await.unwrap(),
            MediaGraphSourceState::Aborted
        );
    }

    #[tokio::test]
    async fn cloned_handles_observe_the_same_terminal_convergence() {
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let waiter_a = graph.clone();
        let waiter_b = graph.clone();
        let a = tokio::spawn(async move { waiter_a.wait_closed().await.unwrap() });
        let b = tokio::spawn(async move { waiter_b.wait_closed().await.unwrap() });

        assert_eq!(
            graph.shutdown_and_wait().await.unwrap(),
            MediaGraphSourceState::Shutdown
        );
        assert_eq!(a.await.unwrap(), MediaGraphSourceState::Shutdown);
        assert_eq!(b.await.unwrap(), MediaGraphSourceState::Shutdown);
    }

    #[cfg(feature = "opus")]
    #[tokio::test]
    async fn source_and_sink_codec_updates_are_independent() {
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, _target_rx) = mpsc::channel(1);
        let route = graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();
        graph.snapshot().await;

        graph
            .update_source_codec(codec("pcma", 8_000))
            .await
            .unwrap();
        // Update acknowledgement is also a retained-snapshot barrier.
        let snapshot = graph.latest_snapshot();
        assert_eq!(snapshot.source_payload_type, 8);
        assert_eq!(snapshot.sinks[0].target_payload_type, 0);
        assert!(snapshot.codec_groups[0].transcoding);

        graph
            .update_sink_codec(route.clone(), codec("opus", 48_000))
            .await
            .unwrap();
        let snapshot = graph.latest_snapshot();
        assert_eq!(snapshot.source_payload_type, 8);
        assert_eq!(snapshot.sinks[0].target_payload_type, 111);
        assert_eq!(snapshot.codec_groups[0].target_payload_type, 111);

        graph.update_route(route, 0, 8).await.unwrap();
        let snapshot = graph.latest_snapshot();
        assert_eq!(snapshot.source_payload_type, 0);
        assert_eq!(snapshot.sinks[0].target_payload_type, 8);
        graph.shutdown();
    }

    /// A frame that arrives late (its RTP timestamp behind the previous one)
    /// must translate to a late target timestamp. Read as an unsigned delta it
    /// was almost a whole source-clock wrap ahead, which pushed the frame and,
    /// through the carried target clock, every later frame on the route about
    /// 2^32 / 3 samples into the future for a 48 kHz -> 16 kHz route.
    #[test]
    fn rtp_clock_translation_keeps_a_late_frame_late() {
        let mut clock = RtpClockTranslator::new(48_000, 16_000);
        let first = clock.translate(100_000);
        let second = clock.translate(100_960);
        let late = clock.translate(100_000);
        let next = clock.translate(101_920);
        assert_eq!(second.wrapping_sub(first), 320);
        assert_eq!(late, first);
        assert_eq!(next.wrapping_sub(first), 640);
    }

    /// A one-sample step back across zero and forward again must return to
    /// the same target timestamp, including when the rates do not divide
    /// evenly and a fractional remainder is carried.
    #[test]
    fn rtp_clock_translation_reverses_fractional_offsets_across_zero() {
        for (source_rate, target_rate) in [
            (48_000, 16_000),
            (48_000, 8_000),
            (8_000, 48_000),
            (44_100, 16_000),
        ] {
            let mut clock = RtpClockTranslator::new(source_rate, target_rate);
            assert_eq!(clock.translate(0), 0);
            let late = clock.translate(u32::MAX);
            // One source sample back is floor(-target / source) target samples.
            let expected_backstep = i64::from(target_rate).div_euclid(i64::from(source_rate))
                + i64::from(target_rate % source_rate != 0);
            assert_eq!(late, 0u32.wrapping_sub(expected_backstep as u32));
            assert_eq!(clock.translate(0), 0);
            assert_eq!(clock.translate(source_rate / 100), target_rate / 100);
            assert_eq!(clock.translate(0), 0);
            assert_eq!(clock.translate(source_rate), target_rate);
        }
    }

    #[test]
    fn rtp_clock_translation_is_wrap_safe_in_both_directions() {
        let mut upsample = RtpClockTranslator::new(8_000, 48_000);
        let first = u32::MAX - 159;
        let upsampled = [
            upsample.translate(first),
            upsample.translate(0),
            upsample.translate(160),
        ];
        assert_eq!(upsampled[0], first);
        assert_eq!(upsampled[1].wrapping_sub(upsampled[0]), 960);
        assert_eq!(upsampled[2].wrapping_sub(upsampled[1]), 960);

        let mut downsample = RtpClockTranslator::new(48_000, 8_000);
        let first = u32::MAX - 959;
        let downsampled = [
            downsample.translate(first),
            downsample.translate(0),
            downsample.translate(960),
        ];
        assert_eq!(downsampled[0], first);
        assert_eq!(downsampled[1].wrapping_sub(downsampled[0]), 160);
        assert_eq!(downsampled[2].wrapping_sub(downsampled[1]), 160);
    }

    #[cfg(feature = "opus")]
    #[tokio::test]
    async fn each_codec_group_uses_its_own_rtp_clock() {
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (pcmu_tx, mut pcmu_rx) = mpsc::channel(4);
        let (opus_tx, mut opus_rx) = mpsc::channel(4);
        graph.add_sink(codec("pcmu", 8_000), pcmu_tx).unwrap();
        graph.add_sink(codec("opus", 48_000), opus_tx).unwrap();
        graph.snapshot().await;

        source_tx.send(frame_at(0xff, 10_000)).await.unwrap();
        source_tx.send(frame_at(0xff, 10_160)).await.unwrap();
        let pcmu_first = pcmu_rx.recv().await.unwrap();
        let pcmu_second = pcmu_rx.recv().await.unwrap();
        let opus_first = opus_rx.recv().await.unwrap();
        let opus_second = opus_rx.recv().await.unwrap();
        assert_eq!(
            pcmu_second
                .timestamp_rtp
                .wrapping_sub(pcmu_first.timestamp_rtp),
            160
        );
        assert_eq!(
            opus_second
                .timestamp_rtp
                .wrapping_sub(opus_first.timestamp_rtp),
            960
        );
        graph.shutdown();
    }

    #[cfg(feature = "opus")]
    #[tokio::test]
    async fn sink_rekey_preserves_timestamp_epoch_across_8k_and_48k_targets() {
        let (source_tx, source_rx) = mpsc::channel(8);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(8);
        let route = graph.add_sink(codec("opus", 48_000), target_tx).unwrap();
        graph.snapshot().await;

        source_tx.send(frame_at(0x7f, 10_000)).await.unwrap();
        source_tx.send(frame_at(0x7f, 10_160)).await.unwrap();
        let first = target_rx.recv().await.unwrap();
        let second = target_rx.recv().await.unwrap();
        assert_eq!(second.timestamp_rtp.wrapping_sub(first.timestamp_rtp), 960);

        let mut rekeyed_opus = codec("opus", 48_000);
        rekeyed_opus.fmtp = Some("minptime=20;useinbandfec=1".into());
        graph
            .update_sink_codec(route.clone(), rekeyed_opus)
            .await
            .unwrap();
        source_tx.send(frame_at(0x7f, 10_320)).await.unwrap();
        let after_fmtp_rekey = target_rx.recv().await.unwrap();
        assert_eq!(
            after_fmtp_rekey
                .timestamp_rtp
                .wrapping_sub(second.timestamp_rtp),
            960
        );

        graph
            .update_sink_codec(route, codec("pcmu", 8_000))
            .await
            .unwrap();
        source_tx.send(frame_at(0x7f, 10_480)).await.unwrap();
        let after_48k_to_8k = target_rx.recv().await.unwrap();
        assert_eq!(
            after_48k_to_8k
                .timestamp_rtp
                .wrapping_sub(after_fmtp_rekey.timestamp_rtp),
            160
        );
        graph.shutdown_and_wait().await.unwrap();
    }

    #[cfg(feature = "opus")]
    #[tokio::test]
    async fn source_reconfiguration_preserves_target_clock_across_8k_48k_8k() {
        let (source_tx, source_rx) = mpsc::channel(8);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(8);
        graph.add_sink(codec("opus", 48_000), target_tx).unwrap();
        graph.snapshot().await;

        source_tx.send(frame_at(0x7f, 10_000)).await.unwrap();
        source_tx.send(frame_at(0x7f, 10_160)).await.unwrap();
        let first = target_rx.recv().await.unwrap();
        let second = target_rx.recv().await.unwrap();
        assert_eq!(second.timestamp_rtp.wrapping_sub(first.timestamp_rtp), 960);

        graph
            .update_source_codec(codec("opus", 48_000))
            .await
            .unwrap();
        source_tx
            .send(frame_at_pt(0x11, 11_120, 111))
            .await
            .unwrap();
        let after_8k_to_48k = target_rx.recv().await.unwrap();
        assert_eq!(
            after_8k_to_48k
                .timestamp_rtp
                .wrapping_sub(second.timestamp_rtp),
            960
        );

        graph
            .update_source_codec(codec("pcmu", 8_000))
            .await
            .unwrap();
        source_tx.send(frame_at(0x7f, 11_280)).await.unwrap();
        let after_48k_to_8k = target_rx.recv().await.unwrap();
        assert_eq!(
            after_48k_to_8k
                .timestamp_rtp
                .wrapping_sub(after_8k_to_48k.timestamp_rtp),
            960
        );
        graph.shutdown_and_wait().await.unwrap();
    }

    #[cfg(feature = "opus")]
    #[tokio::test]
    async fn normalized_codec_identity_controls_grouping() {
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let mut opus_a = codec("OPUS", 48_000);
        opus_a.fmtp = Some("minptime=10; useinbandfec=1".into());
        let mut opus_a_reordered = codec("opus", 48_000);
        opus_a_reordered.fmtp = Some("useinbandfec=1;minptime=10".into());
        let mut opus_b = codec("opus", 48_000);
        opus_b.fmtp = Some("minptime=20;useinbandfec=1".into());
        let (a_tx, _a_rx) = mpsc::channel(1);
        let (b_tx, _b_rx) = mpsc::channel(1);
        let (c_tx, _c_rx) = mpsc::channel(1);
        graph.add_sink(opus_a, a_tx).unwrap();
        graph.add_sink(opus_a_reordered, b_tx).unwrap();
        graph.add_sink(opus_b, c_tx).unwrap();

        let mut group_sizes: Vec<_> = graph
            .snapshot()
            .await
            .codec_groups
            .into_iter()
            .map(|group| group.sink_routes.len())
            .collect();
        group_sizes.sort_unstable();
        assert_eq!(group_sizes, vec![1, 2]);
        graph.shutdown();
    }

    #[cfg(feature = "opus")]
    #[tokio::test]
    async fn opus_fmtp_asymmetry_preserves_the_encoded_payload_without_transcoding() {
        let (source_tx, source_rx) = mpsc::channel(1);
        let mut source_codec = codec("opus", 48_000);
        source_codec.fmtp = Some("minptime=10;useinbandfec=1".into());
        let graph = start_media_graph(source_rx, source_codec, Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(1);
        graph.add_sink(codec("opus", 48_000), target_tx).unwrap();

        let mut frame = frame_at(0x7f, 960);
        frame.payload_type = Some(111);
        source_tx.send(frame).await.unwrap();
        let received = target_rx.recv().await.unwrap();
        assert_eq!(received.payload.len(), 160);
        assert!(received.payload.iter().all(|byte| *byte == 0x7f));
        assert_eq!(received.payload_type, Some(111));
        let snapshot = graph.snapshot().await;
        assert!(!snapshot.codec_groups[0].transcoding);
        assert_eq!(snapshot.transcode_operations, 0);
        assert_eq!(snapshot.transcode_errors, 0);
        graph.shutdown_and_wait().await.unwrap();
    }

    /// A SIP leg reports the payload type its SDP answer settled on; a
    /// Connect-style leg reports none and resolves to the default 111. The
    /// numbers differ, the encoded audio does not: the bridge must stay
    /// passthrough and restamp the sink's PT on egress, not fall back to a
    /// full decode/re-encode because the per-leg numbering disagrees.
    #[cfg(feature = "opus")]
    #[tokio::test]
    async fn opus_negotiated_payload_type_mismatch_stays_passthrough_and_restamps() {
        let (source_tx, source_rx) = mpsc::channel(1);
        let mut source_codec = codec("opus", 48_000);
        source_codec.payload_type = Some(96);
        let graph = start_media_graph(source_rx, source_codec, Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(1);
        graph.add_sink(codec("opus", 48_000), target_tx).unwrap();

        let mut frame = frame_at(0x5a, 960);
        frame.payload_type = Some(96);
        source_tx.send(frame).await.unwrap();
        let received = target_rx.recv().await.unwrap();
        assert_eq!(received.payload.len(), 160);
        assert!(received.payload.iter().all(|byte| *byte == 0x5a));
        assert_eq!(received.payload_type, Some(111));
        let snapshot = graph.snapshot().await;
        assert!(!snapshot.codec_groups[0].transcoding);
        assert_eq!(snapshot.transcode_operations, 0);
        assert_eq!(snapshot.transcode_errors, 0);
        graph.shutdown_and_wait().await.unwrap();
    }

    #[cfg(feature = "opus")]
    #[test]
    fn configured_transcoder_honors_canonical_opus_mono() {
        let source = codec("pcmu", 8_000);
        let mut target = codec("opus", 48_000);
        target.fmtp = Some("maxaveragebitrate=32000;cbr=1".into());
        let session = ConfiguredTranscodingSession::new(&source, 0, &target, 111).unwrap();
        let source_info = session.source_codec.get_info();
        let target_info = session.target_codec.get_info();
        assert_eq!(source_info.sample_rate, 8_000);
        assert_eq!(source_info.channels, 1);
        assert_eq!(target_info.sample_rate, 48_000);
        assert_eq!(target_info.channels, 1);
    }

    #[test]
    fn configured_transcoder_converts_pcm_s16le_and_g711() {
        let pcm = codec("pcm_s16le", 16_000);
        let linear = (0..320)
            .map(|sample| ((sample as f32 * 0.2).sin() * 10_000.0) as i16)
            .flat_map(i16::to_le_bytes)
            .collect::<Vec<_>>();

        for (g711_name, g711_pt) in [("pcmu", 0), ("pcma", 8)] {
            let g711 = codec(g711_name, 8_000);
            let mut to_g711 =
                ConfiguredTranscodingSession::new(&pcm, PCM_S16LE, &g711, g711_pt).unwrap();
            // Neither target is fixed-frame, so each still yields exactly one
            // payload per input at the input's own timestamp.
            let produced = to_g711.transcode(&linear, 0).unwrap();
            assert_eq!(produced.len(), 1);
            let encoded = produced[0].payload.clone();
            assert_eq!(encoded.len(), 160);
            assert_eq!(produced[0].timestamp_rtp, 0);

            let mut to_pcm =
                ConfiguredTranscodingSession::new(&g711, g711_pt, &pcm, PCM_S16LE).unwrap();
            let back = to_pcm.transcode(&encoded, 0).unwrap();
            assert_eq!(back.len(), 1);
            assert_eq!(back[0].payload.len(), 640);
        }
    }

    #[cfg(feature = "g729")]
    #[test]
    fn g729_target_reframes_twenty_ms_pcm_into_ten_ms_payloads() {
        let pcm = codec("pcm_s16le", 16_000);
        let mut g729 = codec("g729", 8_000);
        g729.fmtp = Some("annexb=no".into());
        let linear = (0..320)
            .map(|sample| {
                let phase = sample as f32 * 440.0 * std::f32::consts::TAU / 16_000.0;
                (phase.sin() * 8_000.0) as i16
            })
            .flat_map(i16::to_le_bytes)
            .collect::<Vec<_>>();

        let mut session = ConfiguredTranscodingSession::new(&pcm, PCM_S16LE, &g729, 18).unwrap();
        assert_eq!(session.required_samples, Some(80));
        let produced = session.transcode(&linear, 10_000).unwrap();
        assert_eq!(produced.len(), 2);
        assert_eq!(produced[0].payload.len(), 10);
        assert_eq!(produced[0].timestamp_rtp, 10_000);
        assert_eq!(produced[1].payload.len(), 10);
        // Timestamps remain in the 16 kHz source domain: 10 ms is 160 ticks.
        assert_eq!(produced[1].timestamp_rtp, 10_160);

        let mut decoder = rvoip_media_core::codec::spec::AudioCodecSpec::new("G729", 18, 8_000, 1)
            .build()
            .expect("the G.729 decoder builds");
        for frame in produced {
            let decoded = decoder.decode(&frame.payload).unwrap();
            assert_eq!(decoded.samples.len(), 80);
        }
    }

    #[cfg(all(feature = "g729", feature = "opus"))]
    #[test]
    fn source_timestamp_gap_discards_partial_target_frame() {
        let mut g729 = codec("g729", 8_000);
        g729.fmtp = Some("annexb=no".into());
        let opus = codec("opus", 48_000);
        let mut encoder = G729Codec::new(
            SampleRate::Rate8000,
            1,
            G729Config {
                annexes: G729Annexes {
                    annex_a: true,
                    annex_b: false,
                },
                frame_size_ms: 10.0,
                enable_vad: false,
                enable_cng: false,
            },
        )
        .expect("G.729 encoder builds");
        let mut session =
            ConfiguredTranscodingSession::new(&g729, 18, &opus, 111).expect("session builds");
        assert_eq!(session.required_samples, Some(960));

        let mut encode = |phase, timestamp| {
            let samples = (0..80)
                .map(|sample| {
                    let index = phase + sample;
                    let angle = index as f32 * std::f32::consts::TAU * 440.0 / 8_000.0;
                    (angle.sin() * 8_000.0) as i16
                })
                .collect();
            encoder
                .encode(&rvoip_media_core::types::AudioFrame::new(
                    samples, 8_000, 1, timestamp,
                ))
                .expect("G.729 speech frame")
        };

        let before_gap = session
            .transcode(&encode(0, 10_000), 10_000)
            .expect("first half-frame buffers");
        assert!(before_gap.is_empty());
        assert_eq!(session.next_timestamp, Some(10_000));

        // 10_080 is absent. The frame at 10_160 must replace, rather than be
        // joined to, the half target frame retained from before the gap.
        let after_gap = session
            .transcode(&encode(160, 10_160), 10_160)
            .expect("post-gap half-frame buffers");
        assert!(after_gap.is_empty());
        assert_eq!(session.next_timestamp, Some(10_160));

        let complete = session
            .transcode(&encode(240, 10_240), 10_240)
            .expect("contiguous audio completes one Opus frame");
        assert_eq!(complete.len(), 1);
        assert_eq!(complete[0].timestamp_rtp, 10_160);
    }

    #[cfg(feature = "opus")]
    #[tokio::test]
    async fn recording_drain_preserves_opus_to_g711_duration_and_tone() {
        for channels in [1, 2] {
            let mut opus = codec("opus", 48_000);
            opus.channels = channels;
            opus.payload_type = Some(111);
            let mut encoder = create_configured_codec(&opus, 111).unwrap();
            let (source, input) = mpsc::channel(1);
            let graph = start_media_graph(input, opus, Default::default()).unwrap();
            let (target, mut output) = mpsc::channel(1);
            let route = graph
                .add_recording_sink(codec("pcmu", 8_000), target)
                .unwrap();
            route.wait_active().await.unwrap();
            let status = route.status();
            for n in 0..20u32 {
                let samples = (0..960)
                    .flat_map(|i| {
                        let value = (8000.0
                            * (2.0 * std::f32::consts::PI * 440.0 * (n * 960 + i) as f32
                                / 48_000.0)
                                .sin()) as i16;
                        std::iter::repeat_n(value, usize::from(channels))
                    })
                    .collect();
                let audio =
                    rvoip_media_core::types::AudioFrame::new(samples, 48_000, channels, n * 960);
                let mut frame = frame_at(0xff, n * 960);
                frame.payload = encoder.encode(&audio).unwrap().into();
                frame.payload_type = Some(111);
                source.send(frame).await.unwrap();
                while graph.snapshot().await.source_frames < u64::from(n + 1) {
                    tokio::task::yield_now().await;
                }
            }
            drop(source);
            let consume = async {
                let mut decoded = Vec::new();
                let mut decoder = create_configured_codec(&codec("pcmu", 8_000), 0).unwrap();
                let mut n = 0;
                while let Some(frame) = output.recv().await {
                    assert_eq!(frame.timestamp_rtp, n * 160);
                    assert_eq!(frame.payload.len(), 160);
                    decoded.extend(decoder.decode(&frame.payload).unwrap().samples);
                    n += 1;
                }
                decoded
            };
            let (closed, samples) = tokio::join!(graph.wait_closed(), consume);
            closed.unwrap();
            assert_eq!(samples.len(), 3200);
            // Ignore codec startup delay; the intended tone must dominate a
            // distant frequency, independently of merely receiving some bytes.
            let energy = |hz: f64| {
                let (mut re, mut im) = (0.0, 0.0);
                for (n, value) in samples.iter().skip(400).enumerate() {
                    let phase = 2.0 * std::f64::consts::PI * hz * n as f64 / 8000.0;
                    re += f64::from(*value) * phase.cos();
                    im += f64::from(*value) * phase.sin();
                }
                re * re + im * im
            };
            assert!(energy(440.0) > 25.0 * energy(1200.0));
            let receipt = status.delivery_snapshot();
            assert!(receipt.settled);
            assert_eq!(receipt.offered_frames, 20);
            assert_eq!(receipt.delivered_frames, 20);
        }
    }

    #[cfg(feature = "opus")]
    #[test]
    fn configured_transcoder_preserves_pcm_wideband_path_through_opus() {
        let pcm = codec("pcm_s16le", 16_000);
        let opus = codec("opus", 48_000);
        let linear = (0..320)
            .map(|sample| ((sample as f32 * 0.2).sin() * 10_000.0) as i16)
            .flat_map(i16::to_le_bytes)
            .collect::<Vec<_>>();

        let mut to_opus = ConfiguredTranscodingSession::new(&pcm, PCM_S16LE, &opus, 111).unwrap();
        let produced = to_opus.transcode(&linear, 0).unwrap();
        assert_eq!(produced.len(), 1);
        let encoded = produced[0].payload.clone();
        assert!(!encoded.is_empty());

        let mut to_pcm = ConfiguredTranscodingSession::new(&opus, 111, &pcm, PCM_S16LE).unwrap();
        let back = to_pcm.transcode(&encoded, 0).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].payload.len(), 640);
    }

    /// WebRTC PCM delivery is allowed to split one audio interval across
    /// uneven callbacks. The Opus adapter is configured for 20 ms frames, so
    /// passing each callback directly to it used to produce errors such as
    /// `expected 960, got 24` and `expected 960, got 924`. The graph must
    /// retain those samples until it has one complete encoder frame.
    #[cfg(feature = "opus")]
    #[test]
    fn opus_target_reframes_short_pcm_chunks_before_encoding() {
        let pcm = codec("pcm_s16le", 16_000);
        let opus = codec("opus", 48_000);
        let samples = (0..320)
            .map(|sample| {
                let phase = sample as f32 * 440.0 * std::f32::consts::TAU / 16_000.0;
                (phase.sin() * 8_000.0) as i16
            })
            .collect::<Vec<_>>();
        let mut session = ConfiguredTranscodingSession::new(&pcm, PCM_S16LE, &opus, 111).unwrap();

        assert_eq!(session.required_samples, Some(960));

        let encode_pcm = |samples: &[i16]| {
            samples
                .iter()
                .flat_map(|sample| sample.to_le_bytes())
                .collect::<Vec<_>>()
        };

        let first = session
            .transcode(&encode_pcm(&samples[..8]), 10_000)
            .expect("a callback resampled to 24 samples is buffered");
        assert!(first.is_empty());
        assert_eq!(session.pending.len(), 24);

        let second = session
            .transcode(&encode_pcm(&samples[8..316]), 10_008)
            .expect("a callback resampled to 924 samples joins the first callback");
        assert!(second.is_empty());
        assert_eq!(session.pending.len(), 948);

        let complete = session
            .transcode(&encode_pcm(&samples[316..]), 10_316)
            .expect("the final callback resamples to the 12 samples needed for one Opus frame");
        assert_eq!(complete.len(), 1);
        assert_eq!(complete[0].timestamp_rtp, 10_000);
        assert!(session.pending.is_empty());

        let mut decoder =
            rvoip_media_core::codec::spec::AudioCodecSpec::new("opus", 111, 48_000, 1)
                .build()
                .expect("the Opus decoder builds");
        let decoded = decoder
            .decode(&complete[0].payload)
            .expect("the re-framed payload is valid Opus");
        assert_eq!(decoded.samples.len(), 960);
    }

    /// The AMR boundary, asserted rather than only documented.
    ///
    /// AMR codes correctly everywhere else in this workspace, so the failure
    /// that matters is not "AMR is broken" but "AMR quietly half-works here".
    /// This pins the two properties that keep it honest: the refusal names the
    /// codec, and it is available through `validate_media_graph_codec` — which
    /// exists precisely so a caller can learn the answer *before* it acquires
    /// a stream's single-consumer receiver to hand over, since
    /// `start_media_graph` consumes that receiver whether or not it succeeds.
    ///
    /// See `docs/MEDIA_GRAPH_CODECS.md`.
    #[tokio::test]
    async fn amr_is_refused_by_name_on_every_graph_entry_point() {
        for name in ["AMR", "AMR-WB"] {
            let amr = codec(name, if name == "AMR" { 8_000 } else { 16_000 });

            match validate_media_graph_codec(&amr) {
                Err(RvoipError::UnsupportedCodec(refused)) => assert_eq!(
                    refused, name,
                    "the diagnostic must name the codec that was refused"
                ),
                other => panic!("{name} must be refused by the media graph, got {other:?}"),
            }

            // The same refusal as a source codec.
            let (_source_tx, source_rx) = mpsc::channel(1);
            assert!(matches!(
                start_media_graph(source_rx, amr.clone(), Default::default()).map(|_| ()),
                Err(RvoipError::UnsupportedCodec(_))
            ));

            // And as a sink codec on an otherwise-valid graph.
            let (_pcmu_tx, pcmu_rx) = mpsc::channel(1);
            let graph = start_media_graph(pcmu_rx, codec("pcmu", 8_000), Default::default())
                .expect("pcmu graph starts");
            let (target_tx, _target_rx) = mpsc::channel(1);
            assert!(matches!(
                graph.add_sink(amr, target_tx),
                Err(RvoipError::UnsupportedCodec(_))
            ));
            graph.shutdown();
        }
    }

    /// Energy at `target_hz`, by Goertzel — the same measure
    /// `amr_call_integration.rs` uses on the SIP side.
    ///
    /// Length and non-constancy assertions only prove a codec emitted
    /// *something*; they pass just as well for a decoder that produces the
    /// wrong pitch, wrong rate, or channel-swapped noise. Comparing the tone
    /// that went in against everything else in the band is what shows the
    /// audio survived rather than merely some bytes.
    #[cfg(feature = "amr-nb")]
    fn goertzel_magnitude(samples: &[i16], sample_rate: f32, target_hz: f32) -> f32 {
        let k = (0.5 + (samples.len() as f32 * target_hz) / sample_rate).floor();
        let omega = (2.0 * std::f32::consts::PI * k) / samples.len() as f32;
        let coeff = 2.0 * omega.cos();
        let (mut q1, mut q2) = (0.0_f32, 0.0_f32);
        for &sample in samples {
            let q0 = coeff * q1 - q2 + f32::from(sample);
            q2 = q1;
            q1 = q0;
        }
        (q1 * q1 + q2 * q2 - q1 * q2 * coeff).sqrt()
    }

    /// The peer tone must dominate every other tone we look for by this much.
    #[cfg(feature = "amr-nb")]
    const TONE_DOMINANCE: f32 = 5.0;

    #[cfg(feature = "amr-nb")]
    fn tone_samples(count: usize, sample_rate: u32, hz: f32, phase: usize) -> Vec<i16> {
        (0..count)
            .map(|n| {
                let t = (n + phase) as f32 / sample_rate as f32;
                (8_000.0 * (2.0 * std::f32::consts::PI * hz * t).sin()) as i16
            })
            .collect()
    }

    #[cfg(feature = "amr-nb")]
    fn build_codec(
        name: &str,
        payload_type: u8,
        clock_rate: u32,
        fmtp: Option<&str>,
    ) -> Box<dyn AudioCodec> {
        rvoip_media_core::codec::spec::AudioCodecSpec {
            name: name.into(),
            payload_type,
            clock_rate,
            channels: 1,
            fmtp: fmtp.map(ToString::to_string),
        }
        .build()
        .unwrap_or_else(|error| panic!("{name} must build: {error:?}"))
    }

    /// Assert the tone that was sent dominates the decoded audio, and that a
    /// decoy frequency we never sent does not.
    #[cfg(feature = "amr-nb")]
    fn assert_tone_survived(pcm: &[i16], sample_rate: u32, sent_hz: f32, label: &str) {
        assert!(
            !pcm.is_empty(),
            "{label}: nothing decoded, so there is no audio to judge"
        );
        let rate = sample_rate as f32;
        let sent = goertzel_magnitude(pcm, rate, sent_hz);
        // A frequency that was never transmitted. If it scores comparably the
        // output is broadband noise and the "tone" reading means nothing.
        let decoy = goertzel_magnitude(pcm, rate, sent_hz * 2.7);
        let ratio = if decoy > 1.0 {
            sent / decoy
        } else {
            f32::INFINITY
        };
        assert!(
            ratio >= TONE_DOMINANCE,
            "{label}: {sent_hz} Hz scored {sent:.1} against {:.1} at an \
             untransmitted frequency (ratio {ratio:.2}, want >= {TONE_DOMINANCE:.2}) \
             — the audio did not survive the round trip",
            decoy
        );
    }

    /// The other half of the boundary above, and the reason it is a boundary
    /// rather than a ban: AMR is refused for want of a payload type, so a
    /// transport that reports one gets in.
    ///
    /// Both variants are checked at the two numbers a single AMR session
    /// commonly negotiates at once — 106 bandwidth-efficient and 107
    /// octet-aligned. That pair is exactly what no name-keyed table could
    /// have expressed, so it is the case worth pinning.
    #[cfg(feature = "amr-nb")]
    #[tokio::test]
    async fn amr_is_admitted_once_a_transport_reports_its_negotiated_payload_type() {
        for (name, clock_rate, payload_type, fmtp) in [
            ("AMR", 8_000, 106_u8, None),
            ("AMR", 8_000, 107, Some("octet-align=1".to_string())),
        ] {
            let amr = CodecInfo {
                name: name.into(),
                clock_rate_hz: clock_rate,
                channels: 1,
                fmtp,
                payload_type: Some(payload_type),
            };

            validate_media_graph_codec(&amr).unwrap_or_else(|error| {
                panic!("{name} at PT {payload_type} must be admitted, got {error:?}")
            });

            let (_source_tx, source_rx) = mpsc::channel(1);
            let graph = start_media_graph(source_rx, amr, Default::default())
                .unwrap_or_else(|error| panic!("{name} graph must start, got {error:?}"));
            graph.shutdown();
        }
    }

    /// Admission is not the claim that matters. This pushes a real AMR frame
    /// through the graph and takes PCMU out the other side, which is the thing
    /// UCTP publishing, recording and MOQT fan-out actually need.
    ///
    /// The payload is produced by the AMR encoder rather than by hand, so the
    /// graph's own decoder has to agree with it — a hand-written buffer would
    /// only prove the decoder rejects garbage in some particular way.
    ///
    /// `transcode_operations` is the non-vacuity guard. Without it a graph
    /// that quietly forwarded the AMR bytes untouched would satisfy every
    /// other assertion here: a frame arrives, at the right timestamp, on the
    /// right sink. That count is what proves the AMR decoder ran.
    #[cfg(all(feature = "amr-nb", feature = "amr-wb"))]
    #[tokio::test]
    async fn an_amr_frame_crosses_the_graph_and_comes_out_as_pcmu() {
        use rvoip_media_core::types::AudioFrame;

        // Both variants, because they take different routes through the graph.
        // Narrowband is already at PCMU's 8 kHz and skips conversion entirely;
        // wideband is 16 kHz and 320 samples, so it goes through the resampler
        // on the way out. A pass on narrowband alone says nothing about that.
        for (name, clock_rate, frame_samples, payload_type) in [
            ("AMR", 8_000_u32, 160_usize, 107_u8),
            ("AMR-WB", 16_000, 320, 105),
        ] {
            let amr_info = CodecInfo {
                name: name.into(),
                clock_rate_hz: clock_rate,
                channels: 1,
                fmtp: Some("octet-align=1".into()),
                payload_type: Some(payload_type),
            };

            // 20 ms of a tone, which is exactly one frame for either variant.
            let samples: Vec<i16> = (0..frame_samples)
                .map(|n| {
                    let t = n as f64 / f64::from(clock_rate);
                    (8_000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16
                })
                .collect();
            let mut encoder = rvoip_media_core::codec::spec::AudioCodecSpec {
                name: amr_info.name.clone(),
                payload_type,
                clock_rate,
                channels: 1,
                fmtp: amr_info.fmtp.clone(),
            }
            .build()
            .unwrap_or_else(|error| panic!("{name} codec must build, got {error:?}"));
            let amr_payload = encoder
                .encode(&AudioFrame::new(samples, clock_rate, 1, 0))
                .unwrap_or_else(|error| {
                    panic!("{frame_samples} samples is one {name} frame, got {error:?}")
                });
            assert!(
                !amr_payload.is_empty(),
                "an empty {name} payload would make the assertions below meaningless"
            );

            let (source_tx, source_rx) = mpsc::channel(4);
            let graph = start_media_graph(source_rx, amr_info, Default::default())
                .unwrap_or_else(|error| panic!("{name} graph must start, got {error:?}"));
            let (pcmu_tx, mut pcmu_rx) = mpsc::channel(4);
            graph
                .add_sink(codec("pcmu", 8_000), pcmu_tx)
                .expect("pcmu is a valid sink for an AMR source");
            graph.snapshot().await;

            source_tx
                .send(MediaFrame {
                    stream_id: StreamId::from_string("strm_amr_graph_test"),
                    kind: StreamKind::Audio,
                    payload: Bytes::from(amr_payload),
                    timestamp_rtp: 12_345,
                    captured_at: Utc::now(),
                    payload_type: Some(payload_type),
                })
                .await
                .expect("the graph is accepting frames");

            let received = tokio::time::timeout(Duration::from_secs(2), pcmu_rx.recv())
                .await
                .unwrap_or_else(|_| panic!("the {name} frame must reach the PCMU sink"))
                .expect("the sink channel stays open");

            assert_eq!(received.timestamp_rtp, 12_345);
            assert_eq!(
                received.payload.len(),
                160,
                "{name}: 20 ms of PCMU at 8 kHz is 160 octets, one per sample"
            );

            // The 440 Hz that went in as AMR has to still be there after the
            // graph decoded it and re-encoded it as PCMU.
            let decoded = build_codec("PCMU", 0, 8_000, None)
                .decode(&received.payload)
                .expect("the sink emitted a well-formed PCMU frame");
            assert_tone_survived(&decoded.samples, 8_000, 440.0, name);

            let snapshot = graph.snapshot().await;
            assert_eq!(
                snapshot.transcode_operations, 1,
                "{name}: the frame must have been decoded and re-encoded, not forwarded"
            );
            graph.shutdown();
        }
    }

    /// The other direction, which the source test says nothing about: AMR as
    /// the *target* of a transcode, so the graph runs the AMR encoder rather
    /// than its decoder. Those are separate code paths and separate feature
    /// arms, and a sink is what "publish this call as AMR" actually needs.
    ///
    /// The emitted frame must also be labelled with AMR's negotiated payload
    /// type: the UCTP pumps fall back to a name table that has no AMR row, so
    /// an unlabelled frame here is one they would drop.
    #[cfg(feature = "amr-nb")]
    #[tokio::test]
    async fn amr_works_as_a_graph_sink_and_its_frames_leave_labelled() {
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default())
            .expect("pcmu graph starts");
        let (amr_tx, mut amr_rx) = mpsc::channel(4);
        graph
            .add_sink(
                CodecInfo {
                    name: "AMR".into(),
                    clock_rate_hz: 8_000,
                    channels: 1,
                    fmtp: Some("octet-align=1".into()),
                    payload_type: Some(107),
                },
                amr_tx,
            )
            .expect("AMR is a valid sink once its payload type is reported");
        graph.snapshot().await;

        // A real 440 Hz tone rather than a constant byte, so the assertion at
        // the end is about audio rather than about bytes moving.
        let pcmu = build_codec("PCMU", 0, 8_000, None)
            .encode(&rvoip_media_core::types::AudioFrame::new(
                tone_samples(160, 8_000, 440.0, 0),
                8_000,
                1,
                0,
            ))
            .expect("160 samples encodes as one PCMU frame");
        source_tx
            .send(MediaFrame {
                stream_id: StreamId::from_string("strm_amr_sink_test"),
                kind: StreamKind::Audio,
                payload: Bytes::from(pcmu),
                timestamp_rtp: 9_000,
                captured_at: Utc::now(),
                payload_type: Some(0),
            })
            .await
            .expect("the graph is accepting frames");

        let received = tokio::time::timeout(Duration::from_secs(2), amr_rx.recv())
            .await
            .expect("the PCMU frame must reach the AMR sink")
            .expect("the sink channel stays open");

        assert_eq!(received.timestamp_rtp, 9_000);
        assert_eq!(
            received.payload_type,
            Some(107),
            "an unlabelled frame is one the UCTP pumps drop, since no name \
             table row can supply AMR's payload type"
        );
        assert!(
            !received.payload.is_empty() && received.payload.len() < 160,
            "AMR compresses: {} octets is not a plausible encoded frame",
            received.payload.len()
        );

        // Decode the AMR the graph produced and confirm the tone is in it.
        let decoded = build_codec("AMR", 107, 8_000, Some("octet-align=1"))
            .decode(&received.payload)
            .expect("the sink emitted a well-formed AMR frame");
        assert_tone_survived(&decoded.samples, 8_000, 440.0, "pcmu->amr");

        let snapshot = graph.snapshot().await;
        assert_eq!(
            snapshot.transcode_operations, 1,
            "the frame must have been re-encoded into AMR, not forwarded as PCMU"
        );
        graph.shutdown();
    }

    /// AMR from a source whose packet time is not 20 ms.
    ///
    /// `AmrAdapter::encode` takes exactly one frame and rejects everything
    /// else, and the transcoder used to hand it whatever the source sent — so
    /// a 10 ms or 30 ms sender failed on every single packet. Neither packet
    /// time is exotic: 10 ms is common on G.711 trunks and 30 ms is what
    /// several SIP stacks default to.
    ///
    /// Both directions of mismatch are covered, because they exercise
    /// opposite halves of the accumulator: 10 ms packets have to be *joined*
    /// before a frame can be emitted, and 30 ms packets have to be *split*
    /// with a remainder carried into the next one.
    ///
    /// The tone check is what makes this more than a count. Re-framing that
    /// dropped, duplicated, or misordered a chunk would still produce the
    /// right number of frames of the right size.
    #[cfg(feature = "amr-nb")]
    #[tokio::test]
    async fn amr_accepts_a_source_whose_packet_time_is_not_twenty_milliseconds() {
        for (label, packet_samples, packets, expected_frames) in [
            // 10 ms in: two packets make one 20 ms AMR frame.
            ("10ms", 80_usize, 8_usize, 4_usize),
            // 30 ms in: each packet yields one frame and leaves 10 ms over,
            // so every second packet yields two.
            ("30ms", 240, 8, 12),
        ] {
            let (source_tx, source_rx) = mpsc::channel(32);
            let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default())
                .expect("pcmu graph starts");
            let (amr_tx, mut amr_rx) = mpsc::channel(32);
            graph
                .add_sink(
                    CodecInfo {
                        name: "AMR".into(),
                        clock_rate_hz: 8_000,
                        channels: 1,
                        fmtp: Some("octet-align=1".into()),
                        payload_type: Some(107),
                    },
                    amr_tx,
                )
                .expect("AMR sink is admitted");
            graph.snapshot().await;

            // Sent from a separate task so the sink drains while it fills.
            // Pushing every packet first overruns the sink queue's depth and
            // the graph drops the overflow by design, which would make this a
            // test of the queue rather than of re-framing.
            let sender = tokio::spawn(async move {
                let mut encoder = build_codec("PCMU", 0, 8_000, None);
                for packet in 0..packets {
                    let samples =
                        tone_samples(packet_samples, 8_000, 440.0, packet * packet_samples);
                    let payload = encoder
                        .encode(&rvoip_media_core::types::AudioFrame::new(
                            samples, 8_000, 1, 0,
                        ))
                        .expect("PCMU encodes any length");
                    source_tx
                        .send(MediaFrame {
                            stream_id: StreamId::from_string("strm_amr_reframe_test"),
                            kind: StreamKind::Audio,
                            payload: Bytes::from(payload),
                            timestamp_rtp: (packet * packet_samples) as u32,
                            captured_at: Utc::now(),
                            payload_type: Some(0),
                        })
                        .await
                        .expect("the graph is accepting frames");
                    tokio::task::yield_now().await;
                }
            });

            let mut decoder = build_codec("AMR", 107, 8_000, Some("octet-align=1"));
            let mut pcm = Vec::new();
            let mut stamps = Vec::new();
            for index in 0..expected_frames {
                let received = tokio::time::timeout(Duration::from_secs(2), amr_rx.recv())
                    .await
                    .unwrap_or_else(|_| {
                        panic!("{label}: expected {expected_frames} frames, stalled at {index}")
                    })
                    .expect("the sink channel stays open");
                stamps.push(received.timestamp_rtp);
                pcm.extend_from_slice(
                    &decoder
                        .decode(&received.payload)
                        .unwrap_or_else(|error| {
                            panic!("{label}: frame {index} did not decode: {error:?}")
                        })
                        .samples,
                );
            }

            // Each emitted frame is one 20 ms AMR frame, so the timestamps
            // must advance by exactly 160 and never repeat. A re-framer that
            // stamped every output with its input's timestamp would collapse
            // several frames onto one instant and the audio would not play.
            for pair in stamps.windows(2) {
                assert_eq!(
                    pair[1].wrapping_sub(pair[0]),
                    160,
                    "{label}: timestamps must advance one 20 ms frame at a time, got {stamps:?}"
                );
            }
            assert_tone_survived(&pcm, 8_000, 440.0, label);
            sender.await.expect("the sending task finished cleanly");
            graph.shutdown();
        }
    }

    #[cfg(feature = "amr-nb")]
    #[tokio::test]
    async fn staged_peer_discards_partial_audio_before_amr_activation() {
        use crate::bridge::peer_switch::PeerRouteTicket;
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let old = PeerRouteTicket::initial();
        let next = old.stage().unwrap();
        let (peer_tx, mut peer_rx) = mpsc::channel(4);
        let target_codec = CodecInfo {
            name: "AMR".into(),
            clock_rate_hz: 8_000,
            channels: 1,
            fmtp: Some("octet-align=1".into()),
            payload_type: Some(107),
        };
        let peer = graph
            .add_peer_sink(target_codec.clone(), peer_tx, next.clone())
            .unwrap();
        let (record_tx, mut record_rx) = mpsc::channel(4);
        let recording = graph
            .add_recording_sink(codec("pcmu", 8_000), record_tx)
            .unwrap();
        peer.wait_active().await.unwrap();
        recording.wait_active().await.unwrap();
        let packet = |timestamp, byte| {
            let mut packet = frame(byte);
            packet.timestamp_rtp = timestamp;
            packet.payload = vec![byte; 80].into();
            packet
        };
        source_tx.send(packet(0, 0x80)).await.unwrap();
        record_rx.recv().await.unwrap();
        assert_eq!(graph.snapshot().await.transcode_operations, 0);
        assert!(next.commit_from(&old));
        source_tx.send(packet(8_000, 0xff)).await.unwrap();
        record_rx.recv().await.unwrap();
        assert_eq!(graph.snapshot().await.transcode_operations, 1);
        assert!(
            peer_rx.try_recv().is_err(),
            "fresh half-frame cannot combine with staged audio"
        );
        source_tx.send(packet(8_080, 0xff)).await.unwrap();
        record_rx.recv().await.unwrap();
        let emitted = tokio::time::timeout(Duration::from_secs(2), peer_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(emitted.timestamp_rtp, 8_000);
        let mut reference =
            ConfiguredTranscodingSession::new(&codec("pcmu", 8_000), 0, &target_codec, 107)
                .unwrap();
        let expected = reference.transcode(&[0xff; 160], 8_000).unwrap();
        assert_eq!(emitted.payload.as_ref(), expected[0].payload.as_slice());
        assert!(peer_rx.try_recv().is_err());
        graph.shutdown_and_wait().await.unwrap();
    }

    /// A flush empties the re-framer, not just the sink queues.
    ///
    /// Everything held at the moment of a barge-in is stale, and the
    /// accumulator holds audio the same way a queue does — it is simply less
    /// than one frame of it. Without the discard, the first frame after a
    /// flush gets pre-interruption samples prepended and, because pending
    /// audio suppresses re-sync, carries the dead timeline's timestamp
    /// instead of the sender's.
    #[cfg(feature = "amr-nb")]
    #[test]
    fn discard_pending_empties_the_reframer_and_resyncs_the_clock() {
        let mut session =
            ConfiguredTranscodingSession::new(&codec("pcmu", 8_000), 0, &codec("AMR", 8_000), 106)
                .expect("pcmu->amr session builds");

        // 10 ms in: half an AMR frame, held back.
        let held = session
            .transcode(&[0xff; 80], 0)
            .expect("a partial frame is buffered, not an error");
        assert!(held.is_empty(), "80 samples cannot fill a 160-sample frame");
        assert!(!session.pending.is_empty());
        assert_eq!(session.next_timestamp, Some(0));

        session.discard_pending();
        assert!(session.pending.is_empty());
        assert_eq!(session.next_timestamp, None);
        assert_eq!(session.expected_source_timestamp, None);

        // The next packet is a fresh timeline: exactly one frame out, at the
        // sender's own timestamp, with no stale audio joined to the front.
        let fresh = session
            .transcode(&[0xff; 160], 8_000)
            .expect("a whole frame transcodes");
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].timestamp_rtp, 8_000);
        assert!(session.pending.is_empty());
    }

    /// The command-plumbing half of the discard: `Flush` reaches the
    /// re-framer through the actor, not only the sink queues.
    ///
    /// A 30 ms packet leaves 10 ms in the accumulator after its frame is
    /// recovered. Pre-fix, the packet sent after the flush was joined to that
    /// leftover and surfaced at the dead timeline's next tick (160); the
    /// timestamp assert is the discriminator.
    #[cfg(feature = "amr-nb")]
    #[tokio::test]
    async fn flush_discards_the_reframers_pending_audio() {
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default())
            .expect("pcmu graph starts");
        let (amr_tx, mut amr_rx) = mpsc::channel(4);
        graph
            .add_sink(
                CodecInfo {
                    name: "AMR".into(),
                    clock_rate_hz: 8_000,
                    channels: 1,
                    fmtp: Some("octet-align=1".into()),
                    payload_type: Some(107),
                },
                amr_tx,
            )
            .expect("AMR sink is admitted");

        let mut encoder = build_codec("PCMU", 0, 8_000, None);
        let mut send_pcmu = |samples: usize, timestamp_rtp: u32| {
            let payload = encoder
                .encode(&rvoip_media_core::types::AudioFrame::new(
                    tone_samples(samples, 8_000, 440.0, 0),
                    8_000,
                    1,
                    0,
                ))
                .expect("PCMU encodes any length");
            MediaFrame {
                stream_id: StreamId::from_string("strm_amr_flush_test"),
                kind: StreamKind::Audio,
                payload: Bytes::from(payload),
                timestamp_rtp,
                captured_at: Utc::now(),
                payload_type: Some(0),
            }
        };

        // 30 ms: one frame comes out now, 10 ms stays pending. Receiving the
        // frame is also the synchronisation point — the flush sent next is
        // ordered strictly after the packet that armed the accumulator.
        source_tx
            .send(send_pcmu(240, 0))
            .await
            .expect("the graph is accepting frames");
        let first = tokio::time::timeout(Duration::from_secs(2), amr_rx.recv())
            .await
            .expect("the 30 ms packet yields its whole frame")
            .expect("the sink channel stays open");
        assert_eq!(first.timestamp_rtp, 0);

        // Barge-in. Nothing is queued on the sink (we drained it), so the
        // only stale audio in the graph is the re-framer's 10 ms.
        graph
            .flush_sinks_and_wait()
            .await
            .expect("the flush is acknowledged");

        source_tx
            .send(send_pcmu(160, 8_000))
            .await
            .expect("the graph is accepting frames");
        let resumed = tokio::time::timeout(Duration::from_secs(2), amr_rx.recv())
            .await
            .expect("the post-flush packet yields a frame")
            .expect("the sink channel stays open");
        assert_eq!(
            resumed.timestamp_rtp, 8_000,
            "the post-flush frame must open the sender's new timeline, not \
             continue the flushed one from tick 160"
        );
        graph.shutdown();
    }

    /// Reporting a payload type is not a way to smuggle in a codec the graph
    /// cannot build: admission still has to end in a real codec.
    #[tokio::test]
    async fn a_reported_payload_type_does_not_admit_a_codec_that_cannot_be_built() {
        let bogus = CodecInfo {
            name: "not-a-codec".into(),
            clock_rate_hz: 8_000,
            channels: 1,
            fmtp: None,
            payload_type: Some(100),
        };
        let (_source_tx, source_rx) = mpsc::channel(1);
        assert!(
            start_media_graph(source_rx, bogus, Default::default()).is_err(),
            "a payload type is not evidence that a codec exists"
        );
    }

    #[cfg(all(feature = "amr-wb", feature = "opus"))]
    #[test]
    fn negotiated_dynamic_payload_identity_selects_the_codec_implementation() {
        let negotiated = |name: &str, clock_rate_hz: u32, payload_type: u8| CodecInfo {
            name: name.into(),
            clock_rate_hz,
            channels: 1,
            fmtp: (name == "AMR-WB").then(|| "octet-align=1".into()),
            payload_type: Some(payload_type),
        };

        // Dynamic numbers are session-local. A peer may legally assign the
        // graph's conventional Opus number or internal PCM key to AMR-WB; the
        // negotiated encoding name must still select the AMR-WB implementation.
        for payload_type in [111, PCM_S16LE] {
            let codec = negotiated("AMR-WB", 16_000, payload_type);
            assert_eq!(
                CodecGroupKey::new(&codec, payload_type).name,
                "amr-wb",
                "dynamic PT {payload_type} must not overwrite the negotiated codec identity"
            );
            let built = create_configured_codec(&codec, payload_type)
                .unwrap_or_else(|error| panic!("AMR-WB PT {payload_type} must build: {error:?}"));
            assert_eq!(built.get_info().name, "AMR-WB");
        }

        let opus = create_configured_codec(&negotiated("opus", 48_000, 111), 111)
            .expect("the conventional Opus mapping must still build");
        assert!(opus.get_info().name.eq_ignore_ascii_case("opus"));
        assert_eq!(
            CodecGroupKey::new(&negotiated("opus", 48_000, 111), 111).name,
            "opus"
        );

        let pcm = create_configured_codec(&negotiated("pcm_s16le", 16_000, PCM_S16LE), PCM_S16LE)
            .expect("the internal PCM mapping must still build");
        assert!(pcm.get_info().name.eq_ignore_ascii_case("pcm_s16le"));
        assert_eq!(
            CodecGroupKey::new(&negotiated("pcm_s16le", 16_000, PCM_S16LE), PCM_S16LE).name,
            "pcm_s16le"
        );
        assert!(
            make_transcoder(
                &negotiated("AMR-WB", 16_000, PCM_S16LE),
                PCM_S16LE,
                &negotiated("pcm_s16le", 16_000, PCM_S16LE),
                PCM_S16LE,
            )
            .is_some(),
            "AMR-WB PT 120 and internal PCM 120 must not be treated as wire-compatible"
        );
        assert!(
            make_transcoder(
                &negotiated("AMR-WB", 16_000, 111),
                111,
                &negotiated("opus", 48_000, 111),
                111,
            )
            .is_some(),
            "AMR-WB PT 111 and Opus PT 111 must not be treated as wire-compatible"
        );

        // A static payload number cannot be relabelled as another codec. A
        // negotiated dynamic number can carry G.711, and that existing path
        // remains valid.
        for (name, clock_rate_hz, payload_type) in [
            ("PCMA", 8_000, 0),
            ("PCMU", 8_000, 8),
            ("AMR-WB", 16_000, 0),
            ("opus", 48_000, 0),
            ("pcm_s16le", 16_000, 111),
        ] {
            let codec = negotiated(name, clock_rate_hz, payload_type);
            assert!(
                create_configured_codec(&codec, payload_type).is_err(),
                "{name} must not be constructed from incompatible PT {payload_type}"
            );
        }
        create_configured_codec(&negotiated("PCMA", 8_000, 96), 96)
            .expect("an explicitly negotiated dynamic G.711 mapping remains valid");
    }

    #[cfg(feature = "g729")]
    #[test]
    fn g729_aliases_select_g729_without_overriding_static_payload_identity() {
        for name in ["G729", "G.729", "G729A", "G.729A", "G729AB", "G729BA"] {
            let codec = CodecInfo {
                name: name.into(),
                clock_rate_hz: 8_000,
                channels: 1,
                fmtp: None,
                payload_type: Some(18),
            };
            let built = create_configured_codec(&codec, 18)
                .unwrap_or_else(|error| panic!("{name} must build at PT 18: {error:?}"));
            assert_eq!(built.get_info().name, "G.729");
        }

        let profile = |name: &str| CodecInfo {
            name: name.into(),
            clock_rate_hz: 8_000,
            channels: 1,
            fmtp: None,
            payload_type: Some(18),
        };
        assert!(!g729_annex_b(&profile("G729A")).unwrap());
        assert!(g729_annex_b(&profile("G729BA")).unwrap());
        assert_ne!(
            CodecGroupKey::new(&profile("G729A"), 18),
            CodecGroupKey::new(&profile("G729BA"), 18),
            "Annex-B and non-Annex-B profiles must not bypass transcoding"
        );

        let collision = CodecInfo {
            name: "G729".into(),
            clock_rate_hz: 8_000,
            channels: 1,
            fmtp: None,
            payload_type: Some(0),
        };
        assert!(
            create_configured_codec(&collision, 0).is_err(),
            "static PCMU PT 0 must not construct a G.729 codec"
        );
    }

    #[tokio::test]
    async fn compatibility_update_rejects_unknown_payload_types_atomically() {
        let (_source_tx, source_rx) = mpsc::channel(1);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, _target_rx) = mpsc::channel(1);
        let route = graph.add_sink(codec("pcma", 8_000), target_tx).unwrap();
        let before = graph.snapshot().await;

        assert!(matches!(
            graph.update_route(route.clone(), 127, 8).await,
            Err(RvoipError::UnsupportedCodec(_))
        ));
        assert!(matches!(
            graph.update_route(route, 0, 127).await,
            Err(RvoipError::UnsupportedCodec(_))
        ));
        let after = graph.snapshot().await;
        assert_eq!(after.source_codec, before.source_codec);
        assert_eq!(after.source_payload_type, before.source_payload_type);
        assert_eq!(after.sinks[0].target_codec, before.sinks[0].target_codec);
        assert_eq!(
            after.sinks[0].target_payload_type,
            before.sinks[0].target_payload_type
        );
        graph.shutdown();
    }

    #[tokio::test]
    async fn frame_hot_path_does_not_rebuild_retained_snapshot() {
        let (source_tx, source_rx) = mpsc::channel(2);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(2);
        graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();
        let baseline = graph.snapshot_arc().await;

        source_tx.send(frame(1)).await.unwrap();
        target_rx.recv().await.unwrap();
        let retained = graph.latest_snapshot_arc();
        assert!(Arc::ptr_eq(&baseline, &retained));

        let explicit = graph.snapshot_arc().await;
        assert!(!Arc::ptr_eq(&baseline, &explicit));
        assert_eq!(explicit.source_frames, 1);
        graph.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn snapshot_flood_is_coalesced_without_starving_media() {
        let policy = MediaGraphPolicy {
            sink_queue_frames: 64,
            ..Default::default()
        };
        let (source_tx, source_rx) = mpsc::channel(64);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), policy).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(64);
        graph.add_sink(codec("pcmu", 8_000), target_tx).unwrap();
        graph.snapshot().await;

        let mut readers = Vec::new();
        for _ in 0..32 {
            let graph = graph.clone();
            readers.push(tokio::spawn(async move {
                for _ in 0..100 {
                    let _ = graph.snapshot_arc().await;
                }
            }));
        }
        for value in 0..20 {
            source_tx.send(frame(value)).await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            for _ in 0..20 {
                target_rx.recv().await.expect("media sink closed");
            }
        })
        .await
        .expect("snapshot traffic starved media");
        for reader in readers {
            reader.await.unwrap();
        }
        assert_eq!(graph.snapshot().await.source_frames, 20);
        graph.shutdown();
    }

    /// Counts how often the wrapped future is polled.
    struct Polls<F> {
        inner: std::pin::Pin<Box<F>>,
        polls: Arc<AtomicUsize>,
    }

    impl<F: std::future::Future> std::future::Future for Polls<F> {
        type Output = F::Output;

        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<F::Output> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            self.inner.as_mut().poll(cx)
        }
    }

    /// Teardown awaited from another runtime awaits the graph actor and its
    /// delivery tasks: with the graph's runtime blocked for 60 ms, the waiter
    /// is polled a handful of times, never in a `yield_now` loop.
    #[tokio::test]
    async fn teardown_from_another_runtime_awaits_without_spinning() {
        let graph_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("graph runtime");
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = {
            let _graph_runtime = graph_runtime.enter();
            start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap()
        };
        let (target_tx, _target_rx) = mpsc::channel(1);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        route.wait_active().await.unwrap();
        // Fill the target so the delivery task is parked in a send.
        for value in 1..=3u8 {
            source_tx.send(frame(value)).await.unwrap();
        }
        let (blocked_tx, blocked_rx) = std::sync::mpsc::channel();
        graph_runtime.spawn(async move {
            blocked_tx.send(()).expect("signal");
            std::thread::sleep(Duration::from_millis(60));
        });
        blocked_rx.recv().expect("graph runtime is blocked");
        let polls = Arc::new(AtomicUsize::new(0));
        let waiting = Polls {
            inner: Box::pin(graph.shutdown_and_wait()),
            polls: Arc::clone(&polls),
        };
        assert_eq!(waiting.await.unwrap(), MediaGraphSourceState::Shutdown);
        let polls = polls.load(Ordering::Relaxed);
        assert!(polls <= 16, "teardown was polled {polls} times");
        assert!(graph.abort_handle().is_finished());
        assert_eq!(
            graph.wait_closed().await.unwrap(),
            MediaGraphSourceState::Shutdown,
            "a later waiter finds the actor already joined"
        );
        drop(route);
        drop(source_tx);
        graph_runtime.shutdown_background();
    }

    /// A recording drain waits for its delivery task's exit signal instead
    /// of polling the task every millisecond: while a slow consumer drains
    /// the queue, the graph's runtime wakes for the room the consumer frees,
    /// not once per millisecond. Covers an explicit drain and source EOF.
    #[tokio::test]
    async fn recording_drains_wait_for_the_delivery_task_without_polling() {
        const FRAMES: u8 = 5;
        for explicit_drain in [true, false] {
            let wakeups = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&wakeups);
            let graph_runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .on_thread_unpark(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                })
                .build()
                .expect("graph runtime");
            let (source_tx, source_rx) = mpsc::channel(8);
            let graph = {
                let _graph_runtime = graph_runtime.enter();
                start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap()
            };
            let (target, mut output) = mpsc::channel(1);
            let route = graph
                .add_recording_sink(codec("pcmu", 8_000), target)
                .unwrap();
            route.wait_active().await.unwrap();
            for value in 1..=FRAMES {
                source_tx.send(frame(value)).await.unwrap();
            }
            while graph.snapshot().await.source_frames < u64::from(FRAMES) {
                tokio::task::yield_now().await;
            }
            // About 120 ms of draining: one frame per 20 ms, then the close.
            let consume = async {
                let mut received = 0u8;
                loop {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    match output.recv().await {
                        Some(_) => received += 1,
                        None => break received,
                    }
                }
            };
            wakeups.store(0, Ordering::Relaxed);
            if explicit_drain {
                let (drained, received) = tokio::join!(route.drain(), consume);
                assert!(drained.unwrap(), "every queued frame was delivered");
                assert_eq!(received, FRAMES);
            } else {
                drop(source_tx);
                let (closed, received) = tokio::join!(graph.wait_closed(), consume);
                assert_eq!(closed.unwrap(), MediaGraphSourceState::Closed);
                assert_eq!(received, FRAMES);
            }
            let wakeups = wakeups.load(Ordering::Relaxed);
            assert!(
                wakeups <= 20,
                "the graph runtime woke {wakeups} times during the drain \
                 (explicit_drain={explicit_drain})"
            );
            graph.shutdown_and_wait().await.unwrap();
            graph_runtime.shutdown_background();
        }
    }

    /// 20 ms of G.711 µ-law, distinct per frame.
    fn pcmu_audio(value: u8, timestamp_rtp: u32) -> MediaFrame {
        let mut frame = frame_at(value, timestamp_rtp);
        frame.payload = Bytes::from(
            (0..160u32)
                .map(|index| (u32::from(value) * 13 + index * 7) as u8 | 0x10)
                .collect::<Vec<u8>>(),
        );
        frame
    }

    /// 20 ms of 16 kHz PCM (the in-process AI codec), distinct per frame.
    fn pcm16_audio(value: u8, timestamp_rtp: u32) -> MediaFrame {
        let mut payload = Vec::with_capacity(640);
        for sample in 0..320i32 {
            let level = (i32::from(value) * 97 + sample * 31) % 4000 - 2000;
            payload.extend_from_slice(&(level as i16).to_le_bytes());
        }
        let mut frame = frame_at_pt(value, timestamp_rtp, PCM_S16LE);
        frame.payload = Bytes::from(payload);
        frame
    }

    type Delivered = Vec<(Vec<u8>, u32, Option<u8>)>;

    /// Everything that arrives until the target stays quiet for 300 ms.
    async fn collect_quiet(target: &mut mpsc::Receiver<MediaFrame>) -> Delivered {
        let mut delivered = Vec::new();
        while let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(300), target.recv()).await
        {
            delivered.push((
                frame.payload.to_vec(),
                frame.timestamp_rtp,
                frame.payload_type,
            ));
        }
        delivered
    }

    /// A gated stream input modelled on the in-process AI stream's: open,
    /// paused (discard) or stopped (closed), with a transition fence.
    struct TestGate {
        channel: mpsc::Sender<MediaFrame>,
        state: std::sync::atomic::AtomicU8,
        transition: tokio::sync::RwLock<()>,
        updates: watch::Sender<u8>,
    }

    impl TestGate {
        const OPEN: u8 = 0;
        const PAUSED: u8 = 1;
        const STOPPED: u8 = 2;

        fn new(channel: mpsc::Sender<MediaFrame>) -> Arc<Self> {
            Arc::new(Self {
                channel,
                state: std::sync::atomic::AtomicU8::new(Self::OPEN),
                transition: tokio::sync::RwLock::new(()),
                updates: watch::channel(Self::OPEN).0,
            })
        }

        async fn set(&self, state: u8) {
            let _transition = self.transition.write().await;
            self.state.store(state, Ordering::Release);
            self.updates.send_replace(state);
        }
    }

    impl GatedFrameInput for TestGate {
        fn channel(&self) -> &mpsc::Sender<MediaFrame> {
            &self.channel
        }

        fn admission(&self) -> GatedFrameAdmission {
            match self.state.load(Ordering::Acquire) {
                Self::OPEN => GatedFrameAdmission::Open,
                Self::PAUSED => GatedFrameAdmission::Discard,
                _ => GatedFrameAdmission::Closed,
            }
        }

        fn left_open(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            let mut updates = self.updates.subscribe();
            Box::pin(async move {
                while self.state.load(Ordering::Acquire) == Self::OPEN {
                    if updates.changed().await.is_err() {
                        return;
                    }
                }
            })
        }

        fn commit(&self, permit: mpsc::Permit<'_, MediaFrame>, frame: MediaFrame) -> bool {
            let Ok(_transition) = self.transition.try_read() else {
                return false;
            };
            if self.state.load(Ordering::Acquire) != Self::OPEN {
                return false;
            }
            permit.send(frame);
            true
        }
    }

    /// Add a route of the bridge's kind (behind a peer switch) or a plain
    /// managed route, to `target`.
    fn add_route(
        graph: &MediaGraphHandle,
        codec: CodecInfo,
        target: MediaSinkTarget,
        peer: bool,
    ) -> ManagedMediaRoute {
        if peer {
            graph
                .add_peer_sink_target(
                    codec,
                    target,
                    crate::bridge::peer_switch::PeerRouteTicket::initial(),
                )
                .unwrap()
        } else {
            graph
                .add_sink_internal(codec, target, false, None, true, false)
                .unwrap()
        }
    }

    /// A stream offering a plain sender and, optionally, a gated input and a
    /// peer queue.
    struct TargetChoiceStream {
        frames: mpsc::Sender<MediaFrame>,
        gated: Option<Arc<TestGate>>,
        peer: Option<mpsc::Sender<rvoip_core_traits::peer_media::PeerMediaFrame>>,
    }

    #[async_trait::async_trait]
    impl crate::stream::MediaStream for TargetChoiceStream {
        fn id(&self) -> StreamId {
            StreamId::from_string("strm_media_graph_target_choice")
        }

        fn kind(&self) -> StreamKind {
            StreamKind::Audio
        }

        fn codec(&self) -> CodecInfo {
            codec("pcmu", 8_000)
        }

        fn direction(&self) -> crate::connection::Direction {
            crate::connection::Direction::Outbound
        }

        fn frames_in(&self) -> mpsc::Receiver<MediaFrame> {
            mpsc::channel(1).1
        }

        fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
            self.frames.clone()
        }

        fn try_peer_frames_out(
            &self,
        ) -> Result<mpsc::Sender<rvoip_core_traits::peer_media::PeerMediaFrame>> {
            self.peer.clone().ok_or(RvoipError::NotImplemented(
                "MediaStream::try_peer_frames_out",
            ))
        }

        fn try_gated_frames_out(&self) -> Option<Arc<dyn GatedFrameInput>> {
            self.gated
                .clone()
                .map(|gate| gate as Arc<dyn GatedFrameInput>)
        }

        fn quality_snapshot(&self) -> crate::stream::QualitySnapshot {
            crate::stream::QualitySnapshot::default()
        }

        async fn close(self: Arc<Self>) -> Result<()> {
            Ok(())
        }
    }

    /// A route into a stream uses the stream's peer queue when it has one,
    /// else its gated input, else its plain sender.
    #[test]
    fn a_stream_target_prefers_its_peer_queue_then_its_gated_input() {
        let (frames, _frames_rx) = mpsc::channel(1);
        let (gate_tx, _gate_rx) = mpsc::channel(1);
        let gate = TestGate::new(gate_tx);
        let (peer, _peer_rx) = mpsc::channel(1);
        let plain = TargetChoiceStream {
            frames: frames.clone(),
            gated: None,
            peer: None,
        };
        assert!(matches!(
            MediaSinkTarget::for_stream(&plain),
            Ok(MediaSinkTarget::Legacy(_))
        ));
        let gated = TargetChoiceStream {
            frames: frames.clone(),
            gated: Some(Arc::clone(&gate)),
            peer: None,
        };
        assert!(matches!(
            MediaSinkTarget::for_stream(&gated),
            Ok(MediaSinkTarget::Gated(_))
        ));
        let both = TargetChoiceStream {
            frames,
            gated: Some(gate),
            peer: Some(peer),
        };
        assert!(matches!(
            MediaSinkTarget::for_stream(&both),
            Ok(MediaSinkTarget::Peer(_))
        ));
    }

    /// A stream's gated input receives exactly what a plain channel target
    /// receives (here transcoded caller audio, as for the in-process AI), and
    /// the route honours the gate: paused frames are accepted and discarded,
    /// audio flows again once it reopens, and a stopped gate ends the route
    /// as a closed channel does.
    #[tokio::test]
    async fn gated_target_receives_what_a_channel_target_receives_and_honours_its_gate() {
        let frames: Vec<MediaFrame> = (0..10u8)
            .map(|value| pcmu_audio(value, u32::from(value) * 160))
            .collect();
        for peer in [true, false] {
            let (source_tx, source_rx) = mpsc::channel(64);
            let graph =
                start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
            let (channel_tx, mut channel_rx) = mpsc::channel(64);
            let route = add_route(
                &graph,
                codec("pcm_s16le", 16_000),
                MediaSinkTarget::Legacy(channel_tx),
                peer,
            );
            route.wait_active().await.unwrap();
            for frame in frames.clone() {
                source_tx.send(frame).await.unwrap();
            }
            let reference = collect_quiet(&mut channel_rx).await;
            assert_eq!(reference.len(), 10);
            assert_eq!(route.delivered_frames(), 10);
            graph.shutdown_and_wait().await.unwrap();

            let (source_tx, source_rx) = mpsc::channel(64);
            let graph =
                start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
            let (gate_tx, mut gate_rx) = mpsc::channel(64);
            let gate = TestGate::new(gate_tx);
            let route = add_route(
                &graph,
                codec("pcm_s16le", 16_000),
                MediaSinkTarget::Gated(gate.clone()),
                peer,
            );
            route.wait_active().await.unwrap();
            for frame in frames.clone() {
                source_tx.send(frame).await.unwrap();
            }
            assert_eq!(collect_quiet(&mut gate_rx).await, reference, "peer={peer}");
            assert_eq!(route.delivered_frames(), 10);

            gate.set(TestGate::PAUSED).await;
            for value in 20..23u8 {
                source_tx
                    .send(pcmu_audio(value, u32::from(value) * 160))
                    .await
                    .unwrap();
            }
            wait_until(|| route.delivered_frames() == 13).await;
            assert!(
                collect_quiet(&mut gate_rx).await.is_empty(),
                "paused frames crossed"
            );

            gate.set(TestGate::OPEN).await;
            source_tx.send(pcmu_audio(30, 30 * 160)).await.unwrap();
            assert_eq!(collect_quiet(&mut gate_rx).await.len(), 1);
            assert_eq!(route.delivered_frames(), 14);

            gate.set(TestGate::STOPPED).await;
            assert!(MediaSinkTarget::Gated(gate.clone()).is_closed());
            source_tx.send(pcmu_audio(31, 31 * 160)).await.unwrap();
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), route.status().wait_terminal())
                    .await
                    .expect("route terminal"),
                MediaGraphRouteTerminalReason::TargetClosed
            );
            assert_eq!(route.delivered_frames(), 14);
            graph.shutdown_and_wait().await.unwrap();
        }
    }

    /// A frame waiting for room in a gated input is discarded (and counted as
    /// accepted) once the gate pauses, exactly as the stream's input pump
    /// would discard it. It never crosses later.
    #[tokio::test]
    async fn gated_target_discards_a_frame_whose_gate_pauses_while_it_waits() {
        for peer in [true, false] {
            let (source_tx, source_rx) = mpsc::channel(8);
            let graph =
                start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
            let (gate_tx, mut gate_rx) = mpsc::channel(1);
            gate_tx.try_send(frame(0xEE)).unwrap();
            let gate = TestGate::new(gate_tx);
            let route = add_route(
                &graph,
                codec("pcmu", 8_000),
                MediaSinkTarget::Gated(gate.clone()),
                peer,
            );
            route.wait_active().await.unwrap();
            source_tx.send(frame(1)).await.unwrap();
            wait_until(|| graph.latest_snapshot().sink_offers >= 1).await;
            gate.set(TestGate::PAUSED).await;
            wait_until(|| route.delivered_frames() == 1).await;
            assert_eq!(gate_rx.recv().await.unwrap().payload[0], 0xEE);
            assert!(
                collect_quiet(&mut gate_rx).await.is_empty(),
                "a frame crossed after its gate paused (peer={peer})"
            );
            graph.shutdown_and_wait().await.unwrap();
        }
    }

    /// Barge-in: a flush discards exactly the same queued frames whether the
    /// route ends in a plain channel or a gated input, and audio after the
    /// flush flows the same way.
    #[tokio::test]
    async fn flush_discards_the_same_frames_for_a_gated_target() {
        let policy = MediaGraphPolicy {
            sink_queue_frames: 50,
            ..MediaGraphPolicy::default()
        };
        let mut outcomes = Vec::new();
        for gated in [false, true] {
            let (source_tx, source_rx) = mpsc::channel(64);
            let graph = start_media_graph(source_rx, codec("pcmu", 8_000), policy.clone()).unwrap();
            // A consumer that is not reading yet, so frames back up.
            let (target_tx, mut target_rx) = mpsc::channel(1);
            let target = if gated {
                MediaSinkTarget::Gated(TestGate::new(target_tx))
            } else {
                MediaSinkTarget::Legacy(target_tx)
            };
            let route = add_route(&graph, codec("pcm_s16le", 16_000), target, true);
            route.wait_active().await.unwrap();
            for value in 0..20u8 {
                source_tx
                    .send(pcmu_audio(value, u32::from(value) * 160))
                    .await
                    .unwrap();
            }
            // One frame sits in the target, the delivery task holds the next
            // one while it waits for room, and the rest are queued.
            tokio::time::timeout(Duration::from_secs(2), async {
                while graph.snapshot().await.sinks[0].queue_depth != 18 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("queue settled");
            let flushed = graph.flush_sinks_and_wait().await.expect("flush");
            source_tx.send(pcmu_audio(99, 99 * 160)).await.unwrap();
            let delivered = collect_quiet(&mut target_rx).await;
            outcomes.push((flushed, delivered, route.delivered_frames()));
            graph.shutdown_and_wait().await.unwrap();
        }
        assert_eq!(outcomes[0].0, 18);
        assert_eq!(
            outcomes[0].1.len(),
            3,
            "the target, in-flight and fresh frames"
        );
        assert_eq!(outcomes[1], outcomes[0]);
    }

    /// The direct resample used for a rate-only change produces exactly what
    /// the format converter produces, frame after frame (the resampler keeps
    /// state across frames).
    #[test]
    fn rate_conversion_is_bit_identical_to_the_format_converter() {
        let pcm = codec("pcm_s16le", 16_000);
        let pcmu = codec("pcmu", 8_000);
        let pcma = codec("pcma", 8_000);
        let caller = |value: u8| pcmu_audio(value, u32::from(value) * 160);
        let agent = |value: u8| pcm16_audio(value, u32::from(value) * 320);
        for (source, source_pt, target, target_pt, make) in [
            (
                &pcmu,
                0u8,
                &pcm,
                PCM_S16LE,
                &caller as &dyn Fn(u8) -> MediaFrame,
            ),
            (&pcma, 8u8, &pcm, PCM_S16LE, &caller),
            (&pcm, PCM_S16LE, &pcmu, 0u8, &agent),
            (&pcm, PCM_S16LE, &pcma, 8u8, &agent),
        ] {
            let mut session =
                ConfiguredTranscodingSession::new(source, source_pt, target, target_pt).unwrap();
            let mut decoder = create_configured_codec(source, source_pt).unwrap();
            let mut encoder = create_configured_codec(target, target_pt).unwrap();
            let mut converter = FormatConverter::new();
            let params =
                ConversionParams::new(SampleRate::from_hz(target.clock_rate_hz).unwrap(), 1);
            for value in 0..25u8 {
                let frame = make(value);
                let decoded = decoder.decode(&frame.payload).unwrap();
                let converted = converter.convert_frame(&decoded, &params).unwrap();
                assert!(converted.was_converted);
                let expected = encoder.encode(&converted.frame).unwrap();
                let got = session
                    .transcode(&frame.payload, frame.timestamp_rtp)
                    .unwrap();
                assert_eq!(got.len(), 1);
                assert_eq!(
                    got[0].payload, expected,
                    "{}->{} frame {value} differs from the converter",
                    source.name, target.name
                );
                assert_eq!(got[0].timestamp_rtp, frame.timestamp_rtp);
            }
        }
    }

    #[derive(Default)]
    struct CountingRecorder {
        counters: Arc<Mutex<HashMap<String, Arc<AtomicU64>>>>,
    }

    struct RecordedCounter(Arc<AtomicU64>);

    impl metrics::CounterFn for RecordedCounter {
        fn increment(&self, value: u64) {
            self.0.fetch_add(value, Ordering::Relaxed);
        }

        fn absolute(&self, value: u64) {
            self.0.store(value, Ordering::Relaxed);
        }
    }

    impl CountingRecorder {
        fn value(&self, key: &str) -> u64 {
            self.counters
                .lock()
                .unwrap()
                .get(key)
                .map_or(0, |counter| counter.load(Ordering::Relaxed))
        }
    }

    impl metrics::Recorder for CountingRecorder {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }

        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            let mut name = key.name().to_string();
            for label in key.labels() {
                name.push_str(&format!("{{{}={}}}", label.key(), label.value()));
            }
            let counter = Arc::clone(self.counters.lock().unwrap().entry(name).or_default());
            metrics::Counter::from_arc(Arc::new(RecordedCounter(counter)))
        }

        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }

        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    /// The per-frame counters, resolved once per graph and per codec group,
    /// still count every source frame, sink offer and transcode under the
    /// same names and labels.
    #[test]
    fn per_frame_counters_count_every_frame_under_the_same_names() {
        let recorder = CountingRecorder::default();
        let target_pt = metrics::with_local_recorder(&recorder, || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let (source_tx, source_rx) = mpsc::channel(16);
                let graph =
                    start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
                let (target_tx, mut target_rx) = mpsc::channel(16);
                let route = graph
                    .add_managed_sink(codec("pcm_s16le", 16_000), target_tx)
                    .unwrap();
                route.wait_active().await.unwrap();
                for value in 0..5u8 {
                    source_tx
                        .send(pcmu_audio(value, u32::from(value) * 160))
                        .await
                        .unwrap();
                }
                for _ in 0..5 {
                    target_rx.recv().await.unwrap();
                }
                let target_pt = graph.snapshot().await.codec_groups[0].target_payload_type;
                graph.shutdown_and_wait().await.unwrap();
                target_pt
            })
        });
        assert_eq!(recorder.value("rvoip_media_graph_source_frames_total"), 5);
        assert_eq!(recorder.value("rvoip_media_graph_frames_total"), 5);
        assert_eq!(
            recorder.value(&format!(
                "rvoip_media_graph_transcodes_total{{target_payload_type={target_pt}}}"
            )),
            5
        );
    }

    // ---- Placement on a media lane (`start_media_graph_on`) ----

    const TEST_LANE_THREAD: &str = "rvoip-test-media-lane";

    /// A current-thread runtime on its own named thread, standing in for a
    /// stream's media lane.
    struct TestLane {
        handle: tokio::runtime::Handle,
        stop: Option<oneshot::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl TestLane {
        fn start() -> Self {
            let (handle_tx, handle_rx) = std::sync::mpsc::channel();
            let (stop_tx, stop_rx) = oneshot::channel::<()>();
            let thread = std::thread::Builder::new()
                .name(TEST_LANE_THREAD.to_string())
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("lane runtime");
                    handle_tx
                        .send(runtime.handle().clone())
                        .expect("lane handle");
                    runtime.block_on(async move {
                        let _ = stop_rx.await;
                    });
                })
                .expect("lane thread");
            let handle = handle_rx.recv().expect("lane started");
            Self {
                handle,
                stop: Some(stop_tx),
                thread: Some(thread),
            }
        }

        /// Stop the lane, as at process shutdown, and wait for its thread.
        fn stop(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for TestLane {
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// Where a frame was written into its target from.
    #[derive(Clone, Debug)]
    struct Landing {
        runtime: tokio::runtime::Id,
        thread: Option<String>,
        task: Option<tokio::task::Id>,
    }

    impl Landing {
        fn here() -> Self {
            Self {
                runtime: tokio::runtime::Handle::current().id(),
                thread: std::thread::current().name().map(str::to_owned),
                task: tokio::task::try_id(),
            }
        }
    }

    /// An always-open gated input that records where each frame was
    /// committed from.
    struct LandingProbe {
        channel: mpsc::Sender<MediaFrame>,
        landings: Mutex<Vec<Landing>>,
    }

    impl LandingProbe {
        fn new(channel: mpsc::Sender<MediaFrame>) -> Arc<Self> {
            Arc::new(Self {
                channel,
                landings: Mutex::new(Vec::new()),
            })
        }

        fn landings(&self) -> Vec<Landing> {
            self.landings.lock().unwrap().clone()
        }
    }

    impl GatedFrameInput for LandingProbe {
        fn channel(&self) -> &mpsc::Sender<MediaFrame> {
            &self.channel
        }

        fn admission(&self) -> GatedFrameAdmission {
            if self.channel.is_closed() {
                GatedFrameAdmission::Closed
            } else {
                GatedFrameAdmission::Open
            }
        }

        fn left_open(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(std::future::pending())
        }

        fn commit(&self, permit: mpsc::Permit<'_, MediaFrame>, frame: MediaFrame) -> bool {
            self.landings.lock().unwrap().push(Landing::here());
            permit.send(frame);
            true
        }
    }

    /// A placed graph's routes write into their targets from the lane, for
    /// plain and peer-switched routes alike; an unplaced graph's from the
    /// caller's runtime.
    #[tokio::test]
    async fn a_graph_on_a_media_lane_runs_its_deliveries_on_the_lane() {
        let lane = TestLane::start();
        let caller = tokio::runtime::Handle::current().id();
        for placed in [false, true] {
            for peer in [false, true] {
                let (source_tx, source_rx) = mpsc::channel(16);
                let graph = start_media_graph_on(
                    source_rx,
                    codec("pcmu", 8_000),
                    Default::default(),
                    placed.then_some(&lane.handle),
                )
                .unwrap();
                let (probe_tx, mut probe_rx) = mpsc::channel(16);
                let probe = LandingProbe::new(probe_tx);
                let route = add_route(
                    &graph,
                    codec("pcmu", 8_000),
                    MediaSinkTarget::Gated(probe.clone()),
                    peer,
                );
                route.wait_active().await.unwrap();
                for value in 1..=5u8 {
                    source_tx.send(frame(value)).await.unwrap();
                }
                assert_eq!(collect_quiet(&mut probe_rx).await.len(), 5);
                let landings = probe.landings();
                assert_eq!(landings.len(), 5);
                for landing in landings {
                    if placed {
                        assert_eq!(landing.runtime, lane.handle.id(), "peer={peer}");
                        assert_eq!(landing.thread.as_deref(), Some(TEST_LANE_THREAD));
                    } else {
                        assert_eq!(landing.runtime, caller, "peer={peer}");
                        assert_ne!(landing.thread.as_deref(), Some(TEST_LANE_THREAD));
                    }
                }
                graph.shutdown_and_wait().await.unwrap();
            }
        }
    }

    async fn route_through_graph(
        runtime: Option<&tokio::runtime::Handle>,
        source_codec: CodecInfo,
        sink_codec: CodecInfo,
        frames: Vec<MediaFrame>,
    ) -> Delivered {
        let (source_tx, source_rx) = mpsc::channel(64);
        let graph =
            start_media_graph_on(source_rx, source_codec, Default::default(), runtime).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(64);
        let route = graph.add_managed_sink(sink_codec, target_tx).unwrap();
        route.wait_active().await.unwrap();
        // Fewer frames than the sink queue and the target hold: nothing can
        // be dropped whatever the relative speed of the two threads.
        for frame in frames {
            source_tx.send(frame).await.unwrap();
        }
        let delivered = collect_quiet(&mut target_rx).await;
        assert_eq!(route.delivered_frames(), delivered.len() as u64);
        graph.shutdown_and_wait().await.unwrap();
        delivered
    }

    /// Caller audio to an AI (8 kHz G.711 up to 16 kHz PCM) and AI audio to
    /// the caller (down again), each with a timestamp gap: a graph on a
    /// media lane delivers exactly what the same graph delivers on the
    /// caller's runtime.
    #[tokio::test]
    async fn graph_on_a_media_lane_delivers_what_the_callers_runtime_delivers() {
        let lane = TestLane::start();
        let rx: Vec<MediaFrame> = (0..12u8)
            .map(|value| {
                let gap = if value >= 6 { 4_000 } else { 0 };
                pcmu_audio(value, u32::from(value) * 160 + gap)
            })
            .collect();
        let tx: Vec<MediaFrame> = (0..12u8)
            .map(|value| {
                let gap = if value >= 6 { 8_000 } else { 0 };
                pcm16_audio(value, u32::from(value) * 320 + gap)
            })
            .collect();
        for (source_codec, sink_codec, frames) in [
            (codec("pcmu", 8_000), codec("pcm_s16le", 16_000), rx),
            (codec("pcm_s16le", 16_000), codec("pcmu", 8_000), tx),
        ] {
            let here = route_through_graph(
                None,
                source_codec.clone(),
                sink_codec.clone(),
                frames.clone(),
            )
            .await;
            let there =
                route_through_graph(Some(&lane.handle), source_codec, sink_codec, frames).await;
            assert_eq!(here.len(), 12, "the transcoded route lost frames");
            assert_eq!(here, there, "placement changed what the sink received");
        }
    }

    /// Barge-in on a lane graph, queued or inline: a flush discards exactly
    /// the queued frames, only the oldest frames escape it, in order, and
    /// audio flows after it.
    #[tokio::test]
    async fn flush_on_a_media_lane_discards_exactly_the_queued_frames() {
        let lane = TestLane::start();
        for (runtime, inline) in [
            (None, false),
            (Some(&lane.handle), false),
            (Some(&lane.handle), true),
        ] {
            let (source_tx, source_rx) = mpsc::channel(16);
            let graph = start_placed(
                source_rx,
                codec("pcmu", 8_000),
                Default::default(),
                runtime,
                inline,
            );
            // A one-slot target nobody reads yet: the delivery task delivers
            // at most one frame and holds at most one more; the rest queue.
            let (target_tx, mut target_rx) = mpsc::channel(1);
            let route = graph
                .add_managed_sink(codec("pcmu", 8_000), target_tx)
                .unwrap();
            route.wait_active().await.unwrap();
            for value in 1..=6u8 {
                source_tx.send(frame(value)).await.unwrap();
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                while graph.snapshot().await.source_frames < 6 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("graph did not take the frames");
            let dropped = graph.flush_sinks_and_wait().await.unwrap();
            source_tx.send(frame(7)).await.unwrap();
            let mut received = Vec::new();
            while let Ok(Some(frame)) =
                tokio::time::timeout(Duration::from_millis(300), target_rx.recv()).await
            {
                received.push(frame.payload[0]);
            }
            assert_eq!(received.last(), Some(&7), "post-flush audio still flows");
            let before_flush = &received[..received.len() - 1];
            assert!(
                before_flush
                    .iter()
                    .copied()
                    .eq(1..=before_flush.len() as u8),
                "only the oldest frames escape a flush, in order: {received:?}"
            );
            assert_eq!(
                before_flush.len() + dropped,
                6,
                "every frame is delivered or flushed"
            );
            graph.shutdown_and_wait().await.unwrap();
        }
    }

    /// A lane graph tears down like any other when its source closes, and
    /// still converges, with its routes terminated, when the lane itself
    /// stops under it.
    #[tokio::test]
    async fn a_graph_on_a_media_lane_tears_down_like_any_other() {
        let mut lane = TestLane::start();
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph_on(
            source_rx,
            codec("pcmu", 8_000),
            Default::default(),
            Some(&lane.handle),
        )
        .unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(4);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        route.wait_active().await.unwrap();
        source_tx.send(frame(1)).await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(2), target_rx.recv())
            .await
            .expect("lane graph delivered")
            .expect("target open");
        assert_eq!(first.payload[0], 1);
        drop(source_tx);
        assert_eq!(
            graph.wait_closed().await.unwrap(),
            MediaGraphSourceState::Closed
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), route.status().wait_terminal())
                .await
                .expect("route terminal"),
            MediaGraphRouteTerminalReason::SourceClosed
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(2), target_rx.recv())
                .await
                .expect("target released")
                .is_none(),
            "the delivery task released its target"
        );

        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph_on(
            source_rx,
            codec("pcmu", 8_000),
            Default::default(),
            Some(&lane.handle),
        )
        .unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(4);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        route.wait_active().await.unwrap();
        lane.stop();
        assert!(
            tokio::time::timeout(Duration::from_secs(7), graph.wait_closed())
                .await
                .is_ok(),
            "teardown converges after the lane stopped"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), route.status().wait_terminal())
                .await
                .expect("route terminal"),
            MediaGraphRouteTerminalReason::GraphAborted
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(2), target_rx.recv())
                .await
                .expect("target released")
                .is_none()
        );
        drop(source_tx);
    }

    // ---- Lane-inline delivery ----

    fn start_placed(
        source: mpsc::Receiver<MediaFrame>,
        source_codec: CodecInfo,
        policy: MediaGraphPolicy,
        runtime: Option<&tokio::runtime::Handle>,
        inline: bool,
    ) -> MediaGraphHandle {
        start_media_graph_placed(
            source,
            source_codec,
            policy,
            MEDIA_GRAPH_ACTIVITY_OBSERVATION_INTERVAL,
            runtime,
            inline,
        )
        .unwrap()
    }

    /// Route `frames` through a graph on `lane` to a plain route, a
    /// peer-switched route (a bridge's kind) and a peer-switched gated input
    /// (an in-process AI behind a bridge). Returns what each received and
    /// the delivery accounting.
    async fn route_three_ways(
        lane: &tokio::runtime::Handle,
        inline: bool,
        source_codec: CodecInfo,
        sink_codec: CodecInfo,
        frames: Vec<MediaFrame>,
    ) -> (Delivered, Delivered, Delivered, u64) {
        let (source_tx, source_rx) = mpsc::channel(64);
        let graph = start_placed(
            source_rx,
            source_codec,
            Default::default(),
            Some(lane),
            inline,
        );
        let (plain_tx, mut plain_rx) = mpsc::channel(64);
        let plain = add_route(
            &graph,
            sink_codec.clone(),
            MediaSinkTarget::Legacy(plain_tx),
            false,
        );
        let (peer_tx, mut peer_rx) = mpsc::channel(64);
        let peer = add_route(
            &graph,
            sink_codec.clone(),
            MediaSinkTarget::Legacy(peer_tx),
            true,
        );
        let (gated_tx, mut gated_rx) = mpsc::channel(64);
        let gated = add_route(
            &graph,
            sink_codec,
            MediaSinkTarget::Gated(TestGate::new(gated_tx)),
            true,
        );
        for route in [&plain, &peer, &gated] {
            route.wait_active().await.unwrap();
        }
        // Fewer frames than any queue or channel: nothing can be dropped.
        for frame in frames {
            source_tx.send(frame).await.unwrap();
        }
        let plain_got = collect_quiet(&mut plain_rx).await;
        let peer_got = collect_quiet(&mut peer_rx).await;
        let gated_got = collect_quiet(&mut gated_rx).await;
        let delivered =
            plain.delivered_frames() + peer.delivered_frames() + gated.delivered_frames();
        assert_eq!(graph.snapshot().await.dropped_frames, 0);
        graph.shutdown_and_wait().await.unwrap();
        (plain_got, peer_got, gated_got, delivered)
    }

    /// Caller audio to an AI and AI audio to the caller, each with a
    /// timestamp gap: an inline lane graph delivers exactly what the queued
    /// lane graph delivers, to every kind of route, with the same accounting.
    #[tokio::test]
    async fn inline_lane_graph_delivers_exactly_what_the_queued_graph_delivers() {
        let lane = TestLane::start();
        let rx: Vec<MediaFrame> = (0..12u8)
            .map(|value| {
                let gap = if value >= 6 { 4_000 } else { 0 };
                pcmu_audio(value, u32::from(value) * 160 + gap)
            })
            .collect();
        let tx: Vec<MediaFrame> = (0..12u8)
            .map(|value| {
                let gap = if value >= 6 { 8_000 } else { 0 };
                pcm16_audio(value, u32::from(value) * 320 + gap)
            })
            .collect();
        for (source_codec, sink_codec, frames) in [
            (codec("pcmu", 8_000), codec("pcm_s16le", 16_000), rx),
            (codec("pcm_s16le", 16_000), codec("pcmu", 8_000), tx),
        ] {
            let queued = route_three_ways(
                &lane.handle,
                false,
                source_codec.clone(),
                sink_codec.clone(),
                frames.clone(),
            )
            .await;
            let inline =
                route_three_ways(&lane.handle, true, source_codec, sink_codec, frames).await;
            assert_eq!(queued.0.len(), 12, "every frame reached the plain route");
            assert_eq!(queued.0, queued.1, "both route kinds got the same frames");
            assert_eq!(queued.0, queued.2, "the gated input got the same frames");
            assert_eq!(
                inline.0, queued.0,
                "inline delivery changed the plain route"
            );
            assert_eq!(inline.1, queued.1, "inline delivery changed the peer route");
            assert_eq!(
                inline.2, queued.2,
                "inline delivery changed the gated input"
            );
            assert_eq!(inline.3, queued.3, "delivery accounting differs");
            assert_eq!(inline.3, 36);
        }
    }

    /// With room in the target, a lane-inline graph's actor writes every
    /// frame into the target itself, on the lane; a queued lane graph's
    /// delivery task does it, on the same lane.
    #[tokio::test]
    async fn inline_delivery_runs_in_the_graph_actor_on_the_lane() {
        let lane = TestLane::start();
        for inline in [false, true] {
            for peer in [false, true] {
                let (source_tx, source_rx) = mpsc::channel(16);
                let graph = start_placed(
                    source_rx,
                    codec("pcmu", 8_000),
                    Default::default(),
                    Some(&lane.handle),
                    inline,
                );
                let actor = graph.abort_handle().id();
                let (probe_tx, mut probe_rx) = mpsc::channel(16);
                let probe = LandingProbe::new(probe_tx);
                let route = add_route(
                    &graph,
                    codec("pcmu", 8_000),
                    MediaSinkTarget::Gated(probe.clone()),
                    peer,
                );
                route.wait_active().await.unwrap();
                for value in 1..=5u8 {
                    source_tx.send(frame(value)).await.unwrap();
                }
                assert_eq!(collect_quiet(&mut probe_rx).await.len(), 5);
                assert_eq!(route.delivered_frames(), 5);
                let landings = probe.landings();
                assert_eq!(landings.len(), 5);
                for landing in landings {
                    assert_eq!(landing.runtime, lane.handle.id());
                    assert_eq!(landing.thread.as_deref(), Some(TEST_LANE_THREAD));
                    assert!(landing.task.is_some());
                    assert_eq!(
                        landing.task == Some(actor),
                        inline,
                        "inline={inline} peer={peer}: written from {landing:?}, actor {actor:?}"
                    );
                }
                graph.shutdown_and_wait().await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn inline_delivery_keeps_order_when_the_target_fills_and_drains() {
        let lane = TestLane::start();
        let (source_tx, source_rx) = mpsc::channel(64);
        let graph = start_placed(
            source_rx,
            codec("pcmu", 8_000),
            Default::default(),
            Some(&lane.handle),
            true,
        );
        // Two slots nobody reads yet: two frames go inline, the rest queue
        // behind them (the default queue holds 25), then inline resumes.
        let (target_tx, mut target_rx) = mpsc::channel(2);
        let route = graph
            .add_managed_sink(codec("pcmu", 8_000), target_tx)
            .unwrap();
        route.wait_active().await.unwrap();
        for value in 1..=12u8 {
            source_tx.send(frame(value)).await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while graph.snapshot().await.source_frames < 12 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("graph took the frames");
        let mut received = Vec::new();
        for _ in 0..12 {
            let frame = tokio::time::timeout(Duration::from_secs(2), target_rx.recv())
                .await
                .expect("frame delivered")
                .expect("target open");
            received.push(frame.payload[0]);
        }
        // Inline again once the queue drained, still in order.
        for value in 13..=20u8 {
            source_tx.send(frame(value)).await.unwrap();
            let frame = tokio::time::timeout(Duration::from_secs(2), target_rx.recv())
                .await
                .expect("frame delivered")
                .expect("target open");
            received.push(frame.payload[0]);
        }
        assert_eq!(
            received,
            (1..=20u8).collect::<Vec<_>>(),
            "order or completeness changed"
        );
        // The delivery counter advances after the target accepts a frame, on
        // the lane thread, so the last frame can reach this receiver first.
        wait_until(|| route.delivered_frames() >= 20).await;
        assert_eq!(graph.snapshot().await.dropped_frames, 0);
        assert_eq!(route.delivered_frames(), 20);
        graph.shutdown_and_wait().await.unwrap();
        assert_eq!(route.delivered_frames(), 20, "a frame was counted twice");
        assert!(target_rx.try_recv().is_err(), "a frame was delivered twice");
    }

    /// No extra latency: on one current-thread runtime the inline path needs
    /// no more scheduler turns than the queued path from source send to
    /// target receipt (it skips the delivery task's turn).
    #[tokio::test(flavor = "current_thread")]
    async fn inline_delivery_adds_no_scheduler_turns() {
        let mut turns = Vec::new();
        for inline in [false, true] {
            let (source_tx, source_rx) = mpsc::channel(8);
            let graph = start_placed(
                source_rx,
                codec("pcmu", 8_000),
                Default::default(),
                None,
                inline,
            );
            let (target_tx, mut target_rx) = mpsc::channel(8);
            let route = graph
                .add_managed_sink(codec("pcmu", 8_000), target_tx)
                .unwrap();
            route.wait_active().await.unwrap();
            let mut samples = Vec::new();
            for value in 1..=5u8 {
                source_tx.send(frame(value)).await.unwrap();
                let mut yields = 0u32;
                loop {
                    match target_rx.try_recv() {
                        Ok(frame) => {
                            assert_eq!(frame.payload[0], value);
                            break;
                        }
                        Err(_) => {
                            yields += 1;
                            assert!(yields < 10_000, "frame never arrived");
                            tokio::task::yield_now().await;
                        }
                    }
                }
                samples.push(yields);
            }
            turns.push(samples.into_iter().max().unwrap_or(0));
            graph.shutdown_and_wait().await.unwrap();
        }
        assert!(
            turns[1] <= turns[0],
            "inline delivery took more scheduler turns ({}) than the queued path ({})",
            turns[1],
            turns[0]
        );
    }

    /// Open, paused (hold), reopened and stopped gate, through one route.
    /// Returns what crossed and the delivery count after each phase.
    async fn gate_scenario(
        lane: Option<&tokio::runtime::Handle>,
        inline: bool,
        peer: bool,
    ) -> (Delivered, Vec<u64>, MediaGraphRouteTerminalReason) {
        let (source_tx, source_rx) = mpsc::channel(64);
        let graph = start_placed(
            source_rx,
            codec("pcmu", 8_000),
            Default::default(),
            lane,
            inline,
        );
        let (gate_tx, mut gate_rx) = mpsc::channel(64);
        let gate = TestGate::new(gate_tx);
        let route = add_route(
            &graph,
            codec("pcm_s16le", 16_000),
            MediaSinkTarget::Gated(gate.clone()),
            peer,
        );
        route.wait_active().await.unwrap();
        let mut crossed = Vec::new();
        let mut counts = Vec::new();
        for value in 0..10u8 {
            source_tx
                .send(pcmu_audio(value, u32::from(value) * 160))
                .await
                .unwrap();
        }
        crossed.extend(collect_quiet(&mut gate_rx).await);
        counts.push(route.delivered_frames());

        gate.set(TestGate::PAUSED).await;
        for value in 20..23u8 {
            source_tx
                .send(pcmu_audio(value, u32::from(value) * 160))
                .await
                .unwrap();
        }
        wait_until(|| route.delivered_frames() == 13).await;
        crossed.extend(collect_quiet(&mut gate_rx).await);
        counts.push(route.delivered_frames());

        gate.set(TestGate::OPEN).await;
        source_tx.send(pcmu_audio(30, 30 * 160)).await.unwrap();
        crossed.extend(collect_quiet(&mut gate_rx).await);
        counts.push(route.delivered_frames());

        gate.set(TestGate::STOPPED).await;
        source_tx.send(pcmu_audio(31, 31 * 160)).await.unwrap();
        let terminal = tokio::time::timeout(Duration::from_secs(2), route.status().wait_terminal())
            .await
            .expect("route terminal");
        counts.push(route.delivered_frames());
        graph.shutdown_and_wait().await.unwrap();
        (crossed, counts, terminal)
    }

    /// The AI's input gate makes the same decisions inline on a lane as
    /// through the queued path: the same frames cross while open, held audio
    /// is taken and discarded, audio flows again after resume, and a stopped
    /// gate ends the route.
    #[tokio::test]
    async fn inline_gated_delivery_makes_the_same_gate_decisions() {
        let lane = TestLane::start();
        for peer in [false, true] {
            let queued = gate_scenario(None, false, peer).await;
            assert_eq!(queued.0.len(), 11, "peer={peer}");
            assert_eq!(queued.1, vec![10, 13, 14, 14], "peer={peer}");
            assert_eq!(queued.2, MediaGraphRouteTerminalReason::TargetClosed);
            let inline = gate_scenario(Some(&lane.handle), true, peer).await;
            assert_eq!(inline, queued, "peer={peer}");
        }
    }

    /// A peer-switch commit fences an inline route exactly as a queued one:
    /// once a successor owns delivery, the retired generation delivers and
    /// counts nothing more.
    #[tokio::test]
    async fn inline_delivery_honours_a_peer_switch_commit() {
        let lane = TestLane::start();
        let mut outcomes = Vec::new();
        for inline in [false, true] {
            let (source_tx, source_rx) = mpsc::channel(16);
            let graph = start_placed(
                source_rx,
                codec("pcmu", 8_000),
                Default::default(),
                Some(&lane.handle),
                inline,
            );
            let ticket = crate::bridge::peer_switch::PeerRouteTicket::initial();
            let (target_tx, mut target_rx) = mpsc::channel(16);
            let route = graph
                .add_peer_sink_target(
                    codec("pcmu", 8_000),
                    MediaSinkTarget::Legacy(target_tx),
                    ticket.clone(),
                )
                .unwrap();
            route.wait_active().await.unwrap();
            for value in 1..=3u8 {
                source_tx.send(frame(value)).await.unwrap();
            }
            let before = collect_quiet(&mut target_rx).await;
            let successor = ticket.stage().expect("stage");
            let quiesced = ticket.quiesce().await.expect("quiesce");
            assert!(successor.commit_from(&ticket));
            drop(quiesced);
            for value in 4..=6u8 {
                source_tx.send(frame(value)).await.unwrap();
            }
            wait_until(|| graph.latest_snapshot().source_frames == 6).await;
            let after = collect_quiet(&mut target_rx).await;
            let offers = graph.snapshot().await.sink_offers;
            outcomes.push((before, after, route.delivered_frames(), offers));
            graph.shutdown_and_wait().await.unwrap();
        }
        assert_eq!(outcomes[0].0.len(), 3);
        assert!(outcomes[0].1.is_empty(), "a retired generation delivered");
        assert_eq!(outcomes[0].2, 3);
        assert_eq!(
            outcomes[1], outcomes[0],
            "inline delivery changed the fence"
        );
    }

    /// Teardown of a lane graph, queued or inline, awaits the actor and its
    /// delivery tasks: a waiter on another runtime is polled a handful of
    /// times while the lane is busy, never in a `yield_now` loop.
    #[tokio::test]
    async fn lane_graph_teardown_awaits_without_spinning() {
        for inline in [false, true] {
            let lane = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("lane runtime");
            let (source_tx, source_rx) = mpsc::channel(4);
            let graph = start_placed(
                source_rx,
                codec("pcmu", 8_000),
                Default::default(),
                Some(lane.handle()),
                inline,
            );
            let (target_tx, _target_rx) = mpsc::channel(1);
            let route = graph
                .add_managed_sink(codec("pcmu", 8_000), target_tx)
                .unwrap();
            route.wait_active().await.unwrap();
            // Fill the target so the delivery task is parked in a send.
            for value in 1..=3u8 {
                source_tx.send(frame(value)).await.unwrap();
            }
            let (blocked_tx, blocked_rx) = std::sync::mpsc::channel();
            lane.spawn(async move {
                blocked_tx.send(()).expect("signal");
                std::thread::sleep(Duration::from_millis(60));
            });
            blocked_rx.recv().expect("lane is blocked");
            let polls = Arc::new(AtomicUsize::new(0));
            let waiting = Polls {
                inner: Box::pin(graph.shutdown_and_wait()),
                polls: Arc::clone(&polls),
            };
            assert_eq!(waiting.await.unwrap(), MediaGraphSourceState::Shutdown);
            let polls = polls.load(Ordering::Relaxed);
            assert!(
                polls <= 16,
                "teardown was polled {polls} times (inline={inline})"
            );
            assert!(graph.abort_handle().is_finished());
            drop(route);
            drop(source_tx);
            lane.shutdown_background();
        }
    }

    fn telephone_event(payload_type: u8) -> Option<TelephoneEventFormat> {
        Some(TelephoneEventFormat {
            payload_type,
            clock_rate: 8_000,
        })
    }

    fn dtmf_frame(payload_type: u8) -> MediaFrame {
        let mut frame = frame_at_pt(0, 8_000, payload_type);
        frame.payload = Bytes::from_static(&[0x05, 0x0A, 0x00, 0xA0]);
        frame
    }

    async fn recv_routed(rx: &mut mpsc::Receiver<MediaFrame>) -> MediaFrame {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("routed frame")
            .expect("sink channel open")
    }

    /// Passed through as telephone-event: same bytes, same label.
    fn assert_passed_through(received: &MediaFrame, sent: &MediaFrame) {
        assert_eq!(received.payload, sent.payload);
        assert_eq!(received.payload_type, sent.payload_type);
    }

    /// Routed as the PCMU source's media into a PCMA sink: transcoded and
    /// labelled with the sink's payload type.
    fn assert_transcoded_to_pcma(received: &MediaFrame, sent: &MediaFrame) {
        assert_eq!(received.payload_type, Some(8));
        assert_ne!(received.payload, sent.payload, "media must be transcoded");
    }

    /// Telephone-event negotiated on 101, the common carrier case: 101 passes
    /// through untranscoded, and audio is transcoded.
    #[tokio::test]
    async fn negotiated_telephone_event_101_passes_through() {
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        graph
            .set_source_telephone_event(telephone_event(101))
            .await
            .unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(4);
        graph.add_sink(codec("pcma", 8_000), target_tx).unwrap();
        graph.snapshot().await;

        let dtmf = dtmf_frame(101);
        source_tx.send(dtmf.clone()).await.unwrap();
        assert_passed_through(&recv_routed(&mut target_rx).await, &dtmf);
        let audio = frame_at_pt(0x7f, 160, 0);
        source_tx.send(audio.clone()).await.unwrap();
        assert_transcoded_to_pcma(&recv_routed(&mut target_rx).await, &audio);
        graph.shutdown_and_wait().await.unwrap();
    }

    /// Telephone-event negotiated on 96: 96 passes through as DTMF, and a
    /// frame on 101 is the source codec's media.
    #[tokio::test]
    async fn negotiated_telephone_event_96_passes_96_and_routes_101_as_media() {
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        graph
            .set_source_telephone_event(telephone_event(96))
            .await
            .unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(4);
        graph.add_sink(codec("pcma", 8_000), target_tx).unwrap();
        graph.snapshot().await;

        let dtmf = dtmf_frame(96);
        source_tx.send(dtmf.clone()).await.unwrap();
        assert_passed_through(&recv_routed(&mut target_rx).await, &dtmf);
        let on_101 = frame_at_pt(0x7f, 320, 101);
        source_tx.send(on_101.clone()).await.unwrap();
        assert_transcoded_to_pcma(&recv_routed(&mut target_rx).await, &on_101);

        // The negotiated format survives a source codec update.
        graph
            .update_source_codec(codec("pcmu", 8_000))
            .await
            .unwrap();
        source_tx.send(dtmf.clone()).await.unwrap();
        assert_passed_through(&recv_routed(&mut target_rx).await, &dtmf);
        graph.shutdown_and_wait().await.unwrap();
    }

    /// Nothing negotiated: 101 passes through as DTMF, as it always did, and
    /// other payload types are media.
    #[tokio::test]
    async fn without_negotiated_telephone_event_101_passes_through() {
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, codec("pcmu", 8_000), Default::default()).unwrap();
        let (target_tx, mut target_rx) = mpsc::channel(4);
        graph.add_sink(codec("pcma", 8_000), target_tx).unwrap();
        graph.snapshot().await;

        let dtmf = dtmf_frame(101);
        source_tx.send(dtmf.clone()).await.unwrap();
        assert_passed_through(&recv_routed(&mut target_rx).await, &dtmf);
        let on_96 = frame_at_pt(0x7f, 320, 96);
        source_tx.send(on_96.clone()).await.unwrap();
        assert_transcoded_to_pcma(&recv_routed(&mut target_rx).await, &on_96);

        // Clearing an earlier negotiation returns to the same default.
        graph
            .set_source_telephone_event(telephone_event(96))
            .await
            .unwrap();
        graph.set_source_telephone_event(None).await.unwrap();
        source_tx.send(dtmf.clone()).await.unwrap();
        assert_passed_through(&recv_routed(&mut target_rx).await, &dtmf);
        graph.shutdown_and_wait().await.unwrap();
    }

    /// A source codec negotiated on 101 is admitted, and with no
    /// telephone-event negotiated its frames on 101 are its media rather
    /// than DTMF. Recording telephone-event on 101 restores the
    /// pass-through.
    #[tokio::test]
    async fn source_codec_on_101_is_media_unless_telephone_event_says_otherwise() {
        let mut source_codec = codec("pcmu", 8_000);
        source_codec.payload_type = Some(101);
        let (source_tx, source_rx) = mpsc::channel(4);
        let graph = start_media_graph(source_rx, source_codec, Default::default())
            .expect("a codec negotiated on dynamic payload type 101 is admitted");
        let (target_tx, mut target_rx) = mpsc::channel(4);
        graph.add_sink(codec("pcma", 8_000), target_tx).unwrap();
        graph.snapshot().await;

        let audio = frame_at_pt(0x7f, 160, 101);
        source_tx.send(audio.clone()).await.unwrap();
        assert_transcoded_to_pcma(&recv_routed(&mut target_rx).await, &audio);
        assert_eq!(graph.snapshot().await.transcode_operations, 1);

        graph
            .set_source_telephone_event(telephone_event(101))
            .await
            .unwrap();
        let dtmf = dtmf_frame(101);
        source_tx.send(dtmf.clone()).await.unwrap();
        assert_passed_through(&recv_routed(&mut target_rx).await, &dtmf);
        graph.shutdown_and_wait().await.unwrap();
    }
}
