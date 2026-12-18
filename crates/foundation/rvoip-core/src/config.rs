use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::store::{
    ConversationStore, MemoryConversationStore, MemoryMessageStore, MemoryVconStore, MessageStore,
    VconStore,
};

/// P6 — per-tenant quota envelope. Each `None` means "unlimited".
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct TenantQuotas {
    pub max_concurrent_sessions: Option<usize>,
    pub max_concurrent_recordings: Option<usize>,
    pub max_concurrent_ai_sessions: Option<usize>,
}

impl TenantQuotas {
    /// Cap concurrent Sessions for the tenant.
    pub fn with_max_concurrent_sessions(mut self, max: usize) -> Self {
        self.max_concurrent_sessions = Some(max);
        self
    }

    /// Cap concurrent recordings for the tenant.
    pub fn with_max_concurrent_recordings(mut self, max: usize) -> Self {
        self.max_concurrent_recordings = Some(max);
        self
    }

    /// Cap concurrent AI sessions for the tenant.
    pub fn with_max_concurrent_ai_sessions(mut self, max: usize) -> Self {
        self.max_concurrent_ai_sessions = Some(max);
        self
    }
}

/// A tenant's Session admission, from `Orchestrator::tenant_session_usage`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TenantSessionUsage {
    /// The tenant's `max_concurrent_sessions`; `None` means unlimited.
    pub configured: Option<usize>,
    /// Sessions holding a reservation: every `Initiating`, `Active` or
    /// `Ending` Session started under the tenant.
    pub in_use: usize,
    /// Sessions that can still start; `None` when unlimited. Zero while
    /// `in_use` is at or above a lowered limit.
    pub available: Option<usize>,
}

/// One tenant quota's capacity, from `Orchestrator::tenant_recording_usage`
/// and `Orchestrator::tenant_ai_usage`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct QuotaUsage {
    /// The configured limit; `None` means unlimited.
    pub configured: Option<usize>,
    /// Slots in use. With a limit, the slots held against it, including an
    /// attachment whose teardown is still finishing. Without one, the live
    /// attachments attributed to the tenant.
    pub in_use: usize,
    /// Slots that can still be taken; `None` when unlimited.
    pub available: Option<usize>,
}

/// Every quota of one tenant, from `Orchestrator::tenant_quota_usage`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TenantQuotaUsage {
    /// `max_concurrent_sessions`.
    pub sessions: TenantSessionUsage,
    /// `max_concurrent_recordings`.
    pub recordings: QuotaUsage,
    /// `max_concurrent_ai_sessions`.
    pub ai_sessions: QuotaUsage,
}

/// Orchestrator configuration.
///
/// Phase-2 admission semaphore default per `PERFORMANCE_PLAN.md`:
/// `max_concurrent_setups = 256 * available_parallelism()`.
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
    pub max_concurrent_setups: usize,
    /// Maximum number of distinct direct-media subscriber Connections
    /// admitted by this Orchestrator across every UCTP ingress substrate.
    ///
    /// A subscriber with several stream routes consumes one slot. The slot is
    /// released only after its final route is removed, its Connection closes,
    /// or its Session is dropped. Relay-backed broadcast fanout is accounted
    /// separately by the relay implementation.
    pub max_direct_subscribers: usize,
    pub conversation_store: Arc<dyn ConversationStore>,
    pub vcon_store: Arc<dyn VconStore>,
    /// Build per-session vCons. Disable when the deployment uses an external
    /// durable audit system and has not provisioned a bounded vCon store.
    pub capture_session_vcon: bool,
    /// P4 — message log + history pager. Default in-memory.
    pub message_store: Arc<dyn MessageStore>,
    /// How long `bridge_connections` waits for both peers' audio streams
    /// to appear before failing the admission check. Adapters populate
    /// streams lazily (typically on `connection.ready`), so a caller
    /// that triggers a bridge from `Event::ConnectionInbound` may race
    /// the stream registration. Setting this to zero disables the wait
    /// (strict legacy behavior).
    ///
    /// **Default raised to 5 seconds** (plan §7 architectural concern
    /// #7 / D3): the previous 2 seconds was tight for cold WebTransport
    /// dials on a high-latency mobile link, where the TLS + HTTP/3 +
    /// extended-CONNECT handshake routinely exceeds 2s. 5s covers
    /// realistic mobile network jitter without holding admission for
    /// pathologically dead peers.
    pub bridge_stream_deadline: Duration,
    /// Maximum time an outbound route may remain prepared or activating
    /// without winning its final commit acknowledgement.
    ///
    /// A prepared route is deliberately invisible to Sessions and event
    /// consumers while an application durably records its Connection ID.
    /// Core aborts and closes the provisional adapter route when this
    /// deadline expires. The same deadline fences a hung staged activation.
    /// A finite default prevents abandoned durable-bind attempts or adapter
    /// activation futures from retaining route capacity indefinitely.
    pub outbound_preparation_timeout: Duration,
    /// P6 — `Event::CapacityReport` emit cadence. None disables the
    /// scheduler entirely.
    pub capacity_report_interval: Option<Duration>,
    /// Deliver a bridge's media inline on the media lane its graphs run on.
    ///
    /// Applies to a bridge where exactly one side publishes a media lane
    /// (see `MediaStream::media_lane`), such as a SIP leg bridged to an
    /// in-process AI, and only to the graphs placed on that lane. Their actor
    /// then hands each routed frame to its target itself while the route's
    /// queue is idle, and the route's delivery task only drains a backlog,
    /// saving a task wake-up and a queue hop per frame. Targets receive the
    /// same frames, in the same order, under the same peer-switch, cutover
    /// and gate fences. Combined with `rvoip_harness::InProcessAiConfig::
    /// gated_input`, caller audio reaches the AI session from the SIP leg's
    /// lane without any task hop.
    ///
    /// Bridges where both or neither side publishes a lane, and listener,
    /// broadcast and recording graphs, keep the queued delivery. Default
    /// `false`; it has no effect when no stream publishes a lane.
    pub lane_inline_graph_delivery: bool,
    /// Mirror live Conversations into [`Self::conversation_store`].
    ///
    /// When enabled, every Conversation change the Orchestrator makes (open,
    /// close, reopen, Session start and end, Participant join, leave and
    /// role change, messages, idle close) writes the Conversation's snapshot
    /// to the store, and releasing closed history deletes it. Writes run in
    /// change order on a background worker, so the store never delays or
    /// fails a call; failed or dropped writes are logged and counted (see
    /// `Orchestrator::conversation_store_failures`). Changes made directly
    /// through `Orchestrator::conversation` handles are not mirrored.
    ///
    /// Each mirrored change, including every message, clones the whole
    /// Conversation, so the cost per change grows with the Conversation's
    /// length (its Sessions, Participants and message ids).
    ///
    /// The mirror has no revisions or recovery: it is a write-through copy
    /// for observation and external indexing. Default `false`.
    pub conversation_store_mirroring: bool,
    /// How long a Session outlives its last Connection.
    ///
    /// `None` (the default) ends a Session as soon as its last Connection
    /// leaves. With a duration, the Session instead stays `Active` with no
    /// Connections for that long (`Event::SessionGraceStarted`). A
    /// Connection that joins it in that window resumes it
    /// (`Event::SessionGraceRejoined`); otherwise it ends when the window
    /// expires (`Event::SessionGraceExpired`, then the usual finalization
    /// and `Event::SessionEnded`). A zero duration behaves like `None`.
    pub session_grace_period: Option<Duration>,
    /// How long ending a Session waits for each of its Connections to hang
    /// up, in [`Orchestrator::end_session`](crate::Orchestrator::end_session)
    /// and a forced
    /// [`Orchestrator::close_conversation`](crate::Orchestrator::close_conversation).
    ///
    /// All Connections are hung up at once, so this also bounds the whole
    /// wait. A Connection that does not answer in time is reported as timed
    /// out and the Session ends anyway. Default 5 s.
    pub session_end_timeout: Duration,
}

impl Config {
    /// Use `store` as [`Self::conversation_store`].
    pub fn with_conversation_store(mut self, store: Arc<dyn ConversationStore>) -> Self {
        self.conversation_store = store;
        self
    }

    /// Set [`Self::conversation_store_mirroring`].
    pub fn with_conversation_store_mirroring(mut self, enabled: bool) -> Self {
        self.conversation_store_mirroring = enabled;
        self
    }

    /// Set [`Self::lane_inline_graph_delivery`].
    pub fn with_lane_inline_graph_delivery(mut self, enabled: bool) -> Self {
        self.lane_inline_graph_delivery = enabled;
        self
    }

    /// Set [`Self::session_grace_period`].
    pub fn with_session_grace_period(mut self, grace: Duration) -> Self {
        self.session_grace_period = Some(grace);
        self
    }

    /// Set [`Self::session_end_timeout`].
    pub fn with_session_end_timeout(mut self, timeout: Duration) -> Self {
        self.session_end_timeout = timeout;
        self
    }
}

impl Default for Config {
    fn default() -> Self {
        let cpus = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        Self {
            max_concurrent_setups: 256 * cpus,
            max_direct_subscribers: 1_000,
            conversation_store: Arc::new(MemoryConversationStore::new()),
            vcon_store: Arc::new(MemoryVconStore::new()),
            capture_session_vcon: true,
            message_store: Arc::new(MemoryMessageStore::new()),
            bridge_stream_deadline: Duration::from_secs(5),
            outbound_preparation_timeout: Duration::from_secs(30),
            capacity_report_interval: Some(Duration::from_secs(30)),
            lane_inline_graph_delivery: false,
            conversation_store_mirroring: false,
            session_grace_period: None,
            session_end_timeout: Duration::from_secs(5),
        }
    }
}
