//! Cross-transport entry point.
//!
//! Per CARVE_PLAN §6 step 4 ("Define ConnectionAdapter trait + Orchestrator
//! shell. Still no impls."): the trait surface is fully defined; the
//! Orchestrator dispatches every per-connection command through the
//! [`ConnectionAdapter`] for the connection's transport. Without a registered
//! adapter (steps 7+), commands return [`RvoipError::NoAdapterForTransport`].
//!
//! Bridging is intentionally still stubbed at this step: the cross-transport
//! frame-pump (INTERFACE_DESIGN §10.2) and the SIP-fast-path bridge strategy
//! (CARVE_PLAN §3) land in subsequent steps.

use crate::adapter::{
    AdapterEvent, AdapterLifecycleSink, ConnectionAdapter, ConnectionHandle, EndReason,
    InboundConnectionContext, OrchestratorAdapterEvent, OriginateRequest, PlaybackHandle,
    PlaybackOutcome, RejectReason, TransferAttemptId, TransferTarget,
};
use crate::bridge::{
    resolve_payload_type, BridgeDestinationReplacement, BridgeManager, CrossBridgeHandle,
    DirectionalMediaBridgePlan,
};
use crate::capability::{CapabilityDescriptor, CapabilityIntersection, CodecInfo};
use crate::commands::{AudioSource, InboundAction, MuteDirection};
use crate::config::Config;
use crate::connection::{Direction, Transport};
use crate::conversation::{Conversation, ConversationPolicy, ConversationState};
use crate::error::{Result, RvoipError};
use crate::events::{
    AiTerminalFailure, AiTerminalOutcome, Event, PeerHandoffFailure, ProviderTeardownFailure,
    RecordingFailure, TranscriptionFailure, VconFailure,
};
use crate::identity::AuthenticatedPrincipal;
use crate::ids::{
    BridgeId, ConnectionId, ConversationId, MediaRouteId, MessageId, ParticipantId, SessionId,
    StreamId, TenantId,
};
use crate::inbound_admission::{
    InboundAdmission, InboundAdmissionDecision, InboundAdmissionDisposition, InboundAdmissionGate,
    InboundAdmissionTermination, ProvisionalMediaRoute, StagedInboundDataPolicy,
};
use crate::media_graph::{
    start_media_graph_on, validate_media_graph_codec, ManagedMediaRoute, MediaGraphHandle,
    MediaGraphPolicy, MediaGraphRouteStatus, MediaGraphRouteTerminalReason, MediaGraphSourceState,
};
use crate::message::{ContentType, Message, MessageOrigin, MessageRecipients};
use crate::operational_events::{
    OperationalEndReason, OperationalEvent, OperationalEventKind, OperationalEventStream,
    OperationalEventStreamFailure, OperationalEventStreamHealth,
    OperationalEventStreamHealthSubscription, OperationalFailureReason, OperationalTransferOutcome,
    OperationalTransferTarget,
};
use crate::participant::{Participant, ParticipantKind, ParticipantRole};
use crate::session::{ConnectionRef, Session, SessionMedium, SessionState};
use crate::stream::{
    BridgedDataMessageDecision, DataMessageBridgePolicy, MediaReceiverReservation,
    PassThroughDataMessageBridgePolicy, StreamKind, StreamSelector, StreamWaitError,
};
use crate::transcript::{
    LegContext, LegEndGuard, LegSegmenter, SegmentLeg, SegmentRun, TranscriptionEndReason,
    TranscriptionOptions,
};
#[cfg(feature = "vcon")]
use crate::vcon::VconBuilderHandle;
use crate::DataMessage;
use bytes::Bytes;
use chrono::Utc;
use dashmap::DashMap;
use rvoip_infra_common::events::coordinator::GlobalEventCoordinator;
use rvoip_infra_common::events::cross_crate::RvoipCrossCrateEvent;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::Weak;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
use tokio::sync::{
    broadcast, mpsc, oneshot, watch, Mutex as TokioMutex, Notify, OwnedSemaphorePermit,
    RwLock as TokioRwLock, Semaphore,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, instrument, warn};

/// Cross-crate observers must not be able to create one Tokio task per event.
/// A single lazy worker serializes publication and bounds the memory retained
/// when a coordinator or one of its handlers is slow.
const CROSS_CRATE_EVENT_QUEUE_CAPACITY: usize = 256;
const INBOUND_ADMISSION_ADAPTER_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
const INBOUND_ADMISSION_ADAPTER_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(1);
const STAGED_INBOUND_DATA_SEND_TIMEOUT: Duration = Duration::from_secs(2);
/// The least time a handoff's retired source gets to end, however little
/// of the commit timeout is left, so its hangup is sent rather than
/// cancelled and the leg is not left up.
const HANDOFF_SOURCE_END_MIN: Duration = Duration::from_secs(5);
const PREPARED_OUTBOUND_PENDING: u8 = 0;
const PREPARED_OUTBOUND_COMMITTING: u8 = 1;
const PREPARED_OUTBOUND_ABORTING: u8 = 2;
const PREPARED_OUTBOUND_COMMITTED: u8 = 3;
const PREPARED_OUTBOUND_ABORTED: u8 = 4;
/// Bounds active lifecycle identities plus process-lifetime retired IDs.
/// Roughly tens of MiB at typical DashMap/UUID overhead per worker.
const DEFAULT_CONNECTION_ID_BUDGET: usize = 262_144;
/// Per-direction application-data queue for a two-connection bridge. The two
/// directions have independent workers so a slow peer cannot stall its
/// opposite direction.
pub const DEFAULT_BRIDGED_DATA_MESSAGE_QUEUE_CAPACITY: usize = 32;

#[async_trait::async_trait]
trait CrossCrateEventSink: Send + Sync {
    async fn publish(&self, event: RvoipCrossCrateEvent) -> std::result::Result<(), String>;
}

#[async_trait::async_trait]
impl CrossCrateEventSink for GlobalEventCoordinator {
    async fn publish(&self, event: RvoipCrossCrateEvent) -> std::result::Result<(), String> {
        GlobalEventCoordinator::publish(self, Arc::new(event))
            .await
            .map_err(|error| error.to_string())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CrossCrateEnqueueResult {
    Enqueued,
    DroppedFull,
    DroppedClosed,
}

struct CrossCrateEventPublisher {
    sink: Arc<dyn CrossCrateEventSink>,
    capacity: usize,
    sender: OnceLock<mpsc::Sender<RvoipCrossCrateEvent>>,
}

impl CrossCrateEventPublisher {
    fn new(sink: Arc<dyn CrossCrateEventSink>) -> Self {
        Self::with_capacity(sink, CROSS_CRATE_EVENT_QUEUE_CAPACITY)
    }

    fn with_capacity(sink: Arc<dyn CrossCrateEventSink>, capacity: usize) -> Self {
        assert!(capacity > 0, "cross-crate event queue must be non-empty");
        Self {
            sink,
            capacity,
            sender: OnceLock::new(),
        }
    }

    fn enqueue(&self, event: RvoipCrossCrateEvent) -> CrossCrateEnqueueResult {
        let sender = self.sender.get_or_init(|| {
            let (sender, mut receiver) = mpsc::channel(self.capacity);
            let sink = Arc::clone(&self.sink);
            tokio::spawn(async move {
                while let Some(event) = receiver.recv().await {
                    if sink.publish(event).await.is_err() {
                        metrics::counter!("rvoip_core_cross_crate_event_publish_failures_total")
                            .increment(1);
                        warn!("rvoip-core cross-crate event publish failed (class=downstream)");
                    }
                }
            });
            sender
        });

        match sender.try_send(event) {
            Ok(()) => CrossCrateEnqueueResult::Enqueued,
            Err(mpsc::error::TrySendError::Full(_)) => {
                metrics::counter!(
                    "rvoip_core_cross_crate_events_dropped_total",
                    "reason" => "queue_full"
                )
                .increment(1);
                debug!(
                    capacity = self.capacity,
                    "cross-crate event queue full; dropping event"
                );
                CrossCrateEnqueueResult::DroppedFull
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                metrics::counter!(
                    "rvoip_core_cross_crate_events_dropped_total",
                    "reason" => "worker_closed"
                )
                .increment(1);
                warn!("cross-crate event worker closed; dropping event");
                CrossCrateEnqueueResult::DroppedClosed
            }
        }
    }
}

/// Per-connection registration tracked by the orchestrator so subsequent
/// commands (`end`, `hold`, `transfer`, `send_dtmf`, ...) can route to the
/// right adapter without the caller re-stating the transport.
#[derive(Debug)]
struct ConnectionEntry {
    transport: Transport,
    direction: Direction,
    principal: Option<AuthenticatedPrincipal>,
    inbound_context: Option<InboundConnectionContext>,
    inbound_context_retired: bool,
    inbound_publication: InboundPublicationState,
    /// Exact-generation terminal signal installed only for gated inbound
    /// admission. Lifecycle retirement completes it before route erasure.
    inbound_admission_terminal: Option<InboundAdmissionTerminalSignal>,
    /// Exact-generation, reserved-label control path available only while an
    /// inbound admission remains pending. Removed before final publication or
    /// rejection and never consulted by ordinary application data routing.
    staged_inbound_data: Option<Arc<StagedInboundDataEntry>>,
    /// Sticky visibility bit retained across `Published -> Rejecting` so a
    /// concurrent direct terminal fallback still closes a lifecycle that was
    /// already exposed to consumers.
    normalized_lifecycle_was_visible: bool,
    deferred_authentication: Option<DeferredAuthentication>,
    deferred_principal_authentication: Option<DeferredPrincipalAuthentication>,
    /// What became of the application's own `end_connection`, so ending the
    /// Session afterwards neither repeats it nor waits for it again.
    end_request: ConnectionEndRequest,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ConnectionEndRequest {
    /// Never asked, or the adapter refused.
    #[default]
    None,
    /// An `end_connection` is waiting for the adapter.
    InFlight,
    /// The adapter accepted the end; its terminal event is on the way.
    Accepted,
    /// The caller gave up (dropped `end_connection`) before the adapter
    /// answered.
    Abandoned,
}

/// Tracks one `end_connection` call in its [`ConnectionEntry`].
struct ConnectionEndRequestGuard<'a> {
    core: &'a Orchestrator,
    connection_id: ConnectionId,
    outcome: ConnectionEndRequest,
}

impl<'a> ConnectionEndRequestGuard<'a> {
    fn begin(core: &'a Orchestrator, connection_id: ConnectionId) -> Self {
        core.note_end_request(&connection_id, ConnectionEndRequest::InFlight);
        Self {
            core,
            connection_id,
            outcome: ConnectionEndRequest::Abandoned,
        }
    }

    fn answered(mut self, accepted: bool) {
        self.outcome = if accepted {
            ConnectionEndRequest::Accepted
        } else {
            ConnectionEndRequest::None
        };
    }
}

impl Drop for ConnectionEndRequestGuard<'_> {
    fn drop(&mut self) {
        self.core
            .note_end_request(&self.connection_id, self.outcome);
    }
}

struct InboundAdmissionTerminalSignal {
    lifecycle_generation: u64,
    sender: watch::Sender<Option<InboundAdmissionTermination>>,
}

impl std::fmt::Debug for InboundAdmissionTerminalSignal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InboundAdmissionTerminalSignal")
            .field("lifecycle_generation", &self.lifecycle_generation)
            .field("completed", &self.sender.borrow().is_some())
            .finish()
    }
}

struct StagedInboundDataEntry {
    lifecycle_generation: u64,
    policy: StagedInboundDataPolicy,
    incoming: mpsc::Sender<DataMessage>,
    active: AtomicBool,
    /// Linearizes an in-flight adapter send against admission resolution.
    gate: TokioRwLock<()>,
}

impl std::fmt::Debug for StagedInboundDataEntry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StagedInboundDataEntry")
            .field("lifecycle_generation", &self.lifecycle_generation)
            .field("send_label_count", &self.policy.send_labels.len())
            .field("receive_label_count", &self.policy.receive_labels.len())
            .field("capacity", &self.policy.capacity)
            .field("active", &self.active.load(Ordering::Acquire))
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InboundPublicationState {
    NotInbound,
    Unseen,
    Pending(u64),
    Rejecting(u64),
    Published,
}

struct ForgottenConnection {
    was_tracked: bool,
    normalized_lifecycle_was_visible: bool,
}

struct DeferredAuthentication {
    identity_id: String,
    participant_id: String,
    assurance: crate::identity::IdentityAssurance,
    at: chrono::DateTime<Utc>,
}

impl std::fmt::Debug for DeferredAuthentication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeferredAuthentication")
            .field("identity_id", &"[redacted]")
            .field("participant_id", &"[redacted]")
            .field("assurance", &self.assurance.kind())
            .field("at", &self.at)
            .finish()
    }
}

struct DeferredPrincipalAuthentication {
    participant_id: String,
    principal: AuthenticatedPrincipal,
    at: chrono::DateTime<Utc>,
}

impl std::fmt::Debug for DeferredPrincipalAuthentication {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeferredPrincipalAuthentication")
            .field("participant_id", &"[redacted]")
            .field("principal", &"[redacted]")
            .field("at", &self.at)
            .finish()
    }
}

struct PendingInboundPublication {
    connection_id: ConnectionId,
    transport: Transport,
    participant_id: Option<String>,
    principal: Option<AuthenticatedPrincipal>,
    observed_at: chrono::DateTime<Utc>,
    lifecycle: ConnectionLifecycleTicket,
}

struct ClaimedInboundRejection {
    connection_id: ConnectionId,
    transport: Transport,
    lifecycle: ConnectionLifecycleTicket,
    normalized_lifecycle_was_visible: bool,
}

#[derive(Clone, Copy, Debug)]
struct AdapterCleanupQuarantine {
    transport: Transport,
    lifecycle_generation: u64,
}

struct ConnectionSessionBinding {
    connection_id: ConnectionId,
    session_id: SessionId,
    participant_id: ParticipantId,
    lifecycle: ConnectionLifecycleTicket,
    inserted: bool,
    activated_session: bool,
    /// The bind closed the Session's grace window; a rollback reopens it.
    resumed_grace: bool,
}

enum PrincipalEventDecision {
    Handled,
    Drop,
    Reject(ClaimedInboundRejection),
}

enum OperationalEventDecision {
    Published,
    Drop,
    Reject(ClaimedInboundRejection),
}

enum MediaActivityLifecycleDecision {
    Publish,
    AwaitConnected,
    Retired,
}

enum AtomicPendingUpdate {
    Handled,
    Reject(ClaimedInboundRejection),
    TransportCollision,
}

enum AtomicPublishedDuplicateDecision {
    Drop,
    Reject(ClaimedInboundRejection),
}

#[path = "outbound_peer.rs"]
mod outbound_peer;
pub use outbound_peer::OutboundPeerLease;
use outbound_peer::OutboundPeerLeaseState;

#[derive(Debug)]
struct ConnectionLifecycleState {
    generation: u64,
    active: bool,
    retired: bool,
    admission_outcomes_notified: HashSet<(u64, Transport)>,
    operational_connected_emitted: bool,
    /// The live outbound lease that depends on this connection, revoked when
    /// the connection retires.
    outbound_peer_dependency: Option<Weak<OutboundPeerLeaseState>>,
}

#[derive(Clone)]
struct ConnectionLifecycleTicket {
    connection_id: ConnectionId,
    generation: u64,
    state: Arc<Mutex<ConnectionLifecycleState>>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct PreparedOutboundKey {
    connection_id: ConnectionId,
    lifecycle_generation: u64,
}

struct PreparedOutboundShared {
    decision: AtomicU8,
    published: AtomicBool,
    cleanup_started: AtomicBool,
    cleanup_complete: CancellationToken,
    abort_detail: Mutex<Option<&'static str>>,
    binding: Mutex<Option<ConnectionSessionBinding>>,
    permit: Mutex<Option<OwnedSemaphorePermit>>,
}

impl PreparedOutboundShared {
    fn new(permit: OwnedSemaphorePermit) -> Self {
        Self {
            decision: AtomicU8::new(PREPARED_OUTBOUND_PENDING),
            published: AtomicBool::new(false),
            cleanup_started: AtomicBool::new(false),
            cleanup_complete: CancellationToken::new(),
            abort_detail: Mutex::new(None),
            binding: Mutex::new(None),
            permit: Mutex::new(Some(permit)),
        }
    }

    fn claim_abort(&self, current: u8, detail: &'static str) -> bool {
        let mut abort_detail = self
            .abort_detail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self
            .decision
            .compare_exchange(
                current,
                PREPARED_OUTBOUND_ABORTING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return false;
        }
        *abort_detail = Some(detail);
        true
    }

    fn abort_detail(&self) -> &'static str {
        self.abort_detail
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .unwrap_or("outbound preparation aborted")
    }

    fn release_capacity(&self) {
        self.permit
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }

    async fn wait_for_cleanup(&self) {
        // CancellationToken is a sticky, multi-waiter completion latch. A
        // waiter that starts after cleanup cannot miss the transition, unlike
        // an edge-triggered `Notify::notify_waiters` notification.
        self.cleanup_complete.cancelled().await;
    }
}

#[derive(Clone)]
struct PreparedOutboundCleanup {
    key: PreparedOutboundKey,
    adapter: Arc<dyn ConnectionAdapter>,
    transport: Transport,
    lifecycle: ConnectionLifecycleTicket,
    shared: Arc<PreparedOutboundShared>,
}

struct PreparedOutboundRegistration {
    cleanup: PreparedOutboundCleanup,
    deadline: tokio::time::Instant,
}

enum PreparedOutboundSupervisorCommand {
    Register {
        registration: PreparedOutboundRegistration,
        completion: oneshot::Sender<()>,
    },
    Complete {
        key: PreparedOutboundKey,
        completion: oneshot::Sender<bool>,
    },
    Drain {
        completion: oneshot::Sender<()>,
    },
}

struct PreparedOutboundSupervisor {
    capacity: usize,
    sender: OnceLock<mpsc::Sender<PreparedOutboundSupervisorCommand>>,
    state_changed: Arc<Notify>,
}

struct ConnectionLifecycleTaskSupervisor {
    capacity: usize,
    draining: AtomicBool,
    tasks: Mutex<tokio::task::JoinSet<()>>,
    drain_lock: TokioMutex<()>,
}

impl ConnectionLifecycleTaskSupervisor {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            draining: AtomicBool::new(false),
            tasks: Mutex::new(tokio::task::JoinSet::new()),
            drain_lock: TokioMutex::new(()),
        }
    }

    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) -> bool {
        self.spawn_abortable(task).is_some()
    }

    /// Like [`Self::spawn`], but returns the task's abort handle so callers
    /// can observe whether that specific task is still running.
    fn spawn_abortable(
        &self,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> Option<tokio::task::AbortHandle> {
        self.try_spawn(task).ok()
    }

    /// Like [`Self::spawn_abortable`], but hands a refused task back. Work
    /// that must not be dropped (terminal teardown and publication) then runs
    /// inline, so saturation or drain becomes backpressure on the caller
    /// rather than a lost outcome.
    fn try_spawn<F>(&self, task: F) -> std::result::Result<tokio::task::AbortHandle, F>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while let Some(result) = tasks.try_join_next() {
            if let Err(error) = result {
                warn!(%error, "connection lifecycle task failed");
            }
        }
        if self.draining.load(Ordering::Acquire) {
            return Err(task);
        }
        if tasks.len() >= self.capacity {
            metrics::counter!(
                "rvoip_core_connection_lifecycle_task_rejections_total",
                "reason" => "capacity"
            )
            .increment(1);
            return Err(task);
        }
        Ok(tasks.spawn(task))
    }

    /// Execute a synchronous ownership commit and install its lifecycle task
    /// under the same supervisor lock used by drain. Either both become
    /// visible before drain starts, or neither does.
    fn spawn_with_commit<T>(
        &self,
        task: impl Future<Output = ()> + Send + 'static,
        commit: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while let Some(result) = tasks.try_join_next() {
            if let Err(error) = result {
                warn!(%error, "connection lifecycle task failed");
            }
        }
        if self.draining.load(Ordering::Acquire) {
            return Err(RvoipError::InvalidState(
                "connection lifecycle supervisor is draining",
            ));
        }
        if tasks.len() >= self.capacity {
            metrics::counter!(
                "rvoip_core_connection_lifecycle_task_rejections_total",
                "reason" => "capacity"
            )
            .increment(1);
            return Err(RvoipError::AdmissionRejected(
                "connection lifecycle task capacity is full",
            ));
        }
        let value = commit()?;
        tasks.spawn(task);
        Ok(value)
    }

    fn task_count(&self) -> usize {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while let Some(result) = tasks.try_join_next() {
            if let Err(error) = result {
                warn!(%error, "connection lifecycle task failed");
            }
        }
        tasks.len()
    }

    /// Wait for the tasks running now to finish, until `deadline`. Unlike
    /// [`Self::drain`] this aborts nothing and stays open. Only shutdown
    /// calls it, so it polls.
    async fn settle_until(&self, deadline: tokio::time::Instant) {
        while self.task_count() > 0 {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return;
            }
            tokio::time::sleep_until(deadline.min(now + Duration::from_millis(5))).await;
        }
    }

    async fn drain(&self) {
        let _drain = self.drain_lock.lock().await;
        let mut tasks = {
            let mut owned = self
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.draining.store(true, Ordering::Release);
            std::mem::take(&mut *owned)
        };
        tasks.abort_all();
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                if !error.is_cancelled() {
                    warn!(%error, "connection lifecycle task failed during drain");
                }
            }
        }
    }
}

/// Finalizes a Session whose [`Orchestrator::end_session`] future was dropped
/// before it finished, so the Session never stays `Ending`. The hang-ups it
/// started are supervised and carry on.
struct FinalizeOnDrop<'a> {
    core: &'a Orchestrator,
    /// `None` once the shutdown completed normally.
    session_id: Option<SessionId>,
    reason: EndReason,
}

impl Drop for FinalizeOnDrop<'_> {
    fn drop(&mut self) {
        let Some(session_id) = self.session_id.take() else {
            return;
        };
        // Finalization may spawn vCon work; without a runtime the Session
        // stays `Ending` and a later `end_session` finalizes it once its own
        // time limit passes.
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let _ = self.core.end_session_inner(session_id, self.reason.clone());
    }
}

/// One open Session grace window. Closing it aborts its expiry timer, so a
/// rejoin or an end leaves no task sleeping out the rest of the period.
struct GraceWindow {
    generation: u64,
    /// Set once the timer is spawned, after the Session's lock is released.
    timer: Option<tokio::task::AbortHandle>,
}

impl GraceWindow {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            timer: None,
        }
    }

    fn close(self) {
        if let Some(timer) = self.timer {
            timer.abort();
        }
    }
}

/// Tracks provider-teardown tasks (AI attachments, transcriptions) so a
/// drain can wait for them. It never refuses a task: teardown is already
/// bounded by the provider teardown timeout, and a refused teardown would
/// leak a provider stream. A drain waits for the tasks rather than aborting
/// them, so every teardown still reports its terminal event.
///
/// It also counts admissions in flight (an `attach_ai` or
/// `start_transcription` that passed its drain check but has not returned),
/// so a drain that starts while one awaits its provider waits for it too:
/// that admission either sees the drain and tears its stream down, or was
/// listed by the drain.
///
/// The tasks are plain detached `tokio::spawn`s; tracking costs each task or
/// admission an atomic increment and decrement, plus a wake-up only while a
/// drain waits.
#[derive(Default)]
struct ProviderTeardownTasks {
    in_flight: Arc<ProviderTeardownCount>,
}

#[derive(Default)]
struct ProviderTeardownCount {
    running: AtomicUsize,
    admitting: AtomicUsize,
    /// Set while a drain waits, so a finishing task only wakes it then.
    waiting: AtomicBool,
    finished: Notify,
}

/// Counts a teardown task finished however it ends, panics included.
struct ProviderTeardownGuard(Arc<ProviderTeardownCount>);

impl Drop for ProviderTeardownGuard {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
        self.0.wake_drain();
    }
}

/// Counts an admission finished when its `attach_ai` / `start_transcription`
/// returns, however it returns.
struct ProviderAdmissionGuard<'a>(&'a ProviderTeardownCount);

impl Drop for ProviderAdmissionGuard<'_> {
    fn drop(&mut self) {
        self.0.admitting.fetch_sub(1, Ordering::SeqCst);
        self.0.wake_drain();
    }
}

impl ProviderTeardownCount {
    fn wake_drain(&self) {
        if self.waiting.load(Ordering::SeqCst) {
            self.finished.notify_waiters();
        }
    }
}

impl ProviderTeardownTasks {
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.in_flight.running.fetch_add(1, Ordering::SeqCst);
        let guard = ProviderTeardownGuard(Arc::clone(&self.in_flight));
        tokio::spawn(async move {
            let _guard = guard;
            task.await;
        });
    }

    /// Count an admission in flight until the guard drops. Take it before
    /// the drain check: the drain sets its flag before it reads this count.
    fn admit(&self) -> ProviderAdmissionGuard<'_> {
        self.in_flight.admitting.fetch_add(1, Ordering::SeqCst);
        ProviderAdmissionGuard(&self.in_flight)
    }

    fn task_count(&self) -> usize {
        self.in_flight.running.load(Ordering::SeqCst)
    }

    /// Admissions still in flight plus teardowns still running. An
    /// admission tears its stream down before its guard drops, so this
    /// never reaches zero between the two.
    fn outstanding(&self) -> usize {
        let admitting = self.in_flight.admitting.load(Ordering::SeqCst);
        admitting + self.task_count()
    }

    /// Wait until every admission in flight has returned and every teardown
    /// has finished, or `deadline` passes. Tasks still running at the
    /// deadline keep running (never aborted); they and admissions still in
    /// flight are counted in the result.
    async fn join_until(&self, deadline: tokio::time::Instant) -> usize {
        let count = &self.in_flight;
        count.waiting.store(true, Ordering::SeqCst);
        let remaining = loop {
            let finished = count.finished.notified();
            tokio::pin!(finished);
            // Register before re-reading the count so no wake-up is lost.
            finished.as_mut().enable();
            let remaining = self.outstanding();
            if remaining == 0 || tokio::time::Instant::now() >= deadline {
                break remaining;
            }
            let _ = tokio::time::timeout_at(deadline, finished).await;
        };
        // Leave the flag set when other drains may also be waiting; it only
        // costs a no-op wake-up per finishing task once a drain has run.
        remaining
    }
}

impl PreparedOutboundSupervisor {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            sender: OnceLock::new(),
            state_changed: Arc::new(Notify::new()),
        }
    }
}

/// A provisional outbound route awaiting the application's durable bind.
///
/// The ticket intentionally exposes only the generated Connection ID and
/// transport. It does not expose the adapter handle, Session binding, target,
/// participant, or retained protocol state. Until [`Self::commit`] succeeds,
/// core publishes no outbound lifecycle event and binds the route to no
/// Session. Dropping the ticket is equivalent to a fail-closed abort.
#[must_use = "dropping a prepared outbound connection aborts it"]
pub struct PreparedOutboundConnection {
    orchestrator: Weak<Orchestrator>,
    supervisor: mpsc::Sender<PreparedOutboundSupervisorCommand>,
    supervisor_state_changed: Arc<Notify>,
    cleanup: PreparedOutboundCleanup,
    handle: Option<ConnectionHandle>,
    session_id: SessionId,
    participant_id: ParticipantId,
}

impl PreparedOutboundConnection {
    /// Opaque Connection ID to persist before committing the route.
    pub fn connection_id(&self) -> &ConnectionId {
        &self.cleanup.key.connection_id
    }

    /// Transport that owns the provisional adapter route.
    pub const fn transport(&self) -> Transport {
        self.cleanup.transport
    }

    /// Bind the claimed route to its Session, activate the adapter's staged
    /// FIFO, recheck liveness, and return the operational handle.
    pub async fn commit(mut self) -> Result<ConnectionHandle> {
        self.cleanup
            .shared
            .decision
            .compare_exchange(
                PREPARED_OUTBOUND_PENDING,
                PREPARED_OUTBOUND_COMMITTING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|_| {
                RvoipError::AdmissionRejected("outbound preparation is no longer pending")
            })?;

        let Some(orchestrator) = self.orchestrator.upgrade() else {
            self.claim_committing_abort("outbound preparation owner unavailable");
            self.abort_committed_work().await;
            return Err(RvoipError::InvalidState(
                "outbound preparation owner unavailable",
            ));
        };
        if let Err(error) = orchestrator.ensure_operational_event_stream_healthy() {
            self.claim_committing_abort("operational event stream unavailable");
            self.abort_committed_work().await;
            return Err(error);
        }
        let connection_id = self.cleanup.key.connection_id.clone();
        if !self.cleanup.adapter.is_connection_live(&connection_id) {
            self.claim_committing_abort("outbound route ended before durable commit");
            self.abort_committed_work().await;
            return Err(RvoipError::ConnectionNotFound(connection_id));
        }

        let binding = match orchestrator.commit_outbound_connection(
            &self.cleanup.lifecycle,
            self.cleanup.transport,
            &self.session_id,
            self.participant_id.clone(),
        ) {
            Ok(binding) => binding,
            Err(error) => {
                self.claim_committing_abort("outbound durable lifecycle commit failed");
                self.abort_committed_work().await;
                return Err(error);
            }
        };
        orchestrator.report_grace_rejoined(&binding);
        self.cleanup.shared.published.store(true, Ordering::Release);
        *self
            .cleanup
            .shared
            .binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(binding);

        if orchestrator.session_of(&connection_id).as_ref() != Some(&self.session_id) {
            self.claim_committing_abort("outbound session ended during durable commit");
            self.abort_committed_work().await;
            return Err(RvoipError::InvalidState(
                "outbound session ended during durable commit",
            ));
        }
        let activation_adapter = Arc::clone(&self.cleanup.adapter);
        let activation_connection_id = connection_id.clone();
        let activation = async move {
            activation_adapter
                .activate_outbound_with_receipt(activation_connection_id)
                .await
        };
        tokio::pin!(activation);
        let activation_result = tokio::select! {
            result = &mut activation => result,
            _ = self.wait_for_abort() => {
                return Err(RvoipError::AdmissionRejected(
                    "outbound preparation aborted during activation",
                ));
            }
        };
        let activation = match activation_result {
            Ok(activation) => activation,
            Err(error) => {
                self.claim_committing_abort("outbound activation failed");
                self.abort_committed_work().await;
                return Err(error);
            }
        };
        if !self.cleanup.adapter.is_connection_live(&connection_id)
            || orchestrator
                .validate_connection_lifecycles(std::slice::from_ref(&self.cleanup.lifecycle))
                .is_err()
            || orchestrator.session_of(&connection_id).as_ref() != Some(&self.session_id)
        {
            self.claim_committing_abort("outbound route ended during activation");
            self.abort_committed_work().await;
            return Err(RvoipError::ConnectionNotFound(connection_id));
        }

        // Activation may await adapter I/O while the authoritative receiver
        // is concurrently lost. Do not let a route become committed after
        // that correctness boundary has degraded.
        if let Err(error) = orchestrator.ensure_operational_event_stream_healthy() {
            self.claim_committing_abort("operational event stream lost during activation");
            self.abort_committed_work().await;
            return Err(error);
        }

        let Some(mut handle) = self.handle.take() else {
            self.claim_committing_abort("prepared outbound handle is unavailable");
            self.abort_committed_work().await;
            return Err(RvoipError::InvalidState(
                "prepared outbound handle is unavailable",
            ));
        };

        let (completed, completion) = oneshot::channel();
        let complete = PreparedOutboundSupervisorCommand::Complete {
            key: self.cleanup.key.clone(),
            completion: completed,
        };
        if self.supervisor.send(complete).await.is_err() || !completion.await.unwrap_or(false) {
            self.claim_committing_abort("outbound preparation supervisor unavailable");
            self.abort_committed_work().await;
            return Err(RvoipError::InvalidState(
                "outbound preparation supervisor unavailable",
            ));
        }
        self.cleanup
            .shared
            .binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        handle.attach_outbound_activation(activation);
        Ok(handle)
    }

    /// Explicitly abort this provisional route and wait for bounded cleanup.
    pub async fn abort(mut self) -> Result<()> {
        loop {
            let current = self.cleanup.shared.decision.load(Ordering::Acquire);
            match current {
                PREPARED_OUTBOUND_PENDING | PREPARED_OUTBOUND_COMMITTING => {
                    if self
                        .cleanup
                        .shared
                        .claim_abort(current, "outbound preparation explicitly aborted")
                    {
                        self.supervisor_state_changed.notify_one();
                        self.abort_committed_work().await;
                        return Ok(());
                    }
                }
                PREPARED_OUTBOUND_ABORTING => {
                    self.wait_for_abort().await;
                    return Ok(());
                }
                PREPARED_OUTBOUND_ABORTED => return Ok(()),
                PREPARED_OUTBOUND_COMMITTED => {
                    return Err(RvoipError::InvalidState(
                        "committed outbound preparation cannot be aborted",
                    ));
                }
                _ => {
                    return Err(RvoipError::InvalidState(
                        "outbound preparation has an invalid decision state",
                    ));
                }
            }
        }
    }

    fn claim_committing_abort(&self, detail: &'static str) {
        if self
            .cleanup
            .shared
            .claim_abort(PREPARED_OUTBOUND_COMMITTING, detail)
        {
            self.supervisor_state_changed.notify_one();
        }
    }

    async fn wait_for_abort(&self) {
        self.cleanup.shared.wait_for_cleanup().await;
    }

    async fn abort_committed_work(&mut self) {
        self.supervisor_state_changed.notify_one();
        self.wait_for_abort().await;
    }
}

impl Drop for PreparedOutboundConnection {
    fn drop(&mut self) {
        let mut current = self.cleanup.shared.decision.load(Ordering::Acquire);
        while matches!(
            current,
            PREPARED_OUTBOUND_PENDING | PREPARED_OUTBOUND_COMMITTING
        ) {
            if self
                .cleanup
                .shared
                .claim_abort(current, "outbound preparation ticket dropped")
            {
                // The supervisor retains the registration through COMMITTING,
                // so cancellation needs no fallible command enqueue. This
                // notification is only a wake-up; the retained registration
                // remains the cleanup authority even if notifications merge.
                self.supervisor_state_changed.notify_one();
                return;
            }
            current = self.cleanup.shared.decision.load(Ordering::Acquire);
        }
    }
}

impl std::fmt::Debug for PreparedOutboundConnection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreparedOutboundConnection")
            .field("connection_id", self.connection_id())
            .field("transport", &self.transport())
            .finish_non_exhaustive()
    }
}

struct InboundAdmissionNotification {
    adapter: Arc<dyn ConnectionAdapter>,
    connection_id: ConnectionId,
    lifecycle_generation: u64,
    accepted: bool,
}

impl InboundAdmissionNotification {
    fn deliver(self) {
        self.adapter.notify_inbound_admission_outcome(
            &self.connection_id,
            self.lifecycle_generation,
            self.accepted,
        );
    }
}

/// Where the remaining cleanup of an already retired connection runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetiredCleanup {
    /// The caller awaits the cleanup.
    Inline,
    /// The lifecycle supervisor owns the cleanup; it runs inline only when
    /// the supervisor is saturated or draining.
    Supervised,
}

/// Adapter-reported terminal outcome, published after connection teardown.
enum AdapterTerminalOutcome {
    Ended(EndReason),
    Failed(String),
}

/// Breaks the Orchestrator↔adapter ownership cycle while still providing a
/// direct cleanup path when an adapter's bounded event queue cannot accept a
/// terminal event.
struct OrchestratorLifecycleSink {
    orchestrator: Weak<Orchestrator>,
    transport: Transport,
}

#[async_trait::async_trait]
impl AdapterLifecycleSink for OrchestratorLifecycleSink {
    async fn deliver_terminal(&self, event: AdapterEvent) {
        let Some(orchestrator) = self.orchestrator.upgrade() else {
            return;
        };
        match &event {
            AdapterEvent::Ended { .. } | AdapterEvent::Failed { .. } => {}
            _ => {
                metrics::counter!(
                    "rvoip_core_adapter_lifecycle_fallback_rejected_total",
                    "transport" => format!("{:?}", self.transport)
                )
                .increment(1);
                warn!(
                    ?self.transport,
                    "adapter lifecycle fallback rejected a non-terminal event"
                );
                return;
            }
        }

        let transport = self.transport;
        // The adapter calls this from its serial translator when its event
        // queue is full, and may cancel the call on its own deadline. Hand
        // the event to the lifecycle supervisor so cancellation cannot drop an
        // owed terminal outcome. The guard fails the stream closed if drain
        // aborts the task before it is handled. This returns once the
        // connection is retired and its teardown is owned, not after media
        // cleanup; a refused spawn handles the event inline.
        let mut delivery_guard = orchestrator
            .operational_event_stream
            .get()
            .map(OperationalEventStream::delivery_guard);
        let owner = Arc::clone(&orchestrator);
        let (handled, handled_rx) = oneshot::channel();
        let delivery = async move {
            owner.handle_adapter_event(transport, event).await;
            if let Some(guard) = delivery_guard.as_mut() {
                guard.disarm();
            }
            let _ = handled.send(());
        };
        match orchestrator.connection_lifecycle_tasks.try_spawn(delivery) {
            Ok(_) => {
                let _ = handled_rx.await;
            }
            Err(delivery) => delivery.await,
        }
    }
}

/// RAII reservation for both connection slots in a pending bridge. The
/// ownership rows remain after commit and become the active bridge index;
/// cancellation or any setup error rolls them back automatically.
struct BridgeReservation {
    bridge_id: BridgeId,
    a: ConnectionId,
    b: ConnectionId,
    owners: Arc<DashMap<ConnectionId, BridgeId>>,
    lock: Arc<Mutex<()>>,
    committed: bool,
}

impl BridgeReservation {
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for BridgeReservation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for connection_id in [&self.a, &self.b] {
            let owned_by_reservation = self
                .owners
                .get(connection_id)
                .is_some_and(|owner| owner.value() == &self.bridge_id);
            if owned_by_reservation {
                self.owners.remove(connection_id);
            }
        }
    }
}

/// Reserves only the pending destination while an existing bridge retains
/// the ingress and current destination. The row is already the next bridge
/// generation, so a competing bridge cannot attach the pending Connection.
struct ReplacementDestinationReservation {
    bridge_id: BridgeId,
    destination: ConnectionId,
    owners: Arc<DashMap<ConnectionId, BridgeId>>,
    lock: Arc<Mutex<()>>,
    committed: bool,
}

impl ReplacementDestinationReservation {
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for ReplacementDestinationReservation {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let owned_by_reservation = self
            .owners
            .get(&self.destination)
            .is_some_and(|owner| owner.value() == &self.bridge_id);
        if owned_by_reservation {
            self.owners.remove(&self.destination);
        }
    }
}

/// A suspension point in replacement media preparation that is otherwise too
/// brief for an integration test to hit deterministically.
///
/// This surface is compiled only for explicit test-hook builds. Each variant
/// names the real production operation immediately following the gate.
#[cfg(feature = "test-hooks")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplacementPreparationBoundary {
    StreamAvailabilityRetryDelay,
    SourceMediaGraphInitLock,
    PendingMediaGraphInitLock,
    SourceToPendingRouteActivation,
    PendingToSourceRouteActivation,
}

/// One-shot bounded gate for a replacement preparation boundary.
#[cfg(feature = "test-hooks")]
pub struct ReplacementPreparationTestGate {
    boundary: ReplacementPreparationBoundary,
    entered: watch::Sender<bool>,
    released: CancellationToken,
    max_wait: Duration,
}

#[cfg(feature = "test-hooks")]
impl ReplacementPreparationTestGate {
    fn new(boundary: ReplacementPreparationBoundary, max_wait: Duration) -> Self {
        let (entered, _) = watch::channel(false);
        Self {
            boundary,
            entered,
            released: CancellationToken::new(),
            max_wait,
        }
    }

    /// Wait until replacement preparation reaches the selected production
    /// suspension point.
    pub async fn wait_until_blocked(&self) -> Result<()> {
        let mut entered = self.entered.subscribe();
        tokio::time::timeout(self.max_wait, async {
            while !*entered.borrow_and_update() {
                entered.changed().await.map_err(|_| {
                    RvoipError::InvalidState("replacement preparation test gate closed")
                })?;
            }
            Ok(())
        })
        .await
        .map_err(|_| RvoipError::InvalidState("replacement preparation did not reach test gate"))?
    }

    /// Release the paused replacement operation.
    pub fn release(&self) {
        self.released.cancel();
    }

    #[must_use]
    pub const fn boundary(&self) -> ReplacementPreparationBoundary {
        self.boundary
    }

    async fn pause(&self) -> Result<()> {
        self.entered.send_replace(true);
        tokio::time::timeout(self.max_wait, self.released.cancelled())
            .await
            .map_err(|_| {
                RvoipError::InvalidState("replacement preparation test gate was not released")
            })
    }
}

struct ReplacementPreparationContext {
    source: ConnectionId,
    pending_destination: ConnectionId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BridgedDataTerminalReason {
    PolicyPanicked,
}

struct BridgedDataEnvelope {
    source: ConnectionId,
    target: ConnectionId,
    message: DataMessage,
}

/// Bridge-owned bounded application-data routes. Media remains owned by the
/// two reusable MediaGraphs; this route never asks either MediaStream for an
/// inbound receiver.
struct CrossBridgeDataRoute {
    a: ConnectionId,
    b: ConnectionId,
    policy: Arc<dyn DataMessageBridgePolicy>,
    a_to_b: mpsc::Sender<BridgedDataEnvelope>,
    b_to_a: mpsc::Sender<BridgedDataEnvelope>,
    workers: Vec<tokio::task::JoinHandle<()>>,
    terminal: tokio::sync::watch::Receiver<Option<BridgedDataTerminalReason>>,
}

impl CrossBridgeDataRoute {
    fn new(
        a: ConnectionId,
        b: ConnectionId,
        a_adapter: Arc<dyn ConnectionAdapter>,
        b_adapter: Arc<dyn ConnectionAdapter>,
        policy: Arc<dyn DataMessageBridgePolicy>,
    ) -> Self {
        let (a_to_b, a_to_b_rx) = mpsc::channel(DEFAULT_BRIDGED_DATA_MESSAGE_QUEUE_CAPACITY);
        let (b_to_a, b_to_a_rx) = mpsc::channel(DEFAULT_BRIDGED_DATA_MESSAGE_QUEUE_CAPACITY);
        let (terminal_tx, terminal) = tokio::sync::watch::channel(None);
        let a_to_b_worker = tokio::spawn(run_bridged_data_worker(
            a_to_b_rx,
            b_adapter,
            Arc::clone(&policy),
            terminal_tx.clone(),
        ));
        let b_to_a_worker = tokio::spawn(run_bridged_data_worker(
            b_to_a_rx,
            a_adapter,
            Arc::clone(&policy),
            terminal_tx,
        ));
        Self {
            a,
            b,
            policy,
            a_to_b,
            b_to_a,
            workers: vec![a_to_b_worker, b_to_a_worker],
            terminal,
        }
    }

    fn terminal_status(&self) -> tokio::sync::watch::Receiver<Option<BridgedDataTerminalReason>> {
        self.terminal.clone()
    }

    fn policy(&self) -> Arc<dyn DataMessageBridgePolicy> {
        Arc::clone(&self.policy)
    }

    fn try_forward(&self, source: &ConnectionId, message: DataMessage) {
        let (target, sender) = if source == &self.a {
            (self.b.clone(), &self.a_to_b)
        } else if source == &self.b {
            (self.a.clone(), &self.b_to_a)
        } else {
            metrics::counter!(
                "rvoip_core_bridged_data_messages_dropped_total",
                "reason" => "source_mismatch"
            )
            .increment(1);
            return;
        };
        let envelope = BridgedDataEnvelope {
            source: source.clone(),
            target,
            message,
        };
        match sender.try_send(envelope) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                metrics::counter!(
                    "rvoip_core_bridged_data_messages_dropped_total",
                    "reason" => "queue_full"
                )
                .increment(1);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                metrics::counter!(
                    "rvoip_core_bridged_data_messages_dropped_total",
                    "reason" => "queue_closed"
                )
                .increment(1);
            }
        }
    }

    async fn stop(&mut self) {
        self.abort_workers();
        for worker in self.workers.drain(..) {
            let _ = worker.await;
        }
    }

    fn abort_workers(&self) {
        for worker in &self.workers {
            worker.abort();
        }
    }
}

impl Drop for CrossBridgeDataRoute {
    fn drop(&mut self) {
        for worker in &self.workers {
            worker.abort();
        }
    }
}

struct PreparedCrossBridge {
    handle: CrossBridgeHandle,
    data_route: CrossBridgeDataRoute,
    media_statuses: Vec<MediaGraphRouteStatus>,
    data_terminal: tokio::sync::watch::Receiver<Option<BridgedDataTerminalReason>>,
}

impl PreparedCrossBridge {
    async fn stop(mut self) {
        let (_media, ()) = tokio::join!(self.handle.stop(), self.data_route.stop());
    }
}

/// A staged replacement for the speaking peer of one live bridge.
///
/// Produced by [`Orchestrator::prepare_peer_handoff`] or
/// [`Orchestrator::prepare_transport_fenced_peer_handoff`] and consumed by
/// exactly one `Orchestrator::commit_peer_handoff*` call. Between the two
/// phases the replacement media routes are installed but silent, the target
/// Connection is reserved for the pending bridge generation, and the original
/// bridge keeps forwarding untouched. A caller may do durable work and
/// re-check its own authority in that window; nothing observable has changed
/// until commit publishes the new generation.
///
/// Dropping the value before commit rolls the preparation back without
/// disturbing the original bridge: the dormant routes are removed by their
/// media-graph owners, the bounded data workers are aborted, and the target
/// reservation is released under the bridge ownership lock. Route removal is
/// signalled synchronously but converges on the graph actors; use
/// [`Self::abandon`] when a retry must not observe the dormant routes.
pub struct PreparedPeerHandoff {
    // Field order is the rollback order: routes stop before the target slot
    // is released, so a competing bridge cannot attach to a Connection whose
    // dormant routes are still being torn down.
    prepared: PreparedCrossBridge,
    reservation: ReplacementDestinationReservation,
    lifecycle_tickets: Vec<ConnectionLifecycleTicket>,
    previous_bridge_id: BridgeId,
    previous_a: ConnectionId,
    previous_b: ConnectionId,
    retained: ConnectionId,
    source: ConnectionId,
    target: ConnectionId,
    expected_peer: crate::bridge::peer_switch::PeerRouteTicket,
    replacement_peer: crate::bridge::peer_switch::PeerRouteTicket,
    // Last, so `PeerHandoffFailed` is published after the rollback above.
    outcome: PeerHandoffOutcome,
}

/// Publishes `PeerHandoffFailed` for a prepared handoff that is dropped
/// without committing. Commit disarms it; a refused commit records why.
struct PeerHandoffOutcome {
    events: broadcast::Sender<Event>,
    cross_crate_publisher: Option<Arc<CrossCrateEventPublisher>>,
    previous_bridge_id: BridgeId,
    target: ConnectionId,
    failure: Option<PeerHandoffFailure>,
}

impl PeerHandoffOutcome {
    fn fail(&mut self, reason: PeerHandoffFailure) {
        if self.failure.is_some() {
            self.failure = Some(reason);
        }
    }

    fn fail_with(&mut self, error: &RvoipError) {
        self.fail(match error {
            RvoipError::BridgeNotFound(_) => PeerHandoffFailure::Superseded,
            _ => PeerHandoffFailure::Rejected,
        });
    }

    fn committed(&mut self) {
        self.failure = None;
    }
}

impl Drop for PeerHandoffOutcome {
    fn drop(&mut self) {
        if let Some(reason) = self.failure.take() {
            let _ = Orchestrator::emit_to_channels(
                &self.events,
                self.cross_crate_publisher.as_deref(),
                Event::PeerHandoffFailed {
                    previous_bridge_id: self.previous_bridge_id.clone(),
                    target: self.target.clone(),
                    reason,
                    at: Utc::now(),
                },
            );
        }
    }
}

impl PreparedPeerHandoff {
    /// The freshly minted bridge generation that commit publishes.
    pub fn replacement_bridge_id(&self) -> &BridgeId {
        &self.prepared.handle.id
    }

    /// The bridge generation this handoff retires.
    pub fn previous_bridge_id(&self) -> &BridgeId {
        &self.previous_bridge_id
    }

    /// The Connection that stays bridged across the handoff.
    pub fn retained_connection(&self) -> &ConnectionId {
        &self.retained
    }

    /// The peer being retired, derived from the authoritative original
    /// bridge at preparation time rather than from caller input.
    pub fn source_connection(&self) -> &ConnectionId {
        &self.source
    }

    /// The Connection that becomes the retained Connection's new peer.
    pub fn target_connection(&self) -> &ConnectionId {
        &self.target
    }

    /// Roll the preparation back and wait for the dormant routes to be
    /// removed before releasing the target reservation. Dropping the value
    /// performs the same rollback without waiting.
    pub async fn abandon(self) {
        let Self {
            prepared,
            reservation,
            outcome,
            ..
        } = self;
        prepared.stop().await;
        drop(reservation);
        drop(outcome);
    }
}

/// Receipt for one committed peer handoff.
///
/// `committed_at` is the exact timestamp carried by the
/// [`Event::PeerHandoffCommitted`] event, so a caller can apply the same
/// cutoff to its own records (recordings, billing) as event consumers see.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerHandoffReceipt {
    pub previous_bridge_id: BridgeId,
    pub bridge_id: BridgeId,
    pub retained: ConnectionId,
    pub source: ConnectionId,
    pub target: ConnectionId,
    pub committed_at: chrono::DateTime<Utc>,
}

/// What a peer handoff commit does with the retired source Connection.
///
/// Used by [`Orchestrator::commit_peer_handoff_with_disposition`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum HandoffSourceDisposition {
    /// Leave the source Connection up, unbridged; the caller decides what
    /// happens to it (the behaviour of the other commit methods).
    Keep,
    /// End the source Connection with this reason once the replacement
    /// bridge is published.
    End(EndReason),
}

/// A handoff whose ownership-fenced commit was refused. The prepared routes
/// and the target reservation are handed back so the caller can retire them
/// in the same order as a pre-commit rollback.
struct RejectedPeerHandoff {
    error: RvoipError,
    prepared: PreparedCrossBridge,
    reservation: ReplacementDestinationReservation,
    outcome: PeerHandoffOutcome,
}

impl RejectedPeerHandoff {
    async fn stop(self) -> RvoipError {
        let Self {
            error,
            prepared,
            reservation,
            outcome,
        } = self;
        prepared.stop().await;
        drop(reservation);
        drop(outcome);
        error
    }
}

/// Poll a future exactly once without a runtime. `None` means the future
/// would have suspended; it is dropped, which runs its cancellation path.
fn poll_once<F: Future>(future: F) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match future.as_mut().poll(&mut context) {
        std::task::Poll::Ready(output) => Some(output),
        std::task::Poll::Pending => None,
    }
}

async fn run_bridged_data_worker(
    mut receiver: mpsc::Receiver<BridgedDataEnvelope>,
    target_adapter: Arc<dyn ConnectionAdapter>,
    policy: Arc<dyn DataMessageBridgePolicy>,
    terminal: tokio::sync::watch::Sender<Option<BridgedDataTerminalReason>>,
) {
    while let Some(envelope) = receiver.recv().await {
        let decision = catch_unwind(AssertUnwindSafe(|| {
            policy.decide(&envelope.source, &envelope.target, envelope.message)
        }));
        let message = match decision {
            Ok(BridgedDataMessageDecision::Forward(message)) => message,
            Ok(BridgedDataMessageDecision::Drop) => {
                metrics::counter!(
                    "rvoip_core_bridged_data_messages_dropped_total",
                    "reason" => "policy"
                )
                .increment(1);
                continue;
            }
            Err(_) => {
                metrics::counter!(
                    "rvoip_core_bridged_data_messages_dropped_total",
                    "reason" => "policy_panic"
                )
                .increment(1);
                let _ = terminal.send(Some(BridgedDataTerminalReason::PolicyPanicked));
                break;
            }
        };
        if message.validate().is_err() {
            metrics::counter!(
                "rvoip_core_bridged_data_messages_dropped_total",
                "reason" => "invalid_transform"
            )
            .increment(1);
            continue;
        }
        if target_adapter
            .send_data_message(envelope.target, message)
            .await
            .is_err()
        {
            metrics::counter!(
                "rvoip_core_bridged_data_messages_dropped_total",
                "reason" => "target_error"
            )
            .increment(1);
        } else {
            metrics::counter!("rvoip_core_bridged_data_messages_forwarded_total").increment(1);
        }
    }
}

struct DirectionalGraphSource {
    is_a: bool,
    connection_id: ConnectionId,
    stream: Arc<dyn crate::stream::MediaStream>,
    codec: crate::capability::CodecInfo,
    policy: MediaGraphPolicy,
    /// The media lane this source's graph runs on, if any (see
    /// [`media_graph_placement`]).
    placement: Option<tokio::runtime::Handle>,
    /// Whether a placed graph delivers inline (see
    /// [`bridge_lane_inline_delivery`]).
    lane_inline: bool,
}

/// Whether a bridge between streams with these lanes delivers inline on the
/// lane its graphs run on: only with
/// [`crate::Config::lane_inline_graph_delivery`], and only when exactly one
/// side publishes a lane (a SIP leg bridged to an in-process AI, WebRTC or
/// WebSocket leg). Bridges between two laned legs keep the queued path.
fn bridge_lane_inline_delivery(
    enabled: bool,
    a_lane: Option<&crate::stream::MediaLanePlacement>,
    b_lane: Option<&crate::stream::MediaLanePlacement>,
) -> bool {
    enabled && a_lane.is_some() != b_lane.is_some()
}

/// Start a directional bridge graph where [`media_graph_placement`] put it.
fn start_directional_media_graph(
    receiver: tokio::sync::mpsc::Receiver<crate::stream::MediaFrame>,
    codec: crate::capability::CodecInfo,
    policy: MediaGraphPolicy,
    placement: Option<tokio::runtime::Handle>,
    lane_inline: bool,
) -> Result<MediaGraphHandle> {
    match placement {
        Some(lane) if lane_inline => {
            crate::media_graph::start_media_graph_lane_inline(receiver, codec, policy, &lane)
        }
        placement => start_media_graph_on(receiver, codec, policy, placement.as_ref()),
    }
}

/// Where the media graph that reads from a stream with `source_lane` and
/// writes into a stream with `target_lane` runs.
///
/// - A source with a media lane (a SIP leg) keeps its graph on that lane,
///   next to the inbound pump that feeds it, if it hosts reader graphs.
/// - A source without one (an in-process AI, for example) gets its graph on
///   the target's lane, next to the outbound pump it feeds, if the target
///   hosts writer graphs.
/// - Otherwise (and whenever the source has a lane but does not host reader
///   graphs) the graph runs on the caller's runtime, as before.
///
/// Streams that publish no lane (the default) never place a graph.
fn media_graph_placement(
    source_lane: Option<crate::stream::MediaLanePlacement>,
    target_lane: Option<crate::stream::MediaLanePlacement>,
) -> Option<tokio::runtime::Handle> {
    match (source_lane, target_lane) {
        (Some(source), _) => source.host_reader_graphs.then_some(source.handle),
        (None, Some(target)) => target.host_writer_graphs.then_some(target.handle),
        (None, None) => None,
    }
}

struct ReservedDirectionalGraphSource {
    source: DirectionalGraphSource,
    transport: Transport,
    lifecycle: ConnectionLifecycleTicket,
    receiver: MediaReceiverReservation,
}

// Amazon Connect's Chime WebRTC sender can briefly stop draining outbound
// media while its contact and DTLS/SRTP state converge. The graph remains
// bounded and drop-oldest during that pause; only slow-consumer eviction is
// delayed from one second to five seconds of 20 ms audio.
const AMAZON_CONNECT_MINIMUM_EVICTION_SAMPLES: usize = 250;

fn directional_bridge_media_graph_policy(left: Transport, right: Transport) -> MediaGraphPolicy {
    let mut policy = MediaGraphPolicy::default();
    if matches!(left, Transport::AmazonConnect) || matches!(right, Transport::AmazonConnect) {
        policy.minimum_eviction_samples = AMAZON_CONNECT_MINIMUM_EVICTION_SAMPLES;
    }
    policy
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum PeriodicTaskKind {
    MediaQuality,
    IdleCloser,
    Capacity,
}

/// One live worker per [`PeriodicTaskKind`], plus room for one finished
/// (exited or panicked) worker per kind that the supervisor has not reaped
/// yet, so restarting a dead worker never trips the capacity bound.
const PERIODIC_TASK_CAPACITY: usize = 6;

pub struct Orchestrator {
    pub config: Config,
    pub bridges: BridgeManager,
    /// Cross-transport bridges — siblings of `bridges` (which holds the
    /// SIP-fast-path `BridgeHandle`s from media-core). Dropping a handle
    /// from this map aborts its two pump tasks.
    cross_bridges: Arc<DashMap<BridgeId, CrossBridgeHandle>>,
    /// Bounded data-message routes paired one-to-one with cross bridges.
    cross_bridge_data_routes: Arc<DashMap<BridgeId, CrossBridgeDataRoute>>,
    /// Atomic connection ownership for both pending and active cross bridges.
    cross_bridge_owners: Arc<DashMap<ConnectionId, BridgeId>>,
    bridge_ownership_lock: Arc<Mutex<()>>,
    /// One graph per source Connection. Each graph owns that Connection's
    /// single-take `frames_in()` receiver and supports dynamic call,
    /// recording, UCTP, and MOQT sinks.
    media_graphs: Arc<DashMap<ConnectionId, MediaGraphHandle>>,
    /// Per-connection first-use serialization. Entries live only as long as
    /// the tracked Connection, so slow initialization on one call never
    /// blocks independent calls and the lock table remains bounded.
    media_graph_inits: Arc<DashMap<ConnectionId, Arc<tokio::sync::Mutex<()>>>>,
    #[cfg(feature = "test-hooks")]
    replacement_preparation_test_gate: OnceLock<Arc<ReplacementPreparationTestGate>>,
    pub admission: Arc<Semaphore>,
    /// Bounds the number of provisional outbound routes that may await a
    /// durable application bind at once.
    prepared_outbound_capacity: Arc<Semaphore>,
    prepared_outbound_capacity_total: usize,
    /// One lazily-started owner for preparation deadlines and bounded adapter
    /// cleanup tasks. Tickets enqueue decisions; they never detach cleanup
    /// work themselves.
    prepared_outbound_supervisor: PreparedOutboundSupervisor,
    prepared_outbound_draining: AtomicBool,
    prepared_outbound_drained: AtomicBool,
    /// Owns adapter normalizers and asynchronous connection side effects so
    /// shutdown can abort and join them deterministically.
    connection_lifecycle_tasks: ConnectionLifecycleTaskSupervisor,
    /// Hang-ups started by ending a Session. Each is bounded by that end's
    /// time limit and outlives a caller that stops waiting.
    session_hangup_tasks: ConnectionLifecycleTaskSupervisor,
    /// Wakes callers waiting for another caller's Session end.
    session_ended: Notify,
    periodic_tasks: ConnectionLifecycleTaskSupervisor,
    /// Abort handle of the most recent worker per periodic kind. A kind is
    /// running only while its handle reports unfinished, so a worker that
    /// exits or panics can be started again.
    periodic_workers: Mutex<HashMap<PeriodicTaskKind, tokio::task::AbortHandle>>,
    playback_tasks: ConnectionLifecycleTaskSupervisor,
    playback_routes:
        Arc<DashMap<crate::ids::PlaybackId, (ConnectionId, tokio_util::sync::CancellationToken)>>,
    /// Safe self-reference used by opaque tickets without requiring every
    /// existing command method to change its `&self` receiver to `&Arc<Self>`.
    self_weak: OnceLock<Weak<Orchestrator>>,
    /// Test hook: holds `finish_connection_teardown` open for one connection.
    #[cfg(test)]
    teardown_progress_test_gate: Mutex<Option<(ConnectionId, Arc<Notify>, Arc<Notify>)>>,
    adapters: Arc<DashMap<Transport, Arc<dyn ConnectionAdapter>>>,
    /// Transport reservations for adapter registrations whose callbacks are
    /// in progress. Trait methods are never called while this lock is held.
    adapter_registrations: Mutex<HashSet<Transport>>,
    /// Optional fail-closed policy channel installed before any adapter.
    inbound_admission_gate: OnceLock<InboundAdmissionGate>,
    /// Optional authoritative call-state stream. A closed receiver degrades
    /// the process permanently; the compatibility broadcast remains
    /// observability-only.
    operational_event_stream: OnceLock<OperationalEventStream>,
    /// Linearizes lifecycle mutation and authoritative publication across
    /// adapter event loops and direct terminal fallbacks. No task is spawned
    /// for this stream; bounded receiver backpressure is applied here.
    operational_event_order: TokioMutex<()>,
    /// Serializes the brief cross-map connection/lifecycle commit windows.
    /// No guard crosses an await; media and steady-state event paths do not
    /// acquire it.
    connection_registry_lock: Mutex<()>,
    connection_id_budget: AtomicUsize,
    bounded_connection_lifecycles: AtomicBool,
    connection_lifecycle_started: AtomicBool,
    connections: Arc<DashMap<ConnectionId, ConnectionEntry>>,
    /// Generation-checked setup commit barrier. Async setup can do slow work
    /// without holding a mutex, then atomically commit only if every source is
    /// still on the generation captured before setup began. Retired IDs stay
    /// as process-lifetime tombstones in compatibility mode. Bounded mode
    /// fences queued clones intrinsically and releases records after teardown.
    connection_lifecycles: Arc<DashMap<ConnectionId, Arc<Mutex<ConnectionLifecycleState>>>>,
    /// Adapter routes that may still exist after their core lifecycle and
    /// secrets have been synchronously retired. A successful reject/end or a
    /// later terminal event removes the quarantine entry.
    adapter_cleanup_quarantines: Arc<DashMap<ConnectionId, AdapterCleanupQuarantine>>,
    events: broadcast::Sender<Event>,
    /// Optional bounded cross-crate publication. A single lazily-started FIFO
    /// worker publishes normalized events without peer-controlled task growth.
    cross_crate_publisher: Option<Arc<CrossCrateEventPublisher>>,
    /// Per-Session multi-party subscription routing tables. v0.x MP1 lands
    /// the data structure + API; MP2 wires the UCTP coordinator to call
    /// `add_subscription` on `stream.subscribe`; MP3 wires the media-path
    /// fanout that consults `subscribers_for`. See INTERFACE_DESIGN.md
    /// §10.6 and CONVERSATION_PROTOCOL.md §7.7.
    subscriptions: Arc<crate::subscriptions::SubscriptionRegistry>,
    /// Process-shared publisher registry — `(SessionId, strm_id) -> publisher
    /// ConnectionId`. Populated by the publishing coordinator at
    /// `stream.opened` time (MP2.6); consumed by the subscribing
    /// coordinator's `OrchestratorSubscriptionHandler` to resolve
    /// `stream.subscribe` requests. Lazily initialized via
    /// [`publisher_registry`].
    publisher_registry: std::sync::OnceLock<Arc<crate::subscriptions::PublisherRegistry>>,
    /// Per-(sid, subscriber, publisher, publisher_strm_id) →
    /// subscriber-side MediaStream allocated lazily by
    /// [`Self::fanout_frame`] (plan §12 MP3c / G4). The MediaStream is
    /// obtained via [`crate::adapter::ConnectionAdapter::allocate_subscriber_stream`]
    /// the first time a frame is fanned out on that subscription;
    /// subsequent fanouts reuse the same stream so the subscriber sees
    /// each publisher's media on a stable `stream_local_id`.
    ///
    /// For adapters that return `NotImplemented` (SIP, WebRTC, anything
    /// not UCTP-family) the map stays unused and `fanout_frame` falls
    /// back to the legacy pick-by-kind path so single-publisher rooms
    /// keep working everywhere.
    ///
    /// Keyed by `(Session, subscriber, publisher, stream)`, looked up by
    /// reference so the per-frame read allocates nothing.
    subscriber_streams: Arc<crate::subscriptions::SubscriberStreamCache>,
    /// Layered publisher sources and per-subscriber layer choices,
    /// consulted by [`Self::fanout_frame`]. Empty unless an application
    /// registers layers.
    stream_layers: Arc<crate::subscriptions::StreamLayerTable>,
    /// Per-Conversation live state (P1). Lookup key is the
    /// `ConversationId` returned by [`open_conversation`]. Each value is
    /// individually `RwLock`ed so lifecycle ops on different
    /// Conversations don't serialize through one global lock. The
    /// per-Conversation lock is held only for the brief read/mutate
    /// window inside a lifecycle method — never across an `.await`.
    conversations: Arc<DashMap<ConversationId, Arc<RwLock<Conversation>>>>,
    /// Ordered, best-effort copy of `conversations` into
    /// `Config::conversation_store` (when mirroring is enabled).
    conversation_mirror: crate::conversation_mirror::ConversationMirror,
    /// Per-Session live state (P1). Same locking discipline as
    /// `conversations`. Population by [`start_session`]; removal happens
    /// when the orchestrator forgets the last Connection bound to the
    /// Session (via the auto-end path in `detach_connection_from_session`)
    /// or on explicit [`end_session`] + later close.
    sessions: Arc<DashMap<SessionId, Arc<RwLock<Session>>>>,
    /// Reverse index `ConnectionId → SessionId`. Populated by
    /// [`route_inbound_connection`] when `InboundAction::Accept` carries
    /// a `session_id`; cleared in `forget_connection`. Drives
    /// [`session_of`] (P1.12) and the auto-end-on-last-leave path
    /// (P1.10).
    sessions_by_connection: Arc<DashMap<ConnectionId, SessionId>>,
    /// P3 — per-Session vCon builder.
    session_vcons: Arc<DashMap<SessionId, Arc<crate::vcon::DefaultVconBuilder>>>,
    /// P5 — provider registry (name → `Arc<dyn Provider>`). Populated
    /// by `register_asr_provider` etc. before `attach_ai` /
    /// `start_recording` / `start_transcription` resolve the name.
    asr_providers: Arc<DashMap<String, Arc<dyn crate::harness::AsrProvider>>>,
    tts_providers: Arc<DashMap<String, Arc<dyn crate::harness::TtsProvider>>>,
    dialog_providers: Arc<DashMap<String, Arc<dyn crate::harness::DialogProvider>>>,
    recording_sinks: Arc<DashMap<String, Arc<dyn crate::harness::RecordingSink>>>,
    recording_sink_factories: Arc<DashMap<String, Arc<dyn crate::harness::RecordingSinkFactory>>>,
    conferences: Arc<DashMap<crate::conference::ConferenceId, Arc<crate::conference::Conference>>>,
    /// P5 — live recording sessions. Drop the JoinHandle on
    /// `stop_recording` to abort the pump.
    recordings: Arc<DashMap<crate::ids::RecordingId, RecordingHandle>>,
    /// P5 — live transcription sessions.
    transcriptions: Arc<DashMap<crate::ids::TranscriptionId, TranscriptionHandle>>,
    /// P5 — live AI attachments.
    ai_attachments: Arc<DashMap<crate::ids::AiAttachmentId, AiAttachmentHandle>>,
    /// Input queues of the AI attachments that accept DTMF.
    ai_inputs: Arc<crate::ai_input::AiInputRoutes>,
    /// P5 — per-listener channel receivers (for `ListenerSink::Channel`).
    listener_channels: Arc<
        DashMap<
            crate::ids::ListenerId,
            std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<crate::stream::MediaFrame>>>,
        >,
    >,
    /// P5 — abort handles for live listener tasks. `detach` /
    /// listener-target Connection ending fires the abort so the
    /// forwarder task doesn't leak after its source dies. Bug-fix
    /// round of the gap-plan completion sweep.
    listener_tasks: Arc<DashMap<crate::ids::ListenerId, MediaTaskHandle>>,
    /// P9 — per-Session quality accumulator. Each `AdapterEvent::Quality`
    /// updates the aggregator for the Session that owns the
    /// Connection; `end_session` snapshots + fills
    /// `SessionEnded.report`.
    session_quality: Arc<DashMap<SessionId, QualityAggregator>>,
    /// P6 — per-tenant quotas. Empty map = unlimited everywhere.
    tenant_quotas: Arc<DashMap<TenantId, crate::config::TenantQuotas>>,
    /// P6 — per-tenant Conversation index.
    conversations_by_tenant: Arc<DashMap<TenantId, dashmap::DashSet<ConversationId>>>,
    /// V2.B — per-tenant admission semaphores. When a tenant has a
    /// quota for `max_concurrent_recordings`, an `Arc<Semaphore>` is
    /// installed here with that capacity; `start_recording` acquires
    /// an `OwnedSemaphorePermit` that lives in the `RecordingHandle`
    /// and is released by Drop on `stop_recording`. Absent entry =
    /// unlimited (no admission check). Replaces the DashMap-shard-
    /// contention-bound check-then-increment from v1.
    tenant_quota_update_lock: Mutex<()>,
    recording_sems: Arc<DashMap<TenantId, Arc<Semaphore>>>,
    ai_sems: Arc<DashMap<TenantId, Arc<Semaphore>>>,
    /// Per-tenant count of Sessions holding an admission reservation. Every
    /// tenant is counted, with or without a quota, so a quota installed later
    /// sees the live Sessions.
    session_admissions: Arc<DashMap<TenantId, Arc<AtomicUsize>>>,
    /// The admission reservation owned by each nonterminal Session. Removing
    /// the entry releases the reservation exactly once.
    session_reservations: Arc<DashMap<SessionId, SessionReservation>>,
    /// Upper bound, in milliseconds, on cooperative provider teardown for an
    /// AI attachment or transcription before its task is aborted.
    provider_teardown_timeout_ms: std::sync::atomic::AtomicU64,
    /// Whether AI activity events carry content (transcript text, tool
    /// arguments). Off by default.
    ai_activity_content: AtomicBool,
    /// Retained AI-attachment teardowns, joined by `drain_ai_attachments`.
    ai_teardown_tasks: ProviderTeardownTasks,
    /// Retained transcription teardowns, joined by `drain_transcriptions`.
    transcription_teardown_tasks: ProviderTeardownTasks,
    /// Set by `drain_ai_attachments`; `attach_ai` is refused afterwards.
    ai_draining: AtomicBool,
    /// Set by `drain_transcriptions`; `start_transcription` is refused
    /// afterwards.
    transcriptions_draining: AtomicBool,
    /// Cancelled by a transcription drain. A start still waiting in
    /// `open_stream` stops waiting, and its stream is closed if it opens.
    transcription_drain: CancellationToken,
    /// Set by `drain_sessions`; `start_session` is refused afterwards.
    sessions_draining: AtomicBool,
    /// Sessions waiting out `Config::session_grace_period` with no
    /// Connection, with their open grace window. Written under the
    /// Session's lock.
    session_grace: Arc<DashMap<SessionId, GraceWindow>>,
    /// Source of grace-window generations.
    session_grace_generation: std::sync::atomic::AtomicU64,
    /// Recordings started under each Session, with the Connections each one
    /// taps. Drained when the Session's vCon is finalized so every recording
    /// can be linked to it with `Event::RecordingVconLinked`.
    session_recordings: Arc<DashMap<SessionId, Vec<(crate::ids::RecordingId, Vec<ConnectionId>)>>>,
    /// Who each Session recording tapped, through which Connection and
    /// when; reported as `RecordingParticipantProvenance` with the vCon.
    recording_spans: Arc<DashMap<crate::ids::RecordingId, Vec<RecordingTapSpan>>>,
    /// Transcriptions whose target is a whole Session, so Connections that
    /// join later get their own ASR stream.
    session_transcriptions: Arc<DashMap<SessionId, Vec<crate::ids::TranscriptionId>>>,
    /// Observer routes retired on purpose while their attachment keeps
    /// running. Their terminal state must not tear the attachment down.
    retired_tap_routes: Arc<dashmap::DashSet<MediaRouteId>>,
    /// Live Session-scoped recordings and transcriptions. While zero, a
    /// Connection joining a Session skips the coverage lookups entirely.
    session_observers: Arc<AtomicUsize>,
    /// Live Connection-scoped recordings, transcriptions and listeners, the
    /// observers a same-participant handoff can move. While zero, a handoff
    /// commit skips the follow scan entirely.
    connection_observers: Arc<AtomicUsize>,
}

/// One Session's share of its tenant's `max_concurrent_sessions`. Dropping it
/// returns the slot.
pub(crate) struct SessionReservation {
    in_use: Arc<AtomicUsize>,
}

impl Drop for SessionReservation {
    fn drop(&mut self) {
        self.in_use.fetch_sub(1, Ordering::AcqRel);
    }
}

/// P5 — internal handles for live attachments.
pub(crate) struct RecordingHandle {
    pub sink: Arc<dyn crate::harness::RecordingSink>,
    pub media: MediaTapHandle,
    pub connection_ids: Vec<ConnectionId>,
    /// Strict pause fence shared by every per-Connection pump.
    pub pause: Arc<RecordingPause>,
    /// Set once a sink write fails, so loss is reported once per recording.
    pub write_failed: Arc<AtomicBool>,
    /// The Session for a `RecordingTarget::Session` recording; Connections
    /// that join it later are tapped too. `None` for a single Connection.
    pub session_id: Option<SessionId>,
    /// Connections tapped, or being tapped, by this recording.
    pub covered: Arc<Mutex<HashSet<ConnectionId>>>,
    /// V2.B — admission permit; held while recording is live, released
    /// automatically on Drop (i.e. on `stop_recording` removal). `None`
    /// when the tenant had no `max_concurrent_recordings` quota at
    /// start time.
    pub _permit: Option<tokio::sync::OwnedSemaphorePermit>,
    /// Counts this recording among the live Session observers while it is
    /// Session-scoped, or among the Connection observers otherwise.
    pub _observer: ObserverCount,
    /// The Session vCon this recording will belong to, fixed at start.
    pub vcon_ref: Option<crate::vcon::VconRef>,
}
pub(crate) struct TranscriptionHandle {
    pub media: MediaTapHandle,
    /// The shared state of a per-segment run; `None` for a run started by the
    /// older starts, which emit `TranscriptTurn`.
    pub segments: Option<Arc<SegmentRun>>,
    /// Every Connection with its own ASR stream in this transcription.
    pub connection_ids: Vec<ConnectionId>,
    /// The Session for a `RecordingTarget::Session` transcription.
    pub session_id: Option<SessionId>,
    pub provider: Arc<dyn crate::harness::AsrProvider>,
    pub provider_name: String,
    /// Connections transcribed, or being attached, by this transcription.
    pub covered: Arc<Mutex<HashSet<ConnectionId>>>,
    /// Each leg's own stop token, a child of the transcription's.
    pub leg_stops: HashMap<ConnectionId, CancellationToken>,
    /// Counts this transcription among the live Session observers while it
    /// is Session-scoped, or among the Connection observers otherwise.
    pub _observer: ObserverCount,
}

/// One live observer in a count; dropping it takes it out again.
pub(crate) struct ObserverCount(Arc<AtomicUsize>);

impl ObserverCount {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(count))
    }
}

impl Drop for ObserverCount {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One Connection's stretch in a recording, for participant provenance.
#[derive(Clone)]
pub(crate) struct RecordingTapSpan {
    connection_id: ConnectionId,
    participant_id: ParticipantId,
    started_at: chrono::DateTime<Utc>,
    ended_at: Option<chrono::DateTime<Utc>>,
}

/// Bound on waiting for every recording pump to acknowledge a pause.
const RECORDING_PAUSE_ACK_TIMEOUT: Duration = Duration::from_secs(3);

/// Strict pause fence for one recording.
///
/// Each pump marks itself busy before it checks the flag and idle after its
/// sink write. `pause` sets the flag and then waits until no pump is busy.
/// Both sides use sequentially consistent ordering, so a pump either sees
/// the flag and skips the frame, or `pause` sees the pump busy and waits for
/// that write to finish. After `pause_recording` returns no further frame
/// reaches the sink until resume. A pump pays two atomic stores and two
/// atomic loads per frame: no lock, allocation or wakeup registration.
pub(crate) struct RecordingPause {
    paused: AtomicBool,
    /// Pauses currently waiting for busy pumps to go idle.
    waiting: AtomicUsize,
    pumps: Mutex<Vec<Arc<AtomicBool>>>,
    idle: tokio::sync::Notify,
}

impl RecordingPause {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            paused: AtomicBool::new(false),
            waiting: AtomicUsize::new(0),
            pumps: Mutex::new(Vec::new()),
            idle: tokio::sync::Notify::new(),
        })
    }

    /// Register a pump. It starts idle; dropping the returned slot (the
    /// pump exiting, or its task being aborted) unregisters it.
    fn register_pump(self: &Arc<Self>) -> RecordingPumpSlot {
        let busy = Arc::new(AtomicBool::new(false));
        self.pumps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Arc::clone(&busy));
        RecordingPumpSlot {
            pause: Arc::clone(self),
            busy,
        }
    }

    /// Mark the pump busy and report whether it may write: `false` while
    /// paused, in which case the pump is already idle again.
    fn enter(&self, busy: &AtomicBool) -> bool {
        busy.store(true, Ordering::SeqCst);
        if self.paused.load(Ordering::SeqCst) {
            self.leave(busy);
            return false;
        }
        true
    }

    /// Mark the pump idle, waking a waiting pause if there is one.
    fn leave(&self, busy: &AtomicBool) {
        busy.store(false, Ordering::SeqCst);
        if self.waiting.load(Ordering::SeqCst) > 0 {
            self.idle.notify_waiters();
        }
    }

    /// Forget a pump that has exited.
    fn retire(&self, busy: &Arc<AtomicBool>) {
        self.leave(busy);
        self.pumps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|pump| !Arc::ptr_eq(pump, busy));
    }

    /// Pause and wait (bounded) until no pump is inside a sink write.
    /// Returns `false` when a pump stayed inside one write past the bound;
    /// that write began before the pause and no later frame is written.
    async fn pause(&self) -> bool {
        self.paused.store(true, Ordering::SeqCst);
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let deadline = tokio::time::Instant::now() + RECORDING_PAUSE_ACK_TIMEOUT;
        let drained = loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let busy = self
                .pumps
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .any(|pump| pump.load(Ordering::SeqCst));
            if !busy {
                break true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                break false;
            }
        };
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        drained
    }

    fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }
}

/// One pump's registration with a [`RecordingPause`]. Dropping it
/// unregisters the pump, so an aborted pump never holds a pause up.
pub(crate) struct RecordingPumpSlot {
    pause: Arc<RecordingPause>,
    busy: Arc<AtomicBool>,
}

impl RecordingPumpSlot {
    /// Mark the pump busy for one sink write, or `None` while paused. The
    /// pump is idle again when the guard drops, including when the write is
    /// cancelled by an abort.
    fn enter(&self) -> Option<RecordingPumpBusy<'_>> {
        self.pause
            .enter(&self.busy)
            .then_some(RecordingPumpBusy(self))
    }
}

impl Drop for RecordingPumpSlot {
    fn drop(&mut self) {
        self.pause.retire(&self.busy);
    }
}

/// A pump inside one sink write; see [`RecordingPumpSlot::enter`].
pub(crate) struct RecordingPumpBusy<'a>(&'a RecordingPumpSlot);

impl Drop for RecordingPumpBusy<'_> {
    fn drop(&mut self) {
        self.0.pause.leave(&self.0.busy);
    }
}

/// A graph route owned by an observer attachment. Dropping it removes only
/// that observer from the reusable source graph; bridge and broadcast routes
/// remain intact.
pub(crate) struct MediaTapRoute {
    route: Option<ManagedMediaRoute>,
}

impl MediaTapRoute {
    fn new(route: ManagedMediaRoute) -> Self {
        Self { route: Some(route) }
    }

    fn status(&self) -> Option<MediaGraphRouteStatus> {
        self.route.as_ref().map(ManagedMediaRoute::status)
    }

    fn take(&mut self) -> Option<ManagedMediaRoute> {
        self.route.take()
    }

    fn detach(&mut self) {
        self.route.take();
    }
}

impl Drop for MediaTapRoute {
    fn drop(&mut self) {
        self.detach();
    }
}

#[derive(Default)]
pub(crate) struct MediaTapHandle {
    routes: Vec<MediaTapRoute>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// The source Connection of each route, where the owner recorded it;
    /// parallel to `routes` and `tasks`.
    connections: Vec<Option<ConnectionId>>,
    /// Cooperative stop signal for tasks that own provider resources and
    /// must release them (for example `AsrStream::close`) before exiting.
    shutdown: tokio_util::sync::CancellationToken,
}

/// Default bound on cooperative provider teardown. See
/// [`Orchestrator::set_provider_teardown_timeout`].
const DEFAULT_PROVIDER_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Tasks and routes taken out of a [`MediaTapHandle`] by
/// [`MediaTapHandle::begin_cooperative_stop`]. The tasks have been signalled
/// but not aborted; [`Self::finish`] waits for them under a deadline.
pub(crate) struct CooperativeStop {
    routes: Vec<ManagedMediaRoute>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl CooperativeStop {
    /// Remove the graph routes, then wait for every signalled task to finish
    /// its own cleanup. A task still running at the deadline is aborted.
    async fn finish(self, timeout: Duration) -> std::result::Result<(), ProviderTeardownFailure> {
        let deadline = tokio::time::Instant::now() + timeout;
        for route in self.routes {
            let _ = route.remove().await;
        }
        let mut outcome = Ok(());
        for mut task in self.tasks {
            match tokio::time::timeout_at(deadline, &mut task).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    if outcome.is_ok() {
                        outcome = Err(ProviderTeardownFailure::TaskFailed);
                    }
                }
                Err(_) => {
                    task.abort();
                    outcome = Err(ProviderTeardownFailure::TimedOut);
                }
            }
        }
        outcome
    }
}

impl MediaTapHandle {
    fn push(&mut self, route: MediaTapRoute, task: tokio::task::JoinHandle<()>) {
        self.routes.push(route);
        self.tasks.push(task);
        self.connections.push(None);
    }

    /// Like [`Self::push`], recording which Connection the route taps so
    /// that one leg can later be retired on its own.
    fn push_for(
        &mut self,
        connection_id: ConnectionId,
        route: MediaTapRoute,
        task: tokio::task::JoinHandle<()>,
    ) {
        self.routes.push(route);
        self.tasks.push(task);
        self.connections.push(Some(connection_id));
    }

    /// Graph route ids of the routes tapping `connection_id`.
    fn route_ids_for(&self, connection_id: &ConnectionId) -> Vec<MediaRouteId> {
        self.routes
            .iter()
            .zip(&self.connections)
            .filter(|(_, tapped)| tapped.as_ref() == Some(connection_id))
            .filter_map(|(route, _)| route.status().map(|status| status.id().clone()))
            .collect()
    }

    /// Take the routes and tasks tapping `connection_id` out of this handle.
    fn take_for(
        &mut self,
        connection_id: &ConnectionId,
    ) -> Vec<(MediaTapRoute, tokio::task::JoinHandle<()>)> {
        let mut taken = Vec::new();
        let mut index = 0;
        while index < self.connections.len() {
            if self.connections[index].as_ref() == Some(connection_id) {
                self.connections.remove(index);
                taken.push((self.routes.remove(index), self.tasks.remove(index)));
            } else {
                index += 1;
            }
        }
        taken
    }

    /// A token that is cancelled when this handle begins a cooperative stop.
    fn shutdown_token(&self) -> tokio_util::sync::CancellationToken {
        self.shutdown.clone()
    }

    /// Signal every task to stop and take ownership of the tasks and routes
    /// without aborting anything, so a task can still await its provider's
    /// cleanup. Dropping the handle afterwards is a no-op.
    fn begin_cooperative_stop(&mut self) -> CooperativeStop {
        self.shutdown.cancel();
        self.connections.clear();
        CooperativeStop {
            routes: self
                .routes
                .drain(..)
                .filter_map(|mut route| route.take())
                .collect(),
            tasks: self.tasks.drain(..).collect(),
        }
    }

    fn stop(&mut self) {
        drop(self.begin_stop());
    }

    fn statuses(&self) -> Vec<MediaGraphRouteStatus> {
        self.routes
            .iter()
            .filter_map(MediaTapRoute::status)
            .collect()
    }

    /// Like [`Self::statuses`], with the Connection each route taps.
    fn leg_statuses(&self) -> Vec<(Option<ConnectionId>, MediaGraphRouteStatus)> {
        // `routes`, `tasks` and `connections` change together (push, push_for,
        // take_for, and each stop clears them together), so index i is one leg.
        debug_assert_eq!(self.routes.len(), self.connections.len());
        self.routes
            .iter()
            .zip(&self.connections)
            .filter_map(|(route, connection)| {
                route.status().map(|status| (connection.clone(), status))
            })
            .collect()
    }

    fn begin_stop(&mut self) -> Vec<ManagedMediaRoute> {
        self.connections.clear();
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.routes
            .drain(..)
            .filter_map(|mut route| route.take())
            .collect()
    }

    async fn stop_and_wait(&mut self) {
        let routes = self.begin_stop();
        for route in routes {
            let _ = route.remove().await;
        }
    }

    /// Stop accepting recording frames, let every graph queue reach its
    /// consumer, and wait for the consumers to finish writing before the sink
    /// is closed. A bounded wait prevents a misbehaving external sink from
    /// stalling recording teardown forever.
    async fn drain_and_wait(&mut self) -> bool {
        self.connections.clear();
        let routes = self
            .routes
            .drain(..)
            .filter_map(|mut route| route.take())
            .collect::<Vec<_>>();
        let mut complete = true;
        for route in routes {
            match route.drain().await {
                Ok(true) => {}
                Ok(false) | Err(_) => complete = false,
            }
        }
        for mut task in self.tasks.drain(..) {
            match tokio::time::timeout(Duration::from_secs(3), &mut task).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => complete = false,
                Err(_) => {
                    complete = false;
                    task.abort();
                }
            }
        }
        complete
    }
}

impl Drop for MediaTapHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) struct MediaTaskHandle {
    abort: tokio::task::AbortHandle,
    connection_ids: Vec<ConnectionId>,
    /// Present for a Connection-targeted listener, which moves with a
    /// same-participant handoff.
    follow: Option<ListenerFollow>,
    /// Counts a Connection-targeted listener among the Connection observers.
    _connection_observer: Option<ObserverCount>,
}

/// Lets a same-participant handoff move a Connection-targeted listener.
pub(crate) struct ListenerFollow {
    /// `(from, to)`: tap `to`, then stop tapping `from`.
    moves: tokio::sync::mpsc::UnboundedSender<(ConnectionId, ConnectionId)>,
}

impl Drop for MediaTaskHandle {
    fn drop(&mut self) {
        self.abort.abort();
    }
}
/// P9 — running aggregator for per-Session quality samples.
/// Accumulated by `handle_adapter_event` on `AdapterEvent::Quality`
/// and snapshotted by `end_session` to populate
/// `Event::SessionEnded.report`.
#[derive(Default)]
pub(crate) struct QualityAggregator {
    pub samples: usize,
    pub jitter_ms_sum: f64,
    pub packet_loss_pct_sum: f64,
    pub mos_sum: f64,
    pub mos_samples: usize,
    pub codec: Option<String>,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl std::fmt::Debug for QualityAggregator {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("QualityAggregator")
            .field("samples", &self.samples)
            .field("jitter_ms_sum", &self.jitter_ms_sum)
            .field("packet_loss_pct_sum", &self.packet_loss_pct_sum)
            .field("mos_sum", &self.mos_sum)
            .field("mos_samples", &self.mos_samples)
            .field("codec_present", &self.codec.is_some())
            .field("codec_bytes", &self.codec.as_ref().map_or(0, String::len))
            .field("started_at", &self.started_at)
            .finish()
    }
}

/// Average per-stream readings into one per-connection reading. Optional
/// fields average only over the streams that carry them, so a stream without
/// RTCP neither hides nor dilutes another stream's RTT or peer report.
fn average_quality_snapshots(
    snapshots: &[crate::stream::QualitySnapshot],
) -> Option<crate::stream::QualitySnapshot> {
    if snapshots.is_empty() {
        return None;
    }
    fn mean(values: impl Iterator<Item = f32>) -> Option<f32> {
        let (sum, n) = values.fold((0.0f32, 0usize), |(sum, n), v| (sum + v, n + 1));
        (n > 0).then(|| sum / n as f32)
    }
    Some(crate::stream::QualitySnapshot {
        jitter_ms: mean(snapshots.iter().map(|s| s.jitter_ms)).unwrap_or_default(),
        packet_loss_pct: mean(snapshots.iter().map(|s| s.packet_loss_pct)).unwrap_or_default(),
        mos: mean(snapshots.iter().filter_map(|s| s.mos)),
        rtt_ms: mean(snapshots.iter().filter_map(|s| s.rtt_ms)),
        remote_packet_loss_pct: mean(snapshots.iter().filter_map(|s| s.remote_packet_loss_pct)),
        remote_jitter_ms: mean(snapshots.iter().filter_map(|s| s.remote_jitter_ms)),
    })
}

/// Average the readings of the streams that have measured anything. A
/// stream that has never reported would contribute zeros, and zeros read as
/// flawless, so it is skipped.
fn measured_connection_quality(
    streams: &[Arc<dyn crate::stream::MediaStream>],
) -> Option<crate::stream::QualitySnapshot> {
    let snapshots: Vec<_> = streams
        .iter()
        .filter(|stream| stream.has_quality_measurement())
        .map(|stream| stream.quality_snapshot())
        .collect();
    average_quality_snapshots(&snapshots)
}

impl QualityAggregator {
    pub fn add(&mut self, snap: &crate::stream::QualitySnapshot, codec: Option<String>) {
        self.samples += 1;
        self.jitter_ms_sum += snap.jitter_ms as f64;
        self.packet_loss_pct_sum += snap.packet_loss_pct as f64;
        if let Some(mos) = snap.mos {
            self.mos_sum += mos as f64;
            self.mos_samples += 1;
        }
        if self.codec.is_none() {
            self.codec = codec;
        }
        if self.started_at.is_none() {
            self.started_at = Some(chrono::Utc::now());
        }
    }
    pub fn finish(self) -> Option<crate::events::SessionQualityReport> {
        if self.samples == 0 {
            return None;
        }
        let avg_jitter = (self.jitter_ms_sum / self.samples as f64) as f32;
        let avg_loss = (self.packet_loss_pct_sum / self.samples as f64) as f32;
        let avg_mos = if self.mos_samples > 0 {
            Some((self.mos_sum / self.mos_samples as f64) as f32)
        } else {
            None
        };
        Some(crate::events::SessionQualityReport {
            mos: avg_mos,
            packet_loss_pct: avg_loss,
            jitter_ms: avg_jitter,
            rtt_ms: None,
            codec: self.codec,
            bitrate_bps: None,
            talk_pct: None,
            silence_pct: None,
            pdd_ms: None,
            ring_time_ms: None,
            setup_time_ms: None,
            hangup_reason: None,
        })
    }
}

/// Provider state an AI attachment task records for its teardown, in one
/// allocation shared between the task and the attachment handle.
#[derive(Default)]
pub(crate) struct AiProviderStatus {
    /// Set when a provider's `close` returns an error or runs out of time.
    close_failure: OnceLock<ProviderTeardownFailure>,
    /// Why the attachment ended, given to `DialogSession::close` and reported
    /// by [`Event::AiTerminated`]. The first cause recorded stands: whatever
    /// the attachment task saw, or what its teardown was triggered by.
    outcome: OnceLock<AiTerminalOutcome>,
    /// [`AI_PENDING`], then [`AI_ANNOUNCED`] once `AiAttached` is emitted or
    /// [`AI_ENDED_UNANNOUNCED`] if teardown claimed it first (it raced a
    /// drain): such an attachment ends without `AiTeardownFailed`/`AiDetached`.
    announce: AtomicU8,
}

/// What an AI attachment's dialog session is called for next.
enum AiDialogStep {
    Start,
    Input(crate::harness::DialogInputEvent),
    Turn(crate::harness::AsrResult),
    /// Only when the application turned partial results on.
    Partial(crate::harness::AsrResult),
    ToolResults(Vec<crate::harness::ToolResult>),
}

pub(crate) struct AiAttachmentHandle {
    pub media: MediaTapHandle,
    pub connection_id: ConnectionId,
    /// V2.B — admission permit; released once provider teardown finishes.
    pub _permit: Option<tokio::sync::OwnedSemaphorePermit>,
    /// What the attachment task observed about its provider, read at
    /// teardown.
    pub status: Arc<AiProviderStatus>,
    /// The Session and the AI Participant this attachment joined to it. The
    /// Participant leaves the Session when the attachment is removed.
    pub participant: Option<(SessionId, ParticipantId)>,
    /// Keeps DTMF routed to the attachment, when its dialog provider takes it.
    pub _input: Option<crate::ai_input::AiInputRegistration>,
}

const AI_PENDING: u8 = 0;
const AI_ANNOUNCED: u8 = 1;
const AI_ENDED_UNANNOUNCED: u8 = 2;

impl AiProviderStatus {
    /// Record why the attachment ended unless a cause is already recorded,
    /// and return the one that stands.
    fn end_with(&self, outcome: AiTerminalOutcome) -> AiTerminalOutcome {
        *self.outcome.get_or_init(|| outcome)
    }

    /// Claim the right to emit `AiAttached`; false once teardown claimed it.
    fn try_announce(&self) -> bool {
        self.announce
            .compare_exchange(
                AI_PENDING,
                AI_ANNOUNCED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Called once by teardown: whether the attachment was announced. An
    /// attachment not yet announced can no longer be.
    fn claim_for_teardown(&self) -> bool {
        self.announce
            .compare_exchange(
                AI_PENDING,
                AI_ENDED_UNANNOUNCED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
    }
}

/// Speaks for an AI attachment, until the caller interrupts.
struct AiReplyPlayer<'a> {
    orchestrator: &'a Orchestrator,
    connection_id: &'a ConnectionId,
    attachment_id: &'a crate::ids::AiAttachmentId,
    tts: &'a dyn crate::harness::TtsProvider,
    /// Cancelled when the attachment ends.
    stop: &'a tokio_util::sync::CancellationToken,
}

/// How a goodbye played by [`AiReplyPlayer::play_goodbye`] ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GoodbyeEnd {
    /// Played to the end, or there was nothing to play it on.
    Played,
    /// Speech synthesis or its audio failed.
    Failed,
    /// It ran out of time.
    TimedOut,
    /// The attachment was stopped while it played.
    Stopped,
}

/// Whether a reply can be cut off.
enum ReplyKind {
    /// The caller can interrupt it.
    Reply,
    /// Plays to the end unless the attachment stops, until `deadline`.
    Goodbye { deadline: tokio::time::Instant },
}

impl AiReplyPlayer<'_> {
    /// Synthesize and play one reply. Returns when it has finished, was cut
    /// off or dropped, failed, or the attachment ends.
    async fn play(
        &self,
        text: String,
        voice: Option<String>,
        input: &mut crate::ai_input::AiInputQueue,
        speech: &mut crate::ai_speech::AiSpeech<'_>,
        dialog: &mut OpenDialogSession,
    ) {
        // The caller pressed a key while this reply was being decided; it
        // would be cut off at once.
        if input.has_waiting() {
            Self::dropped(dialog, text);
            return;
        }
        self.speak(text, voice, ReplyKind::Reply, input, speech, dialog)
            .await;
    }

    /// Tell the session the caller cut `text` off before any of it was sent.
    fn dropped(dialog: &mut OpenDialogSession, text: String) {
        dialog
            .session()
            .reply_interrupted(crate::harness::InterruptedReply::new(text, 0));
    }

    /// Play a goodbye nobody can cut off, within `limit`.
    async fn play_goodbye(
        &self,
        text: String,
        voice: Option<String>,
        limit: Duration,
        input: &mut crate::ai_input::AiInputQueue,
        speech: &mut crate::ai_speech::AiSpeech<'_>,
        dialog: &mut OpenDialogSession,
    ) -> GoodbyeEnd {
        let deadline = tokio::time::Instant::now() + limit;
        self.speak(
            text,
            voice,
            ReplyKind::Goodbye { deadline },
            input,
            speech,
            dialog,
        )
        .await
    }

    async fn speak(
        &self,
        text: String,
        voice: Option<String>,
        kind: ReplyKind,
        input: &mut crate::ai_input::AiInputQueue,
        speech: &mut crate::ai_speech::AiSpeech<'_>,
        dialog: &mut OpenDialogSession,
    ) -> GoodbyeEnd {
        let (interruptible, deadline) = match kind {
            ReplyKind::Reply => (true, None),
            ReplyKind::Goodbye { deadline } => (false, Some(deadline)),
        };
        // Never fires for a reply.
        let out_of_time = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(out_of_time);
        // Resolve the destination first so synthesis targets its negotiated
        // codec.
        let destination = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return GoodbyeEnd::Stopped,
            _ = &mut out_of_time => return GoodbyeEnd::TimedOut,
            destination = self.orchestrator.ai_audio_stream(self.connection_id) => destination,
        };
        let reply = text.clone();
        // Speech drops a reply that is not playing yet, as a keypress does.
        // Biased, so a reply the caller already spoke over is not requested.
        let synthesized = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return GoodbyeEnd::Stopped,
            _ = input.arrived(), if interruptible && input.is_enabled() => {
                Self::dropped(dialog, reply);
                return GoodbyeEnd::Stopped;
            }
            _ = speech.arrived(), if interruptible => {
                Self::dropped(dialog, reply);
                return GoodbyeEnd::Stopped;
            }
            _ = &mut out_of_time => return GoodbyeEnd::TimedOut,
            synthesized = self.tts.synthesize(crate::harness::TtsRequest {
                voice,
                text,
                sample_rate_hz: None,
                destination_codec: destination.as_ref().map(|a| a.codec()),
            }) => synthesized,
        };
        let playback = match synthesized {
            Ok(p) => p,
            Err(_) => return GoodbyeEnd::Failed,
        };
        let mut playback = TtsPlaybackCancelGuard::new(playback);
        let mut playback_completed = false;
        let mut barge_in = false;
        let mut key_pressed = false;
        let mut frames_sent = 0u64;
        let mut ended = GoodbyeEnd::Played;
        'playback: {
            let Some(audio) = destination else {
                break 'playback;
            };
            let Ok(tx) = audio.try_frames_out() else {
                break 'playback;
            };
            let Ok(mut frames) = crate::playback::TtsFrameAdapter::new(
                playback.playback().audio_format(),
                audio.id(),
                audio.codec(),
            ) else {
                ended = GoodbyeEnd::Failed;
                break 'playback;
            };
            let mut pacer = crate::playback::FramePacer::default();
            loop {
                // Biased, so a reply that has ended counts as finished even if
                // the caller answered at that moment.
                let frame = tokio::select! {
                    biased;
                    _ = self.stop.cancelled() => {
                        ended = GoodbyeEnd::Stopped;
                        break 'playback;
                    }
                    frame = frames.next_frame(playback.playback()) => frame,
                    _ = input.arrived(), if interruptible && input.is_enabled() => {
                        key_pressed = true;
                        break 'playback;
                    }
                    _ = speech.arrived(), if interruptible => {
                        barge_in = true;
                        break 'playback;
                    }
                    _ = &mut out_of_time => {
                        ended = GoodbyeEnd::TimedOut;
                        break 'playback;
                    }
                };
                let frame = match frame {
                    Ok(Some(frame)) => frame,
                    Ok(None) => {
                        playback_completed = true;
                        // A goodbye ends when its last frame has been heard,
                        // not when it was sent.
                        if !interruptible && frames_sent > 0 {
                            tokio::select! {
                                _ = self.stop.cancelled() => ended = GoodbyeEnd::Stopped,
                                _ = tokio::time::sleep_until(pacer.next_release()) => {}
                            }
                        }
                        break 'playback;
                    }
                    Err(_) => {
                        ended = GoodbyeEnd::Failed;
                        break 'playback;
                    }
                };
                let release = pacer.next_release();
                let sent = tokio::select! {
                    _ = self.stop.cancelled() => {
                        ended = GoodbyeEnd::Stopped;
                        break 'playback;
                    }
                    _ = input.arrived(), if interruptible && input.is_enabled() => {
                        key_pressed = true;
                        break 'playback;
                    }
                    _ = speech.arrived(), if interruptible => {
                        barge_in = true;
                        break 'playback;
                    }
                    _ = &mut out_of_time => {
                        ended = GoodbyeEnd::TimedOut;
                        break 'playback;
                    }
                    sent = async {
                        tokio::time::sleep_until(release).await;
                        tx.send(frame).await
                    } => sent,
                };
                if sent.is_err() {
                    break 'playback;
                }
                frames_sent += 1;
            }
        }
        // Before the provider is cancelled, which can take until the
        // attachment itself is stopped. Also when no frame was sent yet: the
        // session must not think the caller heard it.
        if barge_in || key_pressed {
            let frame_ms = crate::playback::FRAME_PERIOD.as_millis() as u64;
            dialog
                .session()
                .reply_interrupted(crate::harness::InterruptedReply::new(
                    reply,
                    frames_sent * frame_ms,
                ));
        }
        // Once synthesis succeeds, every exit other than the provider's
        // natural end-of-stream must cancel the provider explicitly.
        // `TtsPlayback` has no Drop-cancels contract, so merely dropping it
        // can otherwise leave remote synthesis work running.
        if !playback_completed {
            playback.cancel().await;
        } else {
            playback.complete();
        }
        if barge_in {
            self.orchestrator.emit(Event::BargeInDetected {
                connection_id: self.connection_id.clone(),
                ai_attachment_id: self.attachment_id.clone(),
                at: Utc::now(),
            });
        }
        ended
    }
}

/// A dialog session that opened and must be closed exactly once.
///
/// [`Self::close`] is the normal way. Dropping it instead (the attach failed
/// or was given up, or the attachment task panicked or was aborted) closes the
/// session on a tracked task that a drain waits for.
struct OpenDialogSession {
    /// `None` once `DialogSession::close` is under way.
    session: Option<Box<dyn crate::harness::DialogSession>>,
    orchestrator: Arc<Orchestrator>,
    status: Arc<AiProviderStatus>,
}

impl OpenDialogSession {
    fn session(&mut self) -> &mut dyn crate::harness::DialogSession {
        self.session
            .as_deref_mut()
            .expect("the session is taken only by close, which consumes self")
    }

    async fn close(mut self, outcome: AiTerminalOutcome, limit: Duration) {
        let Some(mut session) = self.session.take() else {
            return;
        };
        if tokio::time::timeout(limit, session.close(outcome))
            .await
            .is_err()
        {
            let _ = self
                .status
                .close_failure
                .set(ProviderTeardownFailure::TimedOut);
        }
    }
}

impl Drop for OpenDialogSession {
    fn drop(&mut self) {
        let Some(mut session) = self.session.take() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let outcome = self.status.end_with(if std::thread::panicking() {
            AiTerminalOutcome::Failed(AiTerminalFailure::Provider)
        } else {
            AiTerminalOutcome::Ended
        });
        let limit = self.orchestrator.provider_teardown_timeout();
        self.orchestrator.ai_teardown_tasks.spawn(async move {
            let _ = tokio::time::timeout(limit, session.close(outcome)).await;
        });
    }
}

/// Removes the route even when a worker is aborted before its first poll.
struct PlaybackRouteGuard {
    routes:
        Arc<DashMap<crate::ids::PlaybackId, (ConnectionId, tokio_util::sync::CancellationToken)>>,
    id: crate::ids::PlaybackId,
    completion: Option<crate::adapter::PlaybackCompletionSender>,
}

impl PlaybackRouteGuard {
    fn finish(&mut self, outcome: PlaybackOutcome) {
        if let Some(completion) = self.completion.take() {
            completion.finish(outcome);
        }
    }
}

impl Drop for PlaybackRouteGuard {
    fn drop(&mut self) {
        self.routes.remove(&self.id);
        self.finish(PlaybackOutcome::Cancelled);
    }
}

enum StreamPlaybackSource {
    Tts {
        source: TtsPlaybackCancelGuard,
        frames: crate::playback::TtsFrameAdapter,
    },
    Pcm(crate::playback::PcmFrameProducer),
}
impl StreamPlaybackSource {
    async fn next_frame(&mut self) -> Result<Option<crate::stream::MediaFrame>> {
        match self {
            Self::Tts { source, frames } => frames.next_frame(source.playback()).await,
            Self::Pcm(source) => source.next_frame().await,
        }
    }
    async fn finish(&mut self, outcome: PlaybackOutcome) {
        if let Self::Tts { source, .. } = self {
            if outcome == PlaybackOutcome::Completed {
                source.complete();
            } else {
                source.cancel().await;
            }
        }
    }
}

struct TtsPlaybackCancelGuard {
    playback: Arc<dyn crate::harness::TtsPlayback>,
    completed: bool,
}

impl TtsPlaybackCancelGuard {
    fn new(playback: Box<dyn crate::harness::TtsPlayback>) -> Self {
        Self {
            playback: Arc::from(playback),
            completed: false,
        }
    }

    fn playback(&self) -> &dyn crate::harness::TtsPlayback {
        self.playback.as_ref()
    }

    fn complete(&mut self) {
        self.completed = true;
    }

    async fn cancel(&mut self) {
        if self.playback.cancel().await.is_ok() {
            self.completed = true;
        }
    }
}

impl Drop for TtsPlaybackCancelGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let playback = Arc::clone(&self.playback);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = playback.cancel().await;
            });
        }
    }
}

/// Why [`Orchestrator::register`] refuses an adapter once the inbound
/// admission gate is installed. It names what the adapter has to declare.
pub const FAIL_CLOSED_INBOUND_REQUIRED: &str = "adapter does not support fail-closed inbound admission: its lifecycle_capabilities() must declare AdapterLifecycleCapabilities::FAIL_CLOSED_INBOUND (authoritative_liveness, atomic_inbound_handoff and terminal_fallback)";

impl Orchestrator {
    pub fn new(config: Config) -> Arc<Self> {
        let setup_capacity = config.max_concurrent_setups;
        let max_direct_subscribers = config.max_direct_subscribers;
        let conversation_mirror = crate::conversation_mirror::ConversationMirror::new(
            Arc::clone(&config.conversation_store),
            config.conversation_store_mirroring,
        );
        let admission = Arc::new(Semaphore::new(setup_capacity));
        let (events, _rx) = broadcast::channel(1024);
        let orchestrator = Arc::new(Self {
            config,
            bridges: BridgeManager::new(),
            cross_bridges: Arc::new(DashMap::new()),
            cross_bridge_data_routes: Arc::new(DashMap::new()),
            cross_bridge_owners: Arc::new(DashMap::new()),
            bridge_ownership_lock: Arc::new(Mutex::new(())),
            media_graphs: Arc::new(DashMap::new()),
            media_graph_inits: Arc::new(DashMap::new()),
            #[cfg(feature = "test-hooks")]
            replacement_preparation_test_gate: OnceLock::new(),
            admission,
            prepared_outbound_capacity: Arc::new(Semaphore::new(setup_capacity)),
            prepared_outbound_capacity_total: setup_capacity,
            prepared_outbound_supervisor: PreparedOutboundSupervisor::new(setup_capacity),
            prepared_outbound_draining: AtomicBool::new(false),
            prepared_outbound_drained: AtomicBool::new(false),
            playback_tasks: ConnectionLifecycleTaskSupervisor::new(
                setup_capacity.saturating_mul(4).max(64),
            ),
            playback_routes: Arc::new(DashMap::new()),
            connection_lifecycle_tasks: ConnectionLifecycleTaskSupervisor::new(
                setup_capacity.saturating_mul(4).max(64),
            ),
            session_hangup_tasks: ConnectionLifecycleTaskSupervisor::new(
                setup_capacity.saturating_mul(4).max(64),
            ),
            session_ended: Notify::new(),
            periodic_tasks: ConnectionLifecycleTaskSupervisor::new(PERIODIC_TASK_CAPACITY),
            periodic_workers: Mutex::new(HashMap::new()),
            self_weak: OnceLock::new(),
            #[cfg(test)]
            teardown_progress_test_gate: Mutex::new(None),
            adapters: Arc::new(DashMap::new()),
            adapter_registrations: Mutex::new(HashSet::new()),
            inbound_admission_gate: OnceLock::new(),
            operational_event_stream: OnceLock::new(),
            operational_event_order: TokioMutex::new(()),
            connection_registry_lock: Mutex::new(()),
            connection_id_budget: AtomicUsize::new(DEFAULT_CONNECTION_ID_BUDGET),
            bounded_connection_lifecycles: AtomicBool::new(false),
            connection_lifecycle_started: AtomicBool::new(false),
            connections: Arc::new(DashMap::new()),
            connection_lifecycles: Arc::new(DashMap::new()),
            adapter_cleanup_quarantines: Arc::new(DashMap::new()),
            events,
            cross_crate_publisher: None,
            subscriptions: Arc::new(
                crate::subscriptions::SubscriptionRegistry::with_direct_listener_limit(
                    max_direct_subscribers,
                ),
            ),
            publisher_registry: std::sync::OnceLock::new(),
            subscriber_streams: Arc::new(crate::subscriptions::SubscriberStreamCache::default()),
            stream_layers: Arc::new(crate::subscriptions::StreamLayerTable::default()),
            conversations: Arc::new(DashMap::new()),
            conversation_mirror,
            sessions: Arc::new(DashMap::new()),
            sessions_by_connection: Arc::new(DashMap::new()),
            session_vcons: Arc::new(DashMap::new()),
            asr_providers: Arc::new(DashMap::new()),
            tts_providers: Arc::new(DashMap::new()),
            dialog_providers: Arc::new(DashMap::new()),
            recording_sinks: Arc::new(DashMap::new()),
            recording_sink_factories: Arc::new(DashMap::new()),
            conferences: Arc::new(DashMap::new()),
            recordings: Arc::new(DashMap::new()),
            transcriptions: Arc::new(DashMap::new()),
            ai_attachments: Arc::new(DashMap::new()),
            ai_inputs: Arc::default(),
            listener_channels: Arc::new(DashMap::new()),
            listener_tasks: Arc::new(DashMap::new()),
            session_quality: Arc::new(DashMap::new()),
            tenant_quotas: Arc::new(DashMap::new()),
            conversations_by_tenant: Arc::new(DashMap::new()),
            tenant_quota_update_lock: Mutex::new(()),
            recording_sems: Arc::new(DashMap::new()),
            ai_sems: Arc::new(DashMap::new()),
            session_admissions: Arc::new(DashMap::new()),
            session_reservations: Arc::new(DashMap::new()),
            provider_teardown_timeout_ms: std::sync::atomic::AtomicU64::new(
                DEFAULT_PROVIDER_TEARDOWN_TIMEOUT.as_millis() as u64,
            ),
            ai_activity_content: AtomicBool::new(false),
            ai_teardown_tasks: ProviderTeardownTasks::default(),
            transcription_teardown_tasks: ProviderTeardownTasks::default(),
            ai_draining: AtomicBool::new(false),
            transcriptions_draining: AtomicBool::new(false),
            transcription_drain: CancellationToken::new(),
            sessions_draining: AtomicBool::new(false),
            session_grace: Arc::new(DashMap::new()),
            session_grace_generation: std::sync::atomic::AtomicU64::new(0),
            session_recordings: Arc::new(DashMap::new()),
            recording_spans: Arc::new(DashMap::new()),
            session_transcriptions: Arc::new(DashMap::new()),
            retired_tap_routes: Arc::new(dashmap::DashSet::new()),
            session_observers: Arc::new(AtomicUsize::new(0)),
            connection_observers: Arc::new(AtomicUsize::new(0)),
        });
        orchestrator
            .self_weak
            .set(Arc::downgrade(&orchestrator))
            .expect("new orchestrator self reference must be vacant");
        orchestrator
    }

    pub fn new_with_coordinator(
        config: Config,
        coordinator: Arc<GlobalEventCoordinator>,
    ) -> Arc<Self> {
        Self::new_with_cross_crate_sink(config, coordinator)
    }

    fn new_with_cross_crate_sink(
        config: Config,
        cross_crate_sink: Arc<dyn CrossCrateEventSink>,
    ) -> Arc<Self> {
        let setup_capacity = config.max_concurrent_setups;
        let max_direct_subscribers = config.max_direct_subscribers;
        let conversation_mirror = crate::conversation_mirror::ConversationMirror::new(
            Arc::clone(&config.conversation_store),
            config.conversation_store_mirroring,
        );
        let admission = Arc::new(Semaphore::new(setup_capacity));
        let (events, _rx) = broadcast::channel(1024);
        let orchestrator = Arc::new(Self {
            config,
            bridges: BridgeManager::new(),
            cross_bridges: Arc::new(DashMap::new()),
            cross_bridge_data_routes: Arc::new(DashMap::new()),
            cross_bridge_owners: Arc::new(DashMap::new()),
            bridge_ownership_lock: Arc::new(Mutex::new(())),
            media_graphs: Arc::new(DashMap::new()),
            media_graph_inits: Arc::new(DashMap::new()),
            #[cfg(feature = "test-hooks")]
            replacement_preparation_test_gate: OnceLock::new(),
            admission,
            prepared_outbound_capacity: Arc::new(Semaphore::new(setup_capacity)),
            prepared_outbound_capacity_total: setup_capacity,
            prepared_outbound_supervisor: PreparedOutboundSupervisor::new(setup_capacity),
            prepared_outbound_draining: AtomicBool::new(false),
            prepared_outbound_drained: AtomicBool::new(false),
            playback_tasks: ConnectionLifecycleTaskSupervisor::new(
                setup_capacity.saturating_mul(4).max(64),
            ),
            playback_routes: Arc::new(DashMap::new()),
            connection_lifecycle_tasks: ConnectionLifecycleTaskSupervisor::new(
                setup_capacity.saturating_mul(4).max(64),
            ),
            session_hangup_tasks: ConnectionLifecycleTaskSupervisor::new(
                setup_capacity.saturating_mul(4).max(64),
            ),
            session_ended: Notify::new(),
            periodic_tasks: ConnectionLifecycleTaskSupervisor::new(PERIODIC_TASK_CAPACITY),
            periodic_workers: Mutex::new(HashMap::new()),
            self_weak: OnceLock::new(),
            #[cfg(test)]
            teardown_progress_test_gate: Mutex::new(None),
            adapters: Arc::new(DashMap::new()),
            adapter_registrations: Mutex::new(HashSet::new()),
            inbound_admission_gate: OnceLock::new(),
            operational_event_stream: OnceLock::new(),
            operational_event_order: TokioMutex::new(()),
            connection_registry_lock: Mutex::new(()),
            connection_id_budget: AtomicUsize::new(DEFAULT_CONNECTION_ID_BUDGET),
            bounded_connection_lifecycles: AtomicBool::new(false),
            connection_lifecycle_started: AtomicBool::new(false),
            connections: Arc::new(DashMap::new()),
            connection_lifecycles: Arc::new(DashMap::new()),
            adapter_cleanup_quarantines: Arc::new(DashMap::new()),
            events,
            cross_crate_publisher: Some(Arc::new(CrossCrateEventPublisher::new(cross_crate_sink))),
            subscriptions: Arc::new(
                crate::subscriptions::SubscriptionRegistry::with_direct_listener_limit(
                    max_direct_subscribers,
                ),
            ),
            publisher_registry: std::sync::OnceLock::new(),
            subscriber_streams: Arc::new(crate::subscriptions::SubscriberStreamCache::default()),
            stream_layers: Arc::new(crate::subscriptions::StreamLayerTable::default()),
            conversations: Arc::new(DashMap::new()),
            conversation_mirror,
            sessions: Arc::new(DashMap::new()),
            sessions_by_connection: Arc::new(DashMap::new()),
            session_vcons: Arc::new(DashMap::new()),
            asr_providers: Arc::new(DashMap::new()),
            tts_providers: Arc::new(DashMap::new()),
            dialog_providers: Arc::new(DashMap::new()),
            recording_sinks: Arc::new(DashMap::new()),
            recording_sink_factories: Arc::new(DashMap::new()),
            conferences: Arc::new(DashMap::new()),
            recordings: Arc::new(DashMap::new()),
            transcriptions: Arc::new(DashMap::new()),
            ai_attachments: Arc::new(DashMap::new()),
            ai_inputs: Arc::default(),
            listener_channels: Arc::new(DashMap::new()),
            listener_tasks: Arc::new(DashMap::new()),
            session_quality: Arc::new(DashMap::new()),
            tenant_quotas: Arc::new(DashMap::new()),
            conversations_by_tenant: Arc::new(DashMap::new()),
            tenant_quota_update_lock: Mutex::new(()),
            recording_sems: Arc::new(DashMap::new()),
            ai_sems: Arc::new(DashMap::new()),
            session_admissions: Arc::new(DashMap::new()),
            session_reservations: Arc::new(DashMap::new()),
            provider_teardown_timeout_ms: std::sync::atomic::AtomicU64::new(
                DEFAULT_PROVIDER_TEARDOWN_TIMEOUT.as_millis() as u64,
            ),
            ai_activity_content: AtomicBool::new(false),
            ai_teardown_tasks: ProviderTeardownTasks::default(),
            transcription_teardown_tasks: ProviderTeardownTasks::default(),
            ai_draining: AtomicBool::new(false),
            transcriptions_draining: AtomicBool::new(false),
            transcription_drain: CancellationToken::new(),
            sessions_draining: AtomicBool::new(false),
            session_grace: Arc::new(DashMap::new()),
            session_grace_generation: std::sync::atomic::AtomicU64::new(0),
            session_recordings: Arc::new(DashMap::new()),
            recording_spans: Arc::new(DashMap::new()),
            session_transcriptions: Arc::new(DashMap::new()),
            retired_tap_routes: Arc::new(dashmap::DashSet::new()),
            session_observers: Arc::new(AtomicUsize::new(0)),
            connection_observers: Arc::new(AtomicUsize::new(0)),
        });
        orchestrator
            .self_weak
            .set(Arc::downgrade(&orchestrator))
            .expect("new orchestrator self reference must be vacant");
        orchestrator
    }

    /// Install one bounded gate at a real replacement media-preparation
    /// suspension point. This API is absent from default builds.
    #[cfg(feature = "test-hooks")]
    pub fn install_replacement_preparation_test_gate(
        &self,
        boundary: ReplacementPreparationBoundary,
        max_wait: Duration,
    ) -> Result<Arc<ReplacementPreparationTestGate>> {
        if max_wait.is_zero() || max_wait > Duration::from_secs(30) {
            return Err(RvoipError::AdmissionRejected(
                "replacement preparation test-gate wait must be between 1 ns and 30 seconds",
            ));
        }
        let gate = Arc::new(ReplacementPreparationTestGate::new(boundary, max_wait));
        self.replacement_preparation_test_gate
            .set(Arc::clone(&gate))
            .map_err(|_| {
                RvoipError::InvalidState("replacement preparation test gate is already installed")
            })?;
        Ok(gate)
    }

    #[cfg(feature = "test-hooks")]
    async fn wait_at_replacement_preparation_test_gate(
        &self,
        boundary: ReplacementPreparationBoundary,
    ) -> Result<()> {
        let Some(gate) = self.replacement_preparation_test_gate.get() else {
            return Ok(());
        };
        if gate.boundary() != boundary {
            return Ok(());
        }
        gate.pause().await
    }

    /// Register a transport adapter. Spawns a background task that pulls
    /// `AdapterEvent`s from the adapter's subscribe channel and normalizes
    /// them into rvoip-core [`Event`]s on the orchestrator's broadcast bus.
    /// Returns [`RvoipError::AdapterAlreadyRegistered`] on collision.
    pub fn register(self: &Arc<Self>, adapter: Arc<dyn ConnectionAdapter>) -> Result<()> {
        self.ensure_operational_event_stream_healthy()?;
        if self
            .connection_lifecycle_tasks
            .draining
            .load(Ordering::Acquire)
        {
            return Err(RvoipError::InvalidState(
                "connection lifecycle supervisor is draining",
            ));
        }
        let transport = adapter.transport();
        let lifecycle_capabilities = adapter.lifecycle_capabilities();
        {
            let mut registrations = self
                .adapter_registrations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.adapters.contains_key(&transport) || !registrations.insert(transport) {
                return Err(RvoipError::AdapterAlreadyRegistered(transport));
            }
        }
        if self.inbound_admission_gate.get().is_some()
            && !lifecycle_capabilities.supports_fail_closed_inbound()
        {
            self.adapter_registrations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&transport);
            return Err(RvoipError::InvalidState(FAIL_CLOSED_INBOUND_REQUIRED));
        }
        if let Err(error) = adapter.install_lifecycle_sink(Arc::new(OrchestratorLifecycleSink {
            orchestrator: Arc::downgrade(self),
            transport,
        })) {
            self.adapter_registrations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&transport);
            return Err(error);
        }
        // The Orchestrator consumes the adapter's atomic lifecycle stream.
        // Public direct subscribers retain the pre-atomic normalized sequence.
        let events = adapter.subscribe_orchestrator_events();
        self.adapters.insert(transport, adapter);

        // Retain the per-adapter event-normalize loop under the lifecycle
        // supervisor. A Weak owner avoids a task/Orchestrator reference cycle
        // when callers drop an Orchestrator without an explicit drain.
        let owner = Arc::downgrade(self);
        let spawned = self
            .connection_lifecycle_tasks
            .spawn(Self::consume_adapter_events(owner, transport, events));
        if !spawned {
            self.adapters.remove(&transport);
            self.adapter_registrations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&transport);
            return if self
                .connection_lifecycle_tasks
                .draining
                .load(Ordering::Acquire)
            {
                Err(RvoipError::InvalidState(
                    "connection lifecycle supervisor is draining",
                ))
            } else {
                Err(RvoipError::AdmissionRejected(
                    "connection lifecycle task capacity is full",
                ))
            };
        }
        self.adapter_registrations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&transport);
        Ok(())
    }

    pub fn adapter(&self, transport: Transport) -> Result<Arc<dyn ConnectionAdapter>> {
        self.adapters
            .get(&transport)
            .map(|e| e.value().clone())
            .ok_or(RvoipError::NoAdapterForTransport(transport))
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    fn prepared_outbound_supervisor_sender(
        &self,
    ) -> mpsc::Sender<PreparedOutboundSupervisorCommand> {
        self.prepared_outbound_supervisor
            .sender
            .get_or_init(|| {
                // Register and final-commit acknowledgements are the only
                // per-ticket commands. Abort is an infallible shared-state
                // transition plus a coalescing Notify, so cancellation never
                // depends on queue capacity.
                let queue_capacity = self
                    .prepared_outbound_supervisor
                    .capacity
                    .saturating_mul(2)
                    .max(2);
                let (sender, receiver) = mpsc::channel(queue_capacity);
                let owner = self
                    .self_weak
                    .get()
                    .cloned()
                    .expect("orchestrator self reference is initialized");
                let state_changed = Arc::clone(&self.prepared_outbound_supervisor.state_changed);
                tokio::spawn(Self::run_prepared_outbound_supervisor(
                    owner,
                    receiver,
                    state_changed,
                ));
                sender
            })
            .clone()
    }

    /// Stop accepting prepared outbound routes, abort every unresolved
    /// ticket, and wait for the supervisor's bounded cleanup set to drain.
    ///
    /// This is idempotent and provides runtimes a join point before adapter
    /// shutdown. Once drained, this Orchestrator cannot prepare another
    /// outbound route; ordinary already-committed connections are unaffected.
    pub async fn drain_prepared_outbound_connections(&self) {
        self.prepared_outbound_draining
            .store(true, Ordering::Release);
        if self.prepared_outbound_drained.load(Ordering::Acquire) {
            return;
        }

        if let Some(sender) = self.prepared_outbound_supervisor.sender.get() {
            let (completion, completed) = oneshot::channel();
            let _ = sender
                .send(PreparedOutboundSupervisorCommand::Drain { completion })
                .await;
            let _ = completed.await;
        }
        self.prepared_outbound_drained
            .store(true, Ordering::Release);
    }

    /// Stop adapter event normalization and asynchronous connection side
    /// effects, then join every retained task.
    ///
    /// This is a terminal shutdown operation: adapter registration and new
    /// connection-side background work are rejected after it begins. Drain
    /// prepared outbound connections first so their cleanup events can still
    /// be normalized before calling this method. Hang-ups that ending a
    /// Session started and that are still running are stopped;
    /// [`Self::drain_sessions`] waits for them first.
    pub async fn drain_connection_lifecycle_tasks(&self) {
        self.drain_playback_tasks().await;
        self.drain_periodic_tasks().await;
        self.session_hangup_tasks.drain().await;
        self.connection_lifecycle_tasks.drain().await;
    }

    /// Cancel and join core-owned stream playback workers. Terminal and
    /// idempotent. Aborted TTS providers receive best-effort asynchronous
    /// cancellation through their existing cancellation guard.
    pub async fn drain_playback_tasks(&self) {
        for route in self.playback_routes.iter() {
            route.value().1.cancel();
        }
        self.playback_tasks.drain().await;
    }

    /// Number of retained playback workers, after reaping completed workers.
    #[must_use]
    pub fn playback_task_count(&self) -> usize {
        self.playback_tasks.task_count()
    }

    fn start_periodic_task(
        &self,
        kind: PeriodicTaskKind,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        let mut workers = self
            .periodic_workers
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.periodic_tasks.draining.load(Ordering::Acquire) {
            return Err(RvoipError::InvalidState("periodic supervisor is draining"));
        }
        if workers
            .get(&kind)
            .is_some_and(|worker| !worker.is_finished())
        {
            return Ok(());
        }
        let Some(worker) = self.periodic_tasks.spawn_abortable(task) else {
            return Err(RvoipError::InvalidState(
                "periodic supervisor is unavailable",
            ));
        };
        workers.insert(kind, worker);
        Ok(())
    }

    /// Cancel and join the SDK periodic workers. Terminal and idempotent;
    /// ordinary connection lifecycle consumers remain running.
    pub async fn drain_periodic_tasks(&self) {
        self.periodic_tasks.drain().await;
    }

    /// Number of retained SDK periodic workers, excluding completed tasks.
    #[must_use]
    pub fn periodic_task_count(&self) -> usize {
        self.periodic_tasks.task_count()
    }

    /// Number of retained adapter-normalizer, connection-side-effect and
    /// Session hang-up tasks. Completed tasks are reaped before the value is
    /// returned.
    #[must_use]
    pub fn connection_lifecycle_task_count(&self) -> usize {
        self.connection_lifecycle_tasks.task_count() + self.session_hangup_tasks.task_count()
    }

    async fn run_prepared_outbound_supervisor(
        owner: Weak<Orchestrator>,
        mut receiver: mpsc::Receiver<PreparedOutboundSupervisorCommand>,
        state_changed: Arc<Notify>,
    ) {
        let mut registrations = HashMap::<PreparedOutboundKey, PreparedOutboundRegistration>::new();
        let mut cleanups = tokio::task::JoinSet::new();
        let mut drain_completion = None;

        'supervisor: loop {
            let next_deadline = registrations
                .values()
                .filter(|registration| {
                    matches!(
                        registration.cleanup.shared.decision.load(Ordering::Acquire),
                        PREPARED_OUTBOUND_PENDING | PREPARED_OUTBOUND_COMMITTING
                    )
                })
                .map(|registration| registration.deadline)
                .min()
                .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(86_400));
            tokio::select! {
                command = receiver.recv() => {
                    let Some(command) = command else {
                        break;
                    };
                    match command {
                        PreparedOutboundSupervisorCommand::Register { registration, completion } => {
                            registrations.insert(registration.cleanup.key.clone(), registration);
                            let _ = completion.send(());
                        }
                        PreparedOutboundSupervisorCommand::Complete { key, completion } => {
                            let operational_healthy = owner
                                .upgrade()
                                .is_some_and(|orchestrator| {
                                    orchestrator.ensure_operational_event_stream_healthy().is_ok()
                                });
                            let committed = operational_healthy && registrations.get(&key).is_some_and(|registration| {
                                registration
                                    .cleanup
                                    .shared
                                    .decision
                                    .compare_exchange(
                                        PREPARED_OUTBOUND_COMMITTING,
                                        PREPARED_OUTBOUND_COMMITTED,
                                        Ordering::AcqRel,
                                        Ordering::Acquire,
                                    )
                                    .is_ok()
                            });
                            if !operational_healthy {
                                if let Some(registration) = registrations.get(&key) {
                                    registration.cleanup.shared.claim_abort(
                                        PREPARED_OUTBOUND_COMMITTING,
                                        "operational event stream lost before final commit",
                                    );
                                }
                            }
                            if committed {
                                let registration = registrations
                                    .remove(&key)
                                    .expect("committed registration remains supervisor-owned");
                                registration.cleanup.shared.release_capacity();
                            }
                            let _ = completion.send(committed);
                        }
                        PreparedOutboundSupervisorCommand::Drain { completion } => {
                            drain_completion = Some(completion);
                            break 'supervisor;
                        }
                    }
                }
                _ = tokio::time::sleep_until(next_deadline) => {
                    let now = tokio::time::Instant::now();
                    let expired = registrations
                        .iter()
                        .filter_map(|(key, registration)| {
                            (registration.deadline <= now).then_some(key.clone())
                        })
                        .collect::<Vec<_>>();
                    for key in expired {
                        let Some(registration) = registrations.get(&key) else {
                            continue;
                        };
                        let current = registration
                            .cleanup
                            .shared
                            .decision
                            .load(Ordering::Acquire);
                        if matches!(
                            current,
                            PREPARED_OUTBOUND_PENDING | PREPARED_OUTBOUND_COMMITTING
                        ) {
                            registration
                                .cleanup
                                .shared
                                .claim_abort(current, "outbound preparation timed out");
                        }
                    }
                }
                _ = state_changed.notified() => {}
                Some(result) = cleanups.join_next(), if !cleanups.is_empty() => {
                    if let Err(error) = result {
                        warn!(%error, "prepared outbound cleanup task failed");
                    }
                }
            }
            Self::spawn_aborting_prepared_outbound_cleanups(
                &mut registrations,
                &mut cleanups,
                owner.clone(),
            );
        }

        // Receiver loss, explicit drain, or Orchestrator shutdown aborts
        // every route that has not won its final commit acknowledgement.
        // COMMITTING registrations deliberately remain here while adapter
        // activation awaits, so drain can still fence and compensate them.
        for registration in registrations.values() {
            let cleanup = &registration.cleanup;
            let mut current = cleanup.shared.decision.load(Ordering::Acquire);
            while matches!(
                current,
                PREPARED_OUTBOUND_PENDING | PREPARED_OUTBOUND_COMMITTING
            ) {
                if cleanup
                    .shared
                    .claim_abort(current, "outbound preparation supervisor closed")
                {
                    break;
                }
                current = cleanup.shared.decision.load(Ordering::Acquire);
            }
        }
        Self::spawn_aborting_prepared_outbound_cleanups(
            &mut registrations,
            &mut cleanups,
            owner.clone(),
        );
        debug_assert!(registrations.is_empty());
        while let Some(result) = cleanups.join_next().await {
            if let Err(error) = result {
                warn!(%error, "prepared outbound cleanup task failed during drain");
            }
        }
        if let Some(completion) = drain_completion {
            let _ = completion.send(());
        }
    }

    fn spawn_aborting_prepared_outbound_cleanups(
        registrations: &mut HashMap<PreparedOutboundKey, PreparedOutboundRegistration>,
        cleanups: &mut tokio::task::JoinSet<()>,
        owner: Weak<Orchestrator>,
    ) {
        let aborting = registrations
            .iter()
            .filter_map(|(key, registration)| {
                (registration.cleanup.shared.decision.load(Ordering::Acquire)
                    == PREPARED_OUTBOUND_ABORTING)
                    .then_some(key.clone())
            })
            .collect::<Vec<_>>();
        for key in aborting {
            let Some(registration) = registrations.remove(&key) else {
                continue;
            };
            let detail = registration.cleanup.shared.abort_detail();
            Self::spawn_prepared_outbound_cleanup(
                cleanups,
                owner.clone(),
                registration.cleanup,
                detail,
            );
        }
    }

    fn spawn_prepared_outbound_cleanup(
        cleanups: &mut tokio::task::JoinSet<()>,
        owner: Weak<Orchestrator>,
        cleanup: PreparedOutboundCleanup,
        detail: &'static str,
    ) {
        if cleanup.shared.cleanup_started.swap(true, Ordering::AcqRel) {
            cleanups.spawn(async move {
                cleanup.shared.wait_for_cleanup().await;
            });
            return;
        }
        cleanups.spawn(Self::execute_prepared_outbound_cleanup(
            owner, cleanup, detail,
        ));
    }

    async fn execute_prepared_outbound_cleanup(
        owner: Weak<Orchestrator>,
        cleanup: PreparedOutboundCleanup,
        detail: &'static str,
    ) {
        if let Some(orchestrator) = owner.upgrade() {
            let forgotten = orchestrator.retire_prepared_outbound_core(&cleanup);
            if let Some(forgotten) = forgotten {
                let was_visible = forgotten.normalized_lifecycle_was_visible;
                orchestrator
                    .finish_connection_teardown(&cleanup.key.connection_id, forgotten)
                    .await;
                if was_visible && cleanup.shared.published.load(Ordering::Acquire) {
                    orchestrator
                        .emit_core_connection_failure(
                            cleanup.key.connection_id.clone(),
                            cleanup.transport,
                            detail.into(),
                        )
                        .await;
                }
            }
            orchestrator
                .cleanup_failed_adapter_route(
                    Arc::clone(&cleanup.adapter),
                    cleanup.transport,
                    &cleanup.key.connection_id,
                    detail,
                )
                .await;
        } else if cleanup
            .adapter
            .is_connection_live(&cleanup.key.connection_id)
        {
            let _ = tokio::time::timeout(
                INBOUND_ADMISSION_ADAPTER_CLEANUP_TIMEOUT,
                cleanup.adapter.end(
                    cleanup.key.connection_id.clone(),
                    EndReason::Failed {
                        detail: detail.into(),
                    },
                ),
            )
            .await;
        }
        cleanup
            .shared
            .decision
            .store(PREPARED_OUTBOUND_ABORTED, Ordering::Release);
        cleanup.shared.release_capacity();
        cleanup.shared.cleanup_complete.cancel();
    }

    async fn abort_unregistered_prepared_outbound(
        &self,
        cleanup: PreparedOutboundCleanup,
        detail: &'static str,
    ) {
        cleanup
            .shared
            .claim_abort(PREPARED_OUTBOUND_PENDING, detail);
        if !cleanup.shared.cleanup_started.swap(true, Ordering::AcqRel) {
            let owner = self
                .self_weak
                .get()
                .cloned()
                .expect("orchestrator self reference is initialized");
            Self::execute_prepared_outbound_cleanup(owner, cleanup, detail).await;
            return;
        }
        cleanup.shared.wait_for_cleanup().await;
    }

    fn retire_prepared_outbound_core(
        &self,
        cleanup: &PreparedOutboundCleanup,
    ) -> Option<ForgottenConnection> {
        if let Some(binding) = cleanup
            .shared
            .binding
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            self.rollback_connection_session_binding(&binding);
        }
        self.begin_ticketed_connection_teardown(&cleanup.lifecycle)
    }

    /// Set the process-local budget for active and retired Connection IDs.
    ///
    /// Adapter events currently lack a route epoch, so retired IDs are kept
    /// for the process lifetime and may not be reused. Once this bounded
    /// registry is full, every unseen ID is rejected and drained fail-closed.
    /// Call this before the first connection is observed.
    pub fn configure_connection_id_budget(&self, maximum: usize) -> Result<()> {
        if maximum == 0 {
            return Err(RvoipError::InvalidState(
                "connection ID budget must be non-zero",
            ));
        }
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.connection_lifecycle_started.load(Ordering::Acquire)
            || !self.connection_lifecycles.is_empty()
        {
            return Err(RvoipError::InvalidState(
                "connection ID budget must be configured before first use",
            ));
        }
        self.connection_id_budget.store(maximum, Ordering::Relaxed);
        Ok(())
    }

    /// Enable bounded retirement before registering adapters. Adapter routes
    /// must carry a `ConnectionId::new()` capability through clones. String /
    /// serde identities remain valid for command lookups, but are refused as
    /// adapter lifecycle authority. The budget now bounds retained concurrent
    /// work, not total calls over process lifetime.
    ///
    /// The same `maximum` also caps retained conversations and sessions,
    /// including closed/ended history. Connection rows are reclaimed by core,
    /// but conversation/session history is retained until the application
    /// calls [`Self::release_closed_conversation`] after teardown. Stored
    /// messages are separate: see [`Self::delete_conversation_messages`].
    pub fn configure_bounded_connection_lifecycles(&self, maximum: usize) -> Result<()> {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if maximum == 0
            || self.connection_lifecycle_started.load(Ordering::Acquire)
            || !self.adapters.is_empty()
            || !self
                .adapter_registrations
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
            || !self.connection_lifecycles.is_empty()
            || !self.conversations.is_empty()
            || !self.sessions.is_empty()
        {
            return Err(RvoipError::InvalidState(
                "bounded lifecycle configuration must precede adapters and connections",
            ));
        }
        self.connection_id_budget.store(maximum, Ordering::Relaxed);
        self.bounded_connection_lifecycles
            .store(true, Ordering::Release);
        Ok(())
    }

    pub fn bounded_connection_lifecycles_enabled(&self) -> bool {
        self.bounded_connection_lifecycles.load(Ordering::Acquire)
    }

    fn adapter_identity_is_authoritative(&self, id: &ConnectionId) -> bool {
        if !self.bounded_connection_lifecycles_enabled() {
            return true;
        }
        id.has_lifecycle_fence()
            && self.connection_lifecycles.get(id).map_or_else(
                || !id.lifecycle_claimed(),
                |current| current.key().same_lifecycle_fence(id),
            )
    }

    /// Retained lifecycle rows and their enforced budget. In bounded mode,
    /// completed rows are released; compatibility mode includes tombstones.
    /// Reading usage never releases an identity or permits ID reuse.
    pub fn connection_id_budget_usage(&self) -> (usize, usize) {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            self.connection_lifecycles.len(),
            self.connection_id_budget.load(Ordering::Relaxed),
        )
    }

    /// Number of adapter routes whose core lifecycle has been retired but
    /// whose bounded reject/end cleanup has not yet completed conclusively.
    /// Principals, inbound contexts, and operational core routing are removed
    /// before an entry appears here.
    pub fn adapter_cleanup_quarantine_count(&self) -> usize {
        self.adapter_cleanup_quarantines.len()
    }

    fn reclaim_completed_connection_lifecycle(&self, id: &ConnectionId) {
        if !self.bounded_connection_lifecycles_enabled() {
            return;
        }
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.reclaim_completed_connection_lifecycle_locked(id);
    }

    // Caller holds the registry lock. A bounded lifecycle row becomes
    // reclaimable only when its cleanup completes (`finish_connection_teardown`,
    // `reject_colliding_adapter_route`) or its adapter cleanup quarantine
    // resolves, and each of those transitions reclaims its exact identity
    // here. Admission therefore never scans, or locks, unrelated live
    // lifecycles to recover capacity. Cleanup quarantines retain capacity
    // until their route is conclusively gone, and the retired capability
    // still fences queued clones after the row is removed.
    fn reclaim_completed_connection_lifecycle_locked(&self, id: &ConnectionId) {
        self.connection_lifecycles.remove_if(id, |key, state| {
            let state = state.lock().unwrap_or_else(|p| p.into_inner());
            state.retired
                && key.lifecycle_reclaimable()
                && !self.adapter_cleanup_quarantines.contains_key(key)
        });
    }

    fn resolve_adapter_cleanup_quarantine(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        lifecycle_generation: u64,
    ) {
        self.adapter_cleanup_quarantines
            .remove_if(connection_id, |_, quarantine| {
                quarantine.transport == transport
                    && quarantine.lifecycle_generation == lifecycle_generation
            });
        self.reclaim_completed_connection_lifecycle(connection_id);
    }

    fn resolve_adapter_cleanup_quarantine_from_terminal(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
    ) {
        self.adapter_cleanup_quarantines
            .remove_if(connection_id, |_, quarantine| {
                quarantine.transport == transport
            });
        self.reclaim_completed_connection_lifecycle(connection_id);
    }

    /// Install one bounded, fail-closed inbound admission gate.
    ///
    /// Installation must happen before the first adapter is registered. When
    /// installed, every adapter-reported inbound connection is withheld from
    /// the normalized event bus until the receiver accepts its
    /// [`InboundAdmission`]. Queue saturation, a closed receiver, a dropped
    /// ticket, or `decision_timeout` rejects the route and erases its retained
    /// context. At most `capacity` decision waiter tasks can exist.
    ///
    /// Deployments that do not install a gate retain the historical immediate
    /// `ConnectionInbound` behavior.
    pub fn install_inbound_admission_gate(
        &self,
        capacity: usize,
        decision_timeout: Duration,
    ) -> Result<mpsc::Receiver<InboundAdmission>> {
        if capacity == 0 || capacity > Semaphore::MAX_PERMITS {
            return Err(RvoipError::InvalidState(
                "inbound admission capacity is invalid",
            ));
        }
        if decision_timeout.is_zero() {
            return Err(RvoipError::InvalidState(
                "inbound admission decision timeout is invalid",
            ));
        }

        let registrations = self
            .adapter_registrations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.adapters.is_empty() || !registrations.is_empty() {
            return Err(RvoipError::InvalidState(
                "inbound admission gate must be installed before adapters",
            ));
        }
        let (gate, receiver) = InboundAdmissionGate::new(capacity, decision_timeout);
        self.inbound_admission_gate
            .set(gate)
            .map_err(|_| RvoipError::InvalidState("inbound admission gate already installed"))?;
        Ok(receiver)
    }

    /// Install the single authoritative operational event stream.
    ///
    /// Installation is opt-in, may happen only once, and must precede every
    /// adapter registration. Unlike [`Self::subscribe_events`], this bounded
    /// receiver is a correctness boundary: core awaits capacity instead of
    /// dropping events. Losing the receiver permanently degrades this
    /// Orchestrator and prevents new admission, origination, or non-cleanup
    /// connection work. Terminal teardown remains available so existing
    /// routes can converge safely.
    pub fn install_operational_event_stream(
        &self,
        capacity: usize,
    ) -> Result<mpsc::Receiver<OperationalEvent>> {
        if capacity == 0 || capacity > Semaphore::MAX_PERMITS {
            return Err(RvoipError::InvalidState(
                "operational event stream capacity is invalid",
            ));
        }
        let registrations = self
            .adapter_registrations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.adapters.is_empty() || !registrations.is_empty() {
            return Err(RvoipError::InvalidState(
                "operational event stream must be installed before adapters",
            ));
        }
        let (stream, receiver) = OperationalEventStream::new(capacity);
        self.operational_event_stream
            .set(stream)
            .map_err(|_| RvoipError::InvalidState("operational event stream already installed"))?;
        Ok(receiver)
    }

    /// Current authoritative-stream health. The `Degraded` state is sticky.
    pub fn operational_event_stream_health(&self) -> OperationalEventStreamHealth {
        self.operational_event_stream
            .get()
            .map_or(OperationalEventStreamHealth::NotInstalled, |stream| {
                stream.health()
            })
    }

    /// Subscribe to sticky authoritative-stream health transitions.
    ///
    /// The returned subscription immediately contains either
    /// [`OperationalEventStreamHealth::Healthy`] or
    /// [`OperationalEventStreamHealth::Degraded`]. A retained monitor turns
    /// loss of the authoritative event receiver into a `Degraded` transition
    /// when [`OperationalEventStreamHealthSubscription::changed`] is polled,
    /// even when no event producer is active. Cancellation, sequence
    /// exhaustion, and send failures publish through the same sticky channel.
    /// The subscription owns no task and does not affect lifecycle drain.
    ///
    /// Subscribing without first installing the operational stream is an
    /// error: correctness consumers must not silently treat legacy
    /// observability-only delivery as healthy.
    pub fn subscribe_operational_event_stream_health(
        &self,
    ) -> Result<OperationalEventStreamHealthSubscription> {
        let stream = self
            .operational_event_stream
            .get()
            .ok_or(RvoipError::InvalidState(
                "authoritative operational event stream is not installed",
            ))?;
        Ok(stream.subscribe_health())
    }

    /// Whether an installed authoritative receiver has been irreversibly
    /// lost. `false` also means the opt-in stream was never installed; callers
    /// that need to distinguish those cases should inspect
    /// [`Self::operational_event_stream_health`].
    pub fn operational_event_stream_is_closed(&self) -> bool {
        self.operational_event_stream_health() == OperationalEventStreamHealth::Degraded
    }

    fn ensure_operational_event_stream_healthy(&self) -> Result<()> {
        match self.operational_event_stream_health() {
            OperationalEventStreamHealth::NotInstalled | OperationalEventStreamHealth::Healthy => {
                Ok(())
            }
            OperationalEventStreamHealth::Degraded => Err(RvoipError::InvalidState(
                "authoritative operational event stream is degraded",
            )),
        }
    }

    async fn emit_operational(
        &self,
        connection_id: ConnectionId,
        transport: Transport,
        at: chrono::DateTime<Utc>,
        kind: OperationalEventKind,
    ) -> bool {
        let Some(stream) = self.operational_event_stream.get() else {
            return true;
        };
        stream.send(connection_id, transport, at, kind).await
    }

    async fn emit_core_connection_failure(
        &self,
        connection_id: ConnectionId,
        transport: Transport,
        detail: String,
    ) {
        // The failure is owed once a caller gets here, but callers may run
        // under a timeout or `select!`. Arm the delivery guard and hand the
        // publication to the lifecycle supervisor before the first await, so
        // cancelling the caller cannot drop the outcome and degrade the stream
        // for every connection. The caller still waits for the publication; a
        // refused spawn publishes inline.
        let mut delivery_guard = self
            .operational_event_stream
            .get()
            .map(OperationalEventStream::delivery_guard);
        let Some(owner) = self.self_weak.get().and_then(Weak::upgrade) else {
            self.publish_core_connection_failure(connection_id, transport, detail)
                .await;
            if let Some(guard) = delivery_guard.as_mut() {
                guard.disarm();
            }
            return;
        };
        let (published, published_rx) = oneshot::channel();
        let publication = async move {
            owner
                .publish_core_connection_failure(connection_id, transport, detail)
                .await;
            if let Some(guard) = delivery_guard.as_mut() {
                guard.disarm();
            }
            let _ = published.send(());
        };
        match self.connection_lifecycle_tasks.try_spawn(publication) {
            Ok(_) => {
                let _ = published_rx.await;
            }
            Err(publication) => publication.await,
        }
    }

    async fn publish_core_connection_failure(
        &self,
        connection_id: ConnectionId,
        transport: Transport,
        detail: String,
    ) {
        let at = Utc::now();
        let _operational_order = if self.operational_event_stream.get().is_some() {
            Some(self.operational_event_order.lock().await)
        } else {
            None
        };
        let _ = self
            .emit_operational(
                connection_id.clone(),
                transport,
                at,
                OperationalEventKind::Failed {
                    reason: OperationalFailureReason::CoreReported,
                },
            )
            .await;
        self.emit(Event::ConnectionFailed {
            connection_id,
            detail,
            at,
        });
    }

    /// Look up which adapter owns a given connection. Returns
    /// [`RvoipError::ConnectionNotFound`] if the connection isn't registered.
    fn adapter_for(&self, conn: &ConnectionId) -> Result<Arc<dyn ConnectionAdapter>> {
        self.ensure_operational_event_stream_healthy()?;
        self.adapter_for_cleanup(conn)
    }

    /// Route lookup used only by explicit reject/end cleanup. Cleanup must
    /// remain possible after the correctness receiver has been lost.
    fn adapter_for_cleanup(&self, conn: &ConnectionId) -> Result<Arc<dyn ConnectionAdapter>> {
        let entry = self
            .connections
            .get(conn)
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        if entry.inbound_publication != InboundPublicationState::Published {
            return Err(RvoipError::AdmissionRejected(
                "connection is not operational",
            ));
        }
        let transport = entry.transport;
        drop(entry);
        self.adapter(transport)
    }

    /// Return the registered transport that owns a live connection. Useful to
    /// policy layers that pair heterogeneous inbound legs without depending
    /// on adapter-private route maps.
    pub fn connection_transport(&self, conn: &ConnectionId) -> Result<Transport> {
        self.connections
            .get(conn)
            .map(|entry| entry.transport)
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))
    }

    /// Return the complete principal last authenticated for this connection.
    ///
    /// The principal is cleared with the route on connection teardown. Policy
    /// layers should compare its ownership key rather than subject alone.
    pub fn connection_principal(&self, conn: &ConnectionId) -> Result<AuthenticatedPrincipal> {
        self.connections
            .get(conn)
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?
            .principal
            .clone()
            .ok_or(RvoipError::InvalidState(
                "connection has no authenticated principal",
            ))
    }

    /// Consume the inbound adapter context for `conn` exactly once.
    ///
    /// The authenticated caller must own the connection. A failed ownership
    /// check never consumes the context, so an unrelated tenant cannot race
    /// the legitimate policy layer. Untaken context is erased with the
    /// connection route during terminal cleanup.
    pub fn take_inbound_context(
        &self,
        conn: &ConnectionId,
        principal: &AuthenticatedPrincipal,
    ) -> Result<Option<InboundConnectionContext>> {
        if principal.is_expired() {
            return Err(RvoipError::AdmissionRejected(
                "inbound context principal is expired",
            ));
        }

        let mut entry = self
            .connections
            .get_mut(conn)
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        if entry.inbound_publication != InboundPublicationState::Published {
            return Err(RvoipError::AdmissionRejected(
                "inbound context is reserved by admission policy",
            ));
        }
        let registered_principal = entry.principal.as_ref().ok_or(RvoipError::InvalidState(
            "connection has no authenticated principal",
        ))?;
        if registered_principal.is_expired()
            || !registered_principal.has_same_owner(principal)
            || registered_principal
                .tenant
                .as_deref()
                .is_none_or(str::is_empty)
        {
            return Err(RvoipError::AdmissionRejected(
                "inbound context principal mismatch",
            ));
        }

        if entry.inbound_context.as_ref().is_some_and(|context| {
            !context.is_bound_to(conn, entry.transport, registered_principal)
        }) {
            // A malformed adapter context is fail-closed and cannot be
            // recovered by retrying with a different principal.
            entry.inbound_context = None;
            entry.inbound_context_retired = true;
            return Err(RvoipError::AdmissionRejected(
                "inbound context binding mismatch",
            ));
        }
        let context = entry.inbound_context.take();
        entry.inbound_context_retired = true;
        Ok(context)
    }

    pub(crate) fn inbound_admission_principal(
        &self,
        conn: &ConnectionId,
        transport: Transport,
        lifecycle_generation: u64,
    ) -> Result<AuthenticatedPrincipal> {
        let lifecycle = self
            .connection_lifecycles
            .get(conn)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        let lifecycle = lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !lifecycle.active || lifecycle.retired || lifecycle.generation != lifecycle_generation {
            return Err(RvoipError::ConnectionNotFound(conn.clone()));
        }
        let entry = self
            .connections
            .get(conn)
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        if entry.transport != transport {
            return Err(RvoipError::AdmissionRejected(
                "inbound admission transport mismatch",
            ));
        }
        if entry.inbound_publication != InboundPublicationState::Pending(lifecycle_generation) {
            return Err(RvoipError::AdmissionRejected(
                "inbound admission is no longer pending",
            ));
        }
        entry.principal.clone().ok_or(RvoipError::InvalidState(
            "connection has no authenticated principal",
        ))
    }

    pub(crate) fn take_inbound_admission_context(
        &self,
        conn: &ConnectionId,
        transport: Transport,
        lifecycle_generation: u64,
    ) -> Result<Option<InboundConnectionContext>> {
        let lifecycle = self
            .connection_lifecycles
            .get(conn)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        let lifecycle = lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !lifecycle.active || lifecycle.retired || lifecycle.generation != lifecycle_generation {
            return Err(RvoipError::ConnectionNotFound(conn.clone()));
        }
        let mut entry = self
            .connections
            .get_mut(conn)
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        if entry.transport != transport {
            entry.inbound_context = None;
            entry.inbound_context_retired = true;
            return Err(RvoipError::AdmissionRejected(
                "inbound admission transport mismatch",
            ));
        }
        if entry.inbound_publication != InboundPublicationState::Pending(lifecycle_generation) {
            return Err(RvoipError::AdmissionRejected(
                "inbound admission is no longer pending",
            ));
        }
        let principal = entry.principal.as_ref().ok_or(RvoipError::InvalidState(
            "connection has no authenticated principal",
        ))?;
        if principal.is_expired()
            || principal.tenant.as_deref().is_none_or(str::is_empty)
            || entry
                .inbound_context
                .as_ref()
                .is_some_and(|context| !context.is_bound_to(conn, transport, principal))
        {
            entry.inbound_context = None;
            entry.inbound_context_retired = true;
            return Err(RvoipError::AdmissionRejected(
                "inbound admission context binding mismatch",
            ));
        }
        let context = entry.inbound_context.take();
        entry.inbound_context_retired = true;
        Ok(context)
    }

    fn pending_inbound_lifecycle(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        lifecycle_generation: u64,
    ) -> Result<ConnectionLifecycleTicket> {
        let mut tickets =
            self.capture_connection_lifecycles(std::slice::from_ref(connection_id))?;
        let ticket = tickets
            .pop()
            .expect("one pending inbound lifecycle was captured");
        if ticket.generation != lifecycle_generation {
            return Err(RvoipError::ConnectionNotFound(connection_id.clone()));
        }
        let entry = self
            .connections
            .get(connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        if entry.transport != transport
            || entry.direction != Direction::Inbound
            || entry.inbound_publication != InboundPublicationState::Pending(lifecycle_generation)
        {
            return Err(RvoipError::AdmissionRejected(
                "inbound admission is no longer pending",
            ));
        }
        Ok(ticket)
    }

    pub(crate) async fn set_pending_inbound_audio_codecs(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        lifecycle_generation: u64,
        codecs: Vec<String>,
    ) -> Result<()> {
        self.pending_inbound_lifecycle(connection_id, transport, lifecycle_generation)?;
        self.adapter(transport)?
            .set_inbound_audio_codecs(connection_id.clone(), codecs)
            .await?;
        self.pending_inbound_lifecycle(connection_id, transport, lifecycle_generation)?;
        Ok(())
    }

    pub(crate) fn install_staged_inbound_data(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        lifecycle_generation: u64,
        policy: StagedInboundDataPolicy,
    ) -> Result<mpsc::Receiver<DataMessage>> {
        policy.validate()?;
        let (incoming, receiver) = mpsc::channel(policy.capacity);
        let staged = Arc::new(StagedInboundDataEntry {
            lifecycle_generation,
            policy,
            incoming,
            active: AtomicBool::new(true),
            gate: TokioRwLock::new(()),
        });

        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let lifecycle = self
            .connection_lifecycles
            .get(connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        let lifecycle = lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !lifecycle.active || lifecycle.retired || lifecycle.generation != lifecycle_generation {
            return Err(RvoipError::ConnectionNotFound(connection_id.clone()));
        }
        let mut entry = self
            .connections
            .get_mut(connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        if entry.transport != transport
            || entry.direction != Direction::Inbound
            || entry.inbound_publication != InboundPublicationState::Pending(lifecycle_generation)
        {
            return Err(RvoipError::AdmissionRejected(
                "inbound admission is no longer pending",
            ));
        }
        if entry.staged_inbound_data.is_some() {
            return Err(RvoipError::InvalidState(
                "inbound admission already has staged data",
            ));
        }
        entry.staged_inbound_data = Some(staged);
        Ok(receiver)
    }

    fn current_staged_inbound_data(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        lifecycle_generation: u64,
    ) -> Result<Arc<StagedInboundDataEntry>> {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let lifecycle = self
            .connection_lifecycles
            .get(connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        let lifecycle = lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !lifecycle.active || lifecycle.retired || lifecycle.generation != lifecycle_generation {
            return Err(RvoipError::ConnectionNotFound(connection_id.clone()));
        }
        let entry = self
            .connections
            .get(connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
        if entry.transport != transport
            || entry.direction != Direction::Inbound
            || entry.inbound_publication != InboundPublicationState::Pending(lifecycle_generation)
        {
            return Err(RvoipError::AdmissionRejected(
                "staged inbound data is no longer active",
            ));
        }
        let staged = entry
            .staged_inbound_data
            .as_ref()
            .filter(|staged| staged.lifecycle_generation == lifecycle_generation)
            .cloned()
            .ok_or(RvoipError::AdmissionRejected(
                "staged inbound data is not configured",
            ))?;
        Ok(staged)
    }

    fn staged_inbound_data_is_current(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        lifecycle_generation: u64,
        expected: &Arc<StagedInboundDataEntry>,
    ) -> bool {
        self.current_staged_inbound_data(connection_id, transport, lifecycle_generation)
            .is_ok_and(|current| Arc::ptr_eq(&current, expected))
    }

    async fn reject_staged_inbound_data_violation(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        lifecycle_generation: u64,
        result: &'static str,
    ) {
        let Ok(expected) =
            self.pending_inbound_lifecycle(connection_id, transport, lifecycle_generation)
        else {
            return;
        };
        let Some(claimed) =
            self.claim_pending_inbound_rejection(connection_id, transport, Some(&expected))
        else {
            return;
        };
        let Some(orchestrator) = self.self_weak.get().and_then(Weak::upgrade) else {
            return;
        };
        orchestrator
            .reject_claimed_unadmitted_connection(claimed, RejectReason::ServerError, result)
            .await;
    }

    pub(crate) async fn send_staged_inbound_data(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        lifecycle_generation: u64,
        message: DataMessage,
    ) -> Result<()> {
        let staged =
            self.current_staged_inbound_data(connection_id, transport, lifecycle_generation)?;
        if message.validate().is_err() || !staged.policy.send_labels.contains(&message.label) {
            self.reject_staged_inbound_data_violation(
                connection_id,
                transport,
                lifecycle_generation,
                "staged_data_send_policy",
            )
            .await;
            return Err(RvoipError::AdmissionRejected(
                "staged inbound data send was rejected",
            ));
        }

        let _gate = staged.gate.read().await;
        if !staged.active.load(Ordering::Acquire)
            || !self.staged_inbound_data_is_current(
                connection_id,
                transport,
                lifecycle_generation,
                &staged,
            )
        {
            return Err(RvoipError::AdmissionRejected(
                "staged inbound data is no longer active",
            ));
        }
        let adapter = self.adapter(transport)?;
        if !adapter.is_connection_live(connection_id) {
            return Err(RvoipError::ConnectionNotFound(connection_id.clone()));
        }
        let sent = tokio::time::timeout(
            STAGED_INBOUND_DATA_SEND_TIMEOUT,
            adapter.send_data_message(connection_id.clone(), message),
        )
        .await
        .is_ok_and(|result| result.is_ok());
        drop(_gate);
        if sent {
            metrics::counter!(
                "rvoip_core_staged_inbound_data_total",
                "direction" => "send",
                "result" => "delivered",
                "transport" => format!("{transport:?}")
            )
            .increment(1);
            return Ok(());
        }

        self.reject_staged_inbound_data_violation(
            connection_id,
            transport,
            lifecycle_generation,
            "staged_data_send_failed",
        )
        .await;
        Err(RvoipError::AdmissionRejected(
            "staged inbound data send failed",
        ))
    }

    fn try_deliver_staged_inbound_data(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        message: &DataMessage,
    ) -> bool {
        if message.validate().is_err() {
            return false;
        }
        let lifecycle_generation = match self.connections.get(connection_id) {
            Some(entry) if entry.transport == transport => match entry.inbound_publication {
                InboundPublicationState::Pending(generation) => generation,
                _ => return false,
            },
            _ => return false,
        };
        let Ok(staged) =
            self.current_staged_inbound_data(connection_id, transport, lifecycle_generation)
        else {
            return false;
        };
        if !staged.policy.receive_labels.contains(&message.label) {
            return false;
        }
        let Ok(_gate) = staged.gate.try_read() else {
            return false;
        };
        if !staged.active.load(Ordering::Acquire)
            || !self.staged_inbound_data_is_current(
                connection_id,
                transport,
                lifecycle_generation,
                &staged,
            )
        {
            return false;
        }
        match staged.incoming.try_send(message.clone()) {
            Ok(()) => {
                metrics::counter!(
                    "rvoip_core_staged_inbound_data_total",
                    "direction" => "receive",
                    "result" => "delivered",
                    "transport" => format!("{transport:?}")
                )
                .increment(1);
                true
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                metrics::counter!(
                    "rvoip_core_staged_inbound_data_total",
                    "direction" => "receive",
                    "result" => "queue_full",
                    "transport" => format!("{transport:?}")
                )
                .increment(1);
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                metrics::counter!(
                    "rvoip_core_staged_inbound_data_total",
                    "direction" => "receive",
                    "result" => "receiver_closed",
                    "transport" => format!("{transport:?}")
                )
                .increment(1);
                false
            }
        }
    }

    async fn revoke_staged_inbound_data(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        lifecycle_generation: u64,
    ) {
        let staged = {
            let _registry = self
                .connection_registry_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(mut entry) = self.connections.get_mut(connection_id) else {
                return;
            };
            if entry.transport != transport
                || entry.direction != Direction::Inbound
                || !matches!(
                    entry.inbound_publication,
                    InboundPublicationState::Pending(generation)
                        | InboundPublicationState::Rejecting(generation)
                        if generation == lifecycle_generation
                )
            {
                return;
            }
            let Some(staged) = entry.staged_inbound_data.take() else {
                return;
            };
            if staged.lifecycle_generation != lifecycle_generation {
                entry.staged_inbound_data = Some(staged);
                return;
            }
            staged
        };
        staged.active.store(false, Ordering::Release);
        let _gate = staged.gate.write().await;
    }

    fn validate_provisional_media_lifecycles(
        &self,
        tickets: &[ConnectionLifecycleTicket],
        target_connection_id: &ConnectionId,
        target_transport: Transport,
        target_generation: u64,
    ) -> Result<()> {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let guards = self.lock_connection_lifecycles(tickets)?;
        let target = self
            .connections
            .get(target_connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(target_connection_id.clone()))?;
        if target.transport != target_transport
            || target.direction != Direction::Inbound
            || target.inbound_publication != InboundPublicationState::Pending(target_generation)
        {
            return Err(RvoipError::AdmissionRejected(
                "inbound admission changed during provisional media setup",
            ));
        }
        drop(target);
        drop(guards);
        Ok(())
    }

    /// Build a one-way source-to-pending-inbound graph route for an exact
    /// admission lifecycle. Called only through
    /// [`InboundAdmission::bridge_early_media_from`], which owns the
    /// generation token and enforces one route per admission.
    pub(crate) async fn bridge_early_media_to_pending_inbound(
        &self,
        source_connection_id: ConnectionId,
        target_connection_id: ConnectionId,
        target_transport: Transport,
        target_generation: u64,
    ) -> Result<ProvisionalMediaRoute> {
        if source_connection_id == target_connection_id {
            return Err(RvoipError::AdmissionRejected(
                "provisional media source and target must differ",
            ));
        }
        self.ensure_operational_event_stream_healthy()?;
        let source_adapter = self.adapter_for(&source_connection_id)?;
        let target_lifecycle = self.pending_inbound_lifecycle(
            &target_connection_id,
            target_transport,
            target_generation,
        )?;
        let target_adapter = self.adapter(target_transport)?;
        if !source_adapter.is_connection_live(&source_connection_id)
            || !target_adapter.is_connection_live(&target_connection_id)
        {
            return Err(RvoipError::ConnectionNotFound(
                if !source_adapter.is_connection_live(&source_connection_id) {
                    source_connection_id
                } else {
                    target_connection_id
                },
            ));
        }
        let mut lifecycles = self.capture_connection_lifecycles(&[
            source_connection_id.clone(),
            target_connection_id.clone(),
        ])?;
        if lifecycles
            .iter()
            .find(|ticket| ticket.connection_id == target_connection_id)
            .is_none_or(|ticket| {
                ticket.generation != target_lifecycle.generation
                    || !Arc::ptr_eq(&ticket.state, &target_lifecycle.state)
            })
        {
            return Err(RvoipError::ConnectionNotFound(target_connection_id));
        }

        target_adapter
            .start_inbound_early_media(target_connection_id.clone())
            .await?;
        self.validate_provisional_media_lifecycles(
            &lifecycles,
            &target_connection_id,
            target_transport,
            target_generation,
        )?;

        // Provisional SDP and media-driver binding can complete on separate
        // adapter tasks. Wait for the source codec/producer and target writer
        // before reading descriptors or consuming the source receiver.
        let deadline = std::time::Instant::now() + self.config.bridge_stream_deadline;
        let (target_codec, target_out) = loop {
            self.validate_provisional_media_lifecycles(
                &lifecycles,
                &target_connection_id,
                target_transport,
                target_generation,
            )?;
            let source_audio = source_adapter
                .streams(source_connection_id.clone())
                .await?
                .into_iter()
                .find(|stream| stream.kind() == StreamKind::Audio);
            let target_audio = target_adapter
                .streams(target_connection_id.clone())
                .await?
                .into_iter()
                .find(|stream| stream.kind() == StreamKind::Audio);
            if let (Some(source_audio), Some(target_audio)) = (source_audio, target_audio) {
                // Early media is deliberately source-to-target only. Do not use
                // the source's outbound writer as a readiness probe: staged SIP
                // keeps that direction disabled until final answer. The
                // non-destructive source probe instead guarantees that codec()
                // is final before the graph permanently acquires frames_in.
                if source_audio.source_ready() {
                    if let Ok(target_out) = target_audio.try_frames_out() {
                        let source_codec = source_audio.codec();
                        let target_codec = target_audio.codec();
                        validate_media_graph_codec(&source_codec)?;
                        validate_media_graph_codec(&target_codec)?;
                        break (target_codec, target_out);
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err(RvoipError::AdmissionRejected(
                    "provisional media streams did not become ready before deadline",
                ));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        let graph = self
            .media_graph_for_connection(source_connection_id.clone())
            .await?;
        let route = graph.add_managed_sink(target_codec, target_out)?;
        if route.wait_active().await.is_err() {
            let _ = route.remove().await;
            return Err(RvoipError::InvalidState(
                "provisional media route terminated during setup",
            ));
        }
        if let Err(error) = self.validate_provisional_media_lifecycles(
            &lifecycles,
            &target_connection_id,
            target_transport,
            target_generation,
        ) {
            let _ = route.remove().await;
            return Err(error);
        }
        // Avoid retaining the vector's capacity (and make it explicit that no
        // lifecycle guard escapes in the returned owned media lease).
        lifecycles.clear();
        Ok(ProvisionalMediaRoute::new(
            source_connection_id,
            target_connection_id,
            route,
        ))
    }

    fn track_connection(
        &self,
        conn: &ConnectionId,
        transport: Transport,
        inbound_context: Option<InboundConnectionContext>,
    ) -> bool {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.ensure_connection_lifecycle(conn) {
            return false;
        }
        if let Some(mut entry) = self.connections.get_mut(conn) {
            if entry.transport != transport || entry.direction != Direction::Inbound {
                return false;
            }
            if !entry.inbound_context_retired && entry.inbound_context.is_none() {
                entry.inbound_context = match (inbound_context, entry.principal.as_ref()) {
                    (Some(context), Some(principal))
                        if !context.is_bound_to(conn, transport, principal) =>
                    {
                        entry.inbound_context_retired = true;
                        None
                    }
                    (candidate, _) => candidate,
                };
            }
        } else {
            self.connections.insert(
                conn.clone(),
                ConnectionEntry {
                    transport,
                    direction: Direction::Inbound,
                    principal: None,
                    inbound_context,
                    inbound_context_retired: false,
                    inbound_publication: InboundPublicationState::NotInbound,
                    inbound_admission_terminal: None,
                    staged_inbound_data: None,
                    normalized_lifecycle_was_visible: false,
                    deferred_authentication: None,
                    deferred_principal_authentication: None,
                    end_request: ConnectionEndRequest::None,
                },
            );
        }
        true
    }

    fn adapter_connection_is_live(&self, transport: Transport, conn: &ConnectionId) -> bool {
        self.adapters
            .get(&transport)
            .is_some_and(|adapter| adapter.is_connection_live(conn))
    }

    /// Whether core has announced this Connection and not yet retired it.
    fn connection_is_published(&self, conn: &ConnectionId) -> bool {
        self.connections.get(conn).is_some_and(|entry| {
            matches!(
                entry.inbound_publication,
                InboundPublicationState::Published
            )
        })
    }

    fn connection_owned_by_other_transport(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
    ) -> bool {
        self.connections
            .get(connection_id)
            .is_some_and(|entry| entry.transport != transport)
    }

    async fn reject_colliding_adapter_route(
        &self,
        transport: Transport,
        connection_id: ConnectionId,
    ) {
        let Ok(adapter) = self.adapter(transport) else {
            return;
        };
        // A colliding adapter may already have retained an attachment token;
        // drain it without exposing or storing it in the owning core route.
        let _ = adapter.take_inbound_context(&connection_id);
        let admission_notification = self.claim_current_inbound_admission_notification(
            &connection_id,
            transport,
            false,
            false,
        );
        metrics::counter!(
            "rvoip_core_connection_transport_collision_total",
            "transport" => format!("{transport:?}")
        )
        .increment(1);
        if let Some(notification) = admission_notification {
            notification.deliver();
        }
        let _ = tokio::time::timeout(INBOUND_ADMISSION_ADAPTER_CLEANUP_TIMEOUT, async {
            if adapter
                .reject(connection_id.clone(), RejectReason::ServerError)
                .await
                .is_err()
            {
                let _ = adapter
                    .end(
                        connection_id.clone(),
                        EndReason::Failed {
                            detail: "connection ID transport collision".into(),
                        },
                    )
                    .await;
            }
        })
        .await;
        if self.bounded_connection_lifecycles_enabled()
            && !adapter.is_connection_live(&connection_id)
        {
            let _registry = self
                .connection_registry_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(current) = self.connection_lifecycles.get(&connection_id) {
                let state = current.lock().unwrap_or_else(|p| p.into_inner());
                if state.retired {
                    current.key().complete_lifecycle_cleanup();
                }
            }
            self.reclaim_completed_connection_lifecycle_locked(&connection_id);
        }
    }

    async fn cleanup_failed_adapter_route(
        &self,
        adapter: Arc<dyn ConnectionAdapter>,
        transport: Transport,
        connection_id: &ConnectionId,
        detail: &'static str,
    ) {
        if !adapter.is_connection_live(connection_id) {
            return;
        }
        let lifecycle_generation = self
            .connection_lifecycles
            .get(connection_id)
            .map(|state| {
                state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .generation
            })
            .unwrap_or(0);
        let quarantine_inserted = {
            let _registry = self
                .connection_registry_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.adapter_cleanup_quarantines.len()
                < self.connection_id_budget.load(Ordering::Relaxed)
            {
                self.adapter_cleanup_quarantines.insert(
                    connection_id.clone(),
                    AdapterCleanupQuarantine {
                        transport,
                        lifecycle_generation,
                    },
                );
                true
            } else {
                false
            }
        };
        if !quarantine_inserted {
            metrics::counter!("rvoip_core_adapter_cleanup_quarantine_exhausted_total").increment(1);
        }
        let stopped = tokio::time::timeout(
            INBOUND_ADMISSION_ADAPTER_CLEANUP_TIMEOUT,
            adapter.end(
                connection_id.clone(),
                EndReason::Failed {
                    detail: detail.into(),
                },
            ),
        )
        .await
        .is_ok_and(|result| result.is_ok());
        if stopped {
            self.resolve_adapter_cleanup_quarantine(connection_id, transport, lifecycle_generation);
        } else {
            metrics::counter!(
                "rvoip_core_adapter_cleanup_total",
                "result" => "quarantined",
                "transport" => format!("{transport:?}")
            )
            .increment(1);
        }
    }

    fn track_connection_principal(
        &self,
        conn: &ConnectionId,
        transport: Transport,
        principal: AuthenticatedPrincipal,
    ) -> bool {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.ensure_connection_lifecycle(conn) {
            return false;
        }
        if let Some(mut entry) = self.connections.get_mut(conn) {
            if entry.transport != transport || entry.direction != Direction::Inbound {
                return false;
            }
            if entry
                .inbound_context
                .as_ref()
                .is_some_and(|context| !context.is_bound_to(conn, transport, &principal))
            {
                entry.inbound_context = None;
                entry.inbound_context_retired = true;
            }
            entry.principal = Some(principal);
        } else {
            self.connections.insert(
                conn.clone(),
                ConnectionEntry {
                    transport,
                    direction: Direction::Inbound,
                    principal: Some(principal),
                    inbound_context: None,
                    inbound_context_retired: false,
                    inbound_publication: InboundPublicationState::NotInbound,
                    inbound_admission_terminal: None,
                    staged_inbound_data: None,
                    normalized_lifecycle_was_visible: false,
                    deferred_authentication: None,
                    deferred_principal_authentication: None,
                    end_request: ConnectionEndRequest::None,
                },
            );
        }
        true
    }

    fn mark_connection_inbound(&self, conn: &ConnectionId) -> Result<()> {
        let mut entry = self
            .connections
            .get_mut(conn)
            .ok_or_else(|| RvoipError::ConnectionNotFound(conn.clone()))?;
        if entry.direction != Direction::Inbound {
            return Err(RvoipError::AdmissionRejected(
                "connection direction is not inbound",
            ));
        }
        if entry.inbound_publication == InboundPublicationState::NotInbound {
            entry.inbound_publication = InboundPublicationState::Unseen;
        }
        Ok(())
    }

    fn ensure_connection_lifecycle(&self, connection_id: &ConnectionId) -> bool {
        self.connection_lifecycle_started
            .store(true, Ordering::Release);
        if self.bounded_connection_lifecycles_enabled() {
            if !self.adapter_identity_is_authoritative(connection_id)
                || connection_id.lifecycle_retired()
            {
                return false;
            }
        }
        if let Some(state) = self.connection_lifecycles.get(connection_id) {
            let state = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            return state.active && !state.retired;
        }
        let retained = self.connection_lifecycles.len();
        if retained >= self.connection_id_budget.load(Ordering::Relaxed) {
            metrics::counter!("rvoip_core_connection_id_budget_exhausted_total").increment(1);
            return false;
        }
        if self.bounded_connection_lifecycles_enabled() && !connection_id.claim_lifecycle() {
            return false;
        }
        let state = self
            .connection_lifecycles
            .entry(connection_id.clone())
            .or_insert_with(|| {
                Arc::new(Mutex::new(ConnectionLifecycleState {
                    generation: 1,
                    active: true,
                    retired: false,
                    admission_outcomes_notified: HashSet::new(),
                    operational_connected_emitted: false,
                    outbound_peer_dependency: None,
                }))
            })
            .clone();
        let state = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active && !state.retired
    }

    fn retire_untracked_connection_id(&self, connection_id: &ConnectionId) {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.connection_lifecycles.contains_key(connection_id) {
            return;
        }
        if self.bounded_connection_lifecycles_enabled() {
            // A claimed capability missing here belongs to another core.
            if !connection_id.lifecycle_claimed() {
                connection_id.retire_lifecycle();
            }
            return;
        }
        if self.connection_lifecycles.len() >= self.connection_id_budget.load(Ordering::Relaxed) {
            metrics::counter!("rvoip_core_connection_id_budget_exhausted_total").increment(1);
            return;
        }
        self.connection_lifecycles.insert(
            connection_id.clone(),
            Arc::new(Mutex::new(ConnectionLifecycleState {
                generation: 1,
                active: false,
                retired: true,
                admission_outcomes_notified: HashSet::new(),
                operational_connected_emitted: false,
                outbound_peer_dependency: None,
            })),
        );
    }

    fn inbound_admission_confirmation_adapter(
        &self,
        transport: Transport,
    ) -> Option<Arc<dyn ConnectionAdapter>> {
        if self.inbound_admission_gate.get().is_none() {
            return None;
        }
        let adapter = self.adapter(transport).ok()?;
        adapter
            .supports_inbound_admission_confirmation()
            .then_some(adapter)
    }

    fn claim_ticketed_inbound_admission_notification(
        &self,
        lifecycle: &ConnectionLifecycleTicket,
        transport: Transport,
        accepted: bool,
    ) -> Option<InboundAdmissionNotification> {
        let adapter = self.inbound_admission_confirmation_adapter(transport)?;
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current = self.connection_lifecycles.get(&lifecycle.connection_id)?;
        if !Arc::ptr_eq(current.value(), &lifecycle.state) {
            return None;
        }
        let mut state = lifecycle
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.active || state.retired || state.generation != lifecycle.generation {
            return None;
        }
        if !state
            .admission_outcomes_notified
            .insert((lifecycle.generation, transport))
        {
            return None;
        }
        Some(InboundAdmissionNotification {
            adapter,
            connection_id: lifecycle.connection_id.clone(),
            lifecycle_generation: lifecycle.generation,
            accepted,
        })
    }

    /// Claim a notification for a transport route that never acquired core
    /// ownership (malformed input or an ID collision), or for the currently
    /// tracked inbound route during terminal cleanup.
    fn claim_current_inbound_admission_notification(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        accepted: bool,
        require_owned_inbound: bool,
    ) -> Option<InboundAdmissionNotification> {
        let adapter = self.inbound_admission_confirmation_adapter(transport)?;
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let lifecycle = if let Some(existing) = self.connection_lifecycles.get(connection_id) {
            Arc::clone(existing.value())
        } else {
            if require_owned_inbound {
                return None;
            }
            if self.connection_lifecycles.len() >= self.connection_id_budget.load(Ordering::Relaxed)
            {
                metrics::counter!(
                    "rvoip_core_inbound_admission_confirmation_dropped_total",
                    "reason" => "connection_id_budget"
                )
                .increment(1);
                return None;
            }
            if self.bounded_connection_lifecycles_enabled() {
                if !connection_id.has_lifecycle_fence()
                    || connection_id.lifecycle_retired()
                    || connection_id.lifecycle_claimed()
                {
                    return None;
                }
                connection_id.retire_lifecycle();
            }
            let lifecycle = Arc::new(Mutex::new(ConnectionLifecycleState {
                generation: 1,
                active: false,
                retired: true,
                admission_outcomes_notified: HashSet::new(),
                operational_connected_emitted: false,
                outbound_peer_dependency: None,
            }));
            self.connection_lifecycles
                .insert(connection_id.clone(), Arc::clone(&lifecycle));
            lifecycle
        };
        let mut state = lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if require_owned_inbound {
            let entry = self.connections.get(connection_id)?;
            if !state.active
                || state.retired
                || entry.transport != transport
                || entry.direction != Direction::Inbound
                || entry.inbound_publication == InboundPublicationState::NotInbound
            {
                return None;
            }
        }
        let lifecycle_generation = state.generation;
        if !state
            .admission_outcomes_notified
            .insert((lifecycle_generation, transport))
        {
            return None;
        }
        Some(InboundAdmissionNotification {
            adapter,
            connection_id: connection_id.clone(),
            lifecycle_generation,
            accepted,
        })
    }

    /// Reserve a never-before-seen ID for one outbound route. Unlike the
    /// legacy generic tracker this refuses active inbound setup, active
    /// outbound routes, and retired IDs alike.
    fn claim_outbound_connection(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
    ) -> Result<ConnectionLifecycleTicket> {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.connection_lifecycle_started
            .store(true, Ordering::Release);
        if self.bounded_connection_lifecycles_enabled() {
            if !self.adapter_identity_is_authoritative(connection_id)
                || connection_id.lifecycle_retired()
            {
                return Err(RvoipError::AdmissionRejected(
                    "outbound identity lacks live lifecycle authority",
                ));
            }
        }
        if self.connections.contains_key(connection_id)
            || self.connection_lifecycles.contains_key(connection_id)
        {
            return Err(RvoipError::AdmissionRejected(
                "outbound connection ID is not vacant",
            ));
        }
        if self.connection_lifecycles.len() >= self.connection_id_budget.load(Ordering::Relaxed) {
            metrics::counter!("rvoip_core_connection_id_budget_exhausted_total").increment(1);
            return Err(RvoipError::AdmissionRejected(
                "connection ID registry is full",
            ));
        }
        if self.bounded_connection_lifecycles_enabled() && !connection_id.claim_lifecycle() {
            return Err(RvoipError::AdmissionRejected(
                "connection identity has already been claimed",
            ));
        }
        let state = Arc::new(Mutex::new(ConnectionLifecycleState {
            generation: 1,
            active: true,
            retired: false,
            admission_outcomes_notified: HashSet::new(),
            operational_connected_emitted: false,
            outbound_peer_dependency: None,
        }));
        self.connection_lifecycles
            .insert(connection_id.clone(), Arc::clone(&state));
        self.connections.insert(
            connection_id.clone(),
            ConnectionEntry {
                transport,
                direction: Direction::Outbound,
                principal: None,
                inbound_context: None,
                inbound_context_retired: true,
                inbound_publication: InboundPublicationState::NotInbound,
                inbound_admission_terminal: None,
                staged_inbound_data: None,
                normalized_lifecycle_was_visible: false,
                deferred_authentication: None,
                deferred_principal_authentication: None,
                end_request: ConnectionEndRequest::None,
            },
        );
        Ok(ConnectionLifecycleTicket {
            connection_id: connection_id.clone(),
            generation: 1,
            state,
        })
    }

    fn capture_connection_lifecycles(
        &self,
        connection_ids: &[ConnectionId],
    ) -> Result<Vec<ConnectionLifecycleTicket>> {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut connection_ids = connection_ids.to_vec();
        connection_ids.sort();
        connection_ids.dedup();
        let mut tickets = Vec::with_capacity(connection_ids.len());
        for connection_id in connection_ids {
            if !self.connections.contains_key(&connection_id) {
                return Err(RvoipError::ConnectionNotFound(connection_id));
            }
            let state = self
                .connection_lifecycles
                .get(&connection_id)
                .map(|entry| Arc::clone(entry.value()))
                .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
            let generation = {
                let state_guard = state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !state_guard.active || state_guard.retired {
                    return Err(RvoipError::ConnectionNotFound(connection_id));
                }
                state_guard.generation
            };
            tickets.push(ConnectionLifecycleTicket {
                connection_id,
                generation,
                state,
            });
        }
        Ok(tickets)
    }

    fn capture_stream_wait_context(
        &self,
        connection_id: &ConnectionId,
    ) -> std::result::Result<(ConnectionLifecycleTicket, Transport), StreamWaitError> {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let connection = self
            .connections
            .get(connection_id)
            .ok_or(StreamWaitError::ConnectionNotFound)?;
        let lifecycle = self
            .connection_lifecycles
            .get(connection_id)
            .ok_or(StreamWaitError::ConnectionNotFound)?;
        let state = lifecycle
            .value()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.active || state.retired {
            return Err(StreamWaitError::ConnectionNotFound);
        }
        let ticket = ConnectionLifecycleTicket {
            connection_id: connection_id.clone(),
            generation: state.generation,
            state: Arc::clone(lifecycle.value()),
        };
        let transport = connection.transport;
        drop(state);
        drop(lifecycle);
        drop(connection);
        Ok((ticket, transport))
    }

    fn validate_stream_wait_lifecycle(
        &self,
        lifecycle: &ConnectionLifecycleTicket,
    ) -> std::result::Result<(), StreamWaitError> {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(current) = self.connection_lifecycles.get(&lifecycle.connection_id) else {
            return Err(StreamWaitError::ConnectionTerminated);
        };
        if !Arc::ptr_eq(current.value(), &lifecycle.state) {
            return Err(StreamWaitError::GenerationReplaced);
        }
        let state = lifecycle
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.generation != lifecycle.generation {
            return if state.retired || !state.active {
                Err(StreamWaitError::ConnectionTerminated)
            } else {
                Err(StreamWaitError::GenerationReplaced)
            };
        }
        if !state.active
            || state.retired
            || !self.connections.contains_key(&lifecycle.connection_id)
        {
            return Err(StreamWaitError::ConnectionTerminated);
        }
        Ok(())
    }

    fn lock_connection_lifecycles<'a>(
        &self,
        tickets: &'a [ConnectionLifecycleTicket],
    ) -> Result<Vec<std::sync::MutexGuard<'a, ConnectionLifecycleState>>> {
        let guards = tickets
            .iter()
            .map(|ticket| {
                ticket
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            })
            .collect::<Vec<_>>();
        for (ticket, state) in tickets.iter().zip(&guards) {
            if !state.active
                || state.retired
                || state.generation != ticket.generation
                || !self.connections.contains_key(&ticket.connection_id)
            {
                return Err(RvoipError::ConnectionNotFound(ticket.connection_id.clone()));
            }
        }
        Ok(guards)
    }

    fn validate_connection_lifecycles(&self, tickets: &[ConnectionLifecycleTicket]) -> Result<()> {
        drop(self.lock_connection_lifecycles(tickets)?);
        Ok(())
    }

    /// Revalidate a media observation against the exact route incarnation
    /// after acquiring the authoritative event-order lock. This is the final
    /// fence that prevents a retained graph observation from appearing after
    /// terminal teardown or against a colliding transport route.
    fn media_activity_lifecycle_decision(
        &self,
        lifecycle: &ConnectionLifecycleTicket,
        transport: Transport,
    ) -> MediaActivityLifecycleDecision {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(current) = self.connection_lifecycles.get(&lifecycle.connection_id) else {
            return MediaActivityLifecycleDecision::Retired;
        };
        if !Arc::ptr_eq(current.value(), &lifecycle.state) {
            return MediaActivityLifecycleDecision::Retired;
        }
        let state = lifecycle
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.active || state.retired || state.generation != lifecycle.generation {
            return MediaActivityLifecycleDecision::Retired;
        }
        let Some(entry) = self.connections.get(&lifecycle.connection_id) else {
            return MediaActivityLifecycleDecision::Retired;
        };
        if entry.transport != transport
            || entry.inbound_publication != InboundPublicationState::Published
        {
            return MediaActivityLifecycleDecision::Retired;
        }
        if state.operational_connected_emitted {
            MediaActivityLifecycleDecision::Publish
        } else {
            MediaActivityLifecycleDecision::AwaitConnected
        }
    }

    fn complete_inbound_admission_terminal(
        entry: &ConnectionEntry,
        lifecycle_generation: u64,
        termination: InboundAdmissionTermination,
    ) {
        let Some(signal) = entry.inbound_admission_terminal.as_ref() else {
            return;
        };
        if signal.lifecycle_generation != lifecycle_generation {
            return;
        }
        if signal.sender.send_if_modified(|current| {
            if current.is_some() {
                false
            } else {
                *current = Some(termination);
                true
            }
        }) {
            let result = match termination {
                InboundAdmissionTermination::Cancelled => "cancelled",
                InboundAdmissionTermination::RemoteEnded => "remote_ended",
                InboundAdmissionTermination::Failed => "failed",
            };
            metrics::counter!(
                "rvoip_core_inbound_admission_terminal_total",
                "result" => result
            )
            .increment(1);
        }
    }

    fn begin_ticketed_connection_teardown(
        &self,
        ticket: &ConnectionLifecycleTicket,
    ) -> Option<ForgottenConnection> {
        let removed = {
            let _registry = self
                .connection_registry_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let current = self.connection_lifecycles.get(&ticket.connection_id)?;
            if !Arc::ptr_eq(current.value(), &ticket.state) {
                return None;
            }
            let mut lifecycle = ticket
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !lifecycle.active || lifecycle.retired || lifecycle.generation != ticket.generation {
                return None;
            }
            if let Some(entry) = self.connections.get(&ticket.connection_id) {
                Self::complete_inbound_admission_terminal(
                    &entry,
                    ticket.generation,
                    InboundAdmissionTermination::Failed,
                );
            }
            let removed = self.connections.remove(&ticket.connection_id)?;
            if self.bounded_connection_lifecycles_enabled() {
                current.key().retire_lifecycle();
            }
            lifecycle.revoke_outbound_peer_dependency();
            lifecycle.active = false;
            lifecycle.retired = true;
            lifecycle.generation = lifecycle.generation.saturating_add(1);
            removed
        };
        self.drop_connection_subscriptions(&ticket.connection_id);
        Some(ForgottenConnection {
            was_tracked: true,
            normalized_lifecycle_was_visible: removed.1.normalized_lifecycle_was_visible,
        })
    }

    async fn rollback_ticketed_connection(&self, ticket: &ConnectionLifecycleTicket) -> bool {
        let Some(forgotten) = self.begin_ticketed_connection_teardown(ticket) else {
            return false;
        };
        self.finish_connection_teardown(&ticket.connection_id, forgotten)
            .await;
        true
    }

    fn bind_connection_to_session_probe(&self, session_id: &SessionId) -> Result<()> {
        let sess_arc = self
            .sessions
            .get(session_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::SessionNotFound(session_id.clone()))?;
        let sess = sess_arc.read().expect("session lock poisoned");
        if matches!(
            sess.state,
            SessionState::Ending | SessionState::Ended | SessionState::Failed
        ) {
            return Err(RvoipError::InvalidState(
                "originate_connection: target session is ended",
            ));
        }
        Ok(())
    }

    fn bind_published_connection_to_session(
        &self,
        lifecycle: &ConnectionLifecycleTicket,
        session_id: &SessionId,
        participant_id: ParticipantId,
    ) -> Result<ConnectionSessionBinding> {
        let session = self
            .sessions
            .get(session_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::SessionNotFound(session_id.clone()))?;
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current = self
            .connection_lifecycles
            .get(&lifecycle.connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(lifecycle.connection_id.clone()))?;
        if !Arc::ptr_eq(current.value(), &lifecycle.state) {
            return Err(RvoipError::ConnectionNotFound(
                lifecycle.connection_id.clone(),
            ));
        }
        let state = lifecycle
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.active || state.retired || state.generation != lifecycle.generation {
            return Err(RvoipError::ConnectionNotFound(
                lifecycle.connection_id.clone(),
            ));
        }
        let entry = self
            .connections
            .get(&lifecycle.connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(lifecycle.connection_id.clone()))?;
        if entry.inbound_publication != InboundPublicationState::Published {
            return Err(RvoipError::AdmissionRejected(
                "connection is not operational",
            ));
        }
        drop(entry);

        let existing_session = self
            .sessions_by_connection
            .get(&lifecycle.connection_id)
            .map(|entry| entry.value().clone());
        if existing_session
            .as_ref()
            .is_some_and(|existing| existing != session_id)
        {
            return Err(RvoipError::InvalidState(
                "connection is already bound to another session",
            ));
        }
        let mut session_guard = session.write().expect("session lock poisoned");
        if matches!(
            session_guard.state,
            SessionState::Ending | SessionState::Ended | SessionState::Failed
        ) {
            return Err(RvoipError::InvalidState(
                "route_inbound_connection: target session is ended",
            ));
        }
        if existing_session.is_some() {
            let same_binding = session_guard
                .connections
                .get(&lifecycle.connection_id)
                .is_some_and(|connection| connection.participant_id == participant_id);
            if !same_binding {
                return Err(RvoipError::InvalidState(
                    "connection session binding is inconsistent",
                ));
            }
            return Ok(ConnectionSessionBinding {
                connection_id: lifecycle.connection_id.clone(),
                session_id: session_id.clone(),
                participant_id,
                lifecycle: lifecycle.clone(),
                inserted: false,
                activated_session: false,
                resumed_grace: false,
            });
        }

        session_guard.connections.insert(
            lifecycle.connection_id.clone(),
            ConnectionRef {
                id: lifecycle.connection_id.clone(),
                participant_id: participant_id.clone(),
            },
        );
        let activated_session = session_guard.state == SessionState::Initiating;
        if activated_session {
            session_guard.state = SessionState::Active;
        }
        self.sessions_by_connection
            .insert(lifecycle.connection_id.clone(), session_id.clone());
        let resumed_grace = self.resume_session_grace(session_id);
        // Live Session recordings and transcriptions cover late joiners. With
        // none running anywhere this is one atomic load.
        if self.session_observers_active() {
            self.schedule_session_coverage(
                session_id.clone(),
                Some(lifecycle.connection_id.clone()),
            );
        }
        Ok(ConnectionSessionBinding {
            connection_id: lifecycle.connection_id.clone(),
            session_id: session_id.clone(),
            participant_id,
            lifecycle: lifecycle.clone(),
            inserted: true,
            activated_session,
            resumed_grace,
        })
    }

    fn rollback_connection_session_binding(&self, binding: &ConnectionSessionBinding) {
        // Re-arm a resumed grace window only after every lock is released, so
        // `SessionGraceStarted` is never emitted under the registry or
        // lifecycle locks.
        if let Some((generation, grace)) = self.rollback_connection_session_binding_locked(binding)
        {
            self.start_session_grace(binding.session_id.clone(), generation, grace, Utc::now());
        }
    }

    /// Body of [`Self::rollback_connection_session_binding`]. Returns the
    /// grace window to re-arm when the rolled-back bind had resumed one.
    fn rollback_connection_session_binding_locked(
        &self,
        binding: &ConnectionSessionBinding,
    ) -> Option<(u64, Duration)> {
        if !binding.inserted {
            return None;
        }
        let Some(session) = self
            .sessions
            .get(&binding.session_id)
            .map(|entry| Arc::clone(entry.value()))
        else {
            return None;
        };
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(current) = self.connection_lifecycles.get(&binding.connection_id) else {
            return None;
        };
        if !Arc::ptr_eq(current.value(), &binding.lifecycle.state) {
            return None;
        }
        let state = binding
            .lifecycle
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.active
            || state.retired
            || state.generation != binding.lifecycle.generation
            || !self.connections.contains_key(&binding.connection_id)
        {
            return None;
        }
        let current_session = self
            .sessions_by_connection
            .get(&binding.connection_id)
            .map(|entry| entry.value().clone());
        if current_session.as_ref() != Some(&binding.session_id) {
            return None;
        }
        let mut session_guard = session.write().expect("session lock poisoned");
        let same_binding = session_guard
            .connections
            .get(&binding.connection_id)
            .is_some_and(|connection| connection.participant_id == binding.participant_id);
        if !same_binding {
            return None;
        }
        session_guard.connections.remove(&binding.connection_id);
        self.sessions_by_connection
            .remove_if(&binding.connection_id, |_, session_id| {
                session_id == &binding.session_id
            });
        if binding.activated_session
            && session_guard.state == SessionState::Active
            && session_guard.connections.is_empty()
        {
            session_guard.state = SessionState::Initiating;
        }
        // The rolled-back bind had resumed a grace window; reopen it so the
        // Session still ends if nothing else rejoins.
        if binding.resumed_grace
            && session_guard.state == SessionState::Active
            && session_guard.connections.is_empty()
        {
            if let Some(grace) = self.session_grace_period() {
                let generation = self
                    .session_grace_generation
                    .fetch_add(1, Ordering::Relaxed);
                if let Some(previous) = self
                    .session_grace
                    .insert(binding.session_id.clone(), GraceWindow::new(generation))
                {
                    previous.close();
                }
                return Some((generation, grace));
            }
        }
        None
    }

    fn commit_outbound_connection(
        &self,
        lifecycle: &ConnectionLifecycleTicket,
        transport: Transport,
        session_id: &SessionId,
        participant_id: ParticipantId,
    ) -> Result<ConnectionSessionBinding> {
        let session = self
            .sessions
            .get(session_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::SessionNotFound(session_id.clone()))?;
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current = self
            .connection_lifecycles
            .get(&lifecycle.connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(lifecycle.connection_id.clone()))?;
        if !Arc::ptr_eq(current.value(), &lifecycle.state) {
            return Err(RvoipError::ConnectionNotFound(
                lifecycle.connection_id.clone(),
            ));
        }
        let state = lifecycle
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.active || state.retired || state.generation != lifecycle.generation {
            return Err(RvoipError::ConnectionNotFound(
                lifecycle.connection_id.clone(),
            ));
        }
        let mut entry = self
            .connections
            .get_mut(&lifecycle.connection_id)
            .ok_or_else(|| RvoipError::ConnectionNotFound(lifecycle.connection_id.clone()))?;
        if entry.transport != transport
            || entry.direction != Direction::Outbound
            || entry.inbound_publication != InboundPublicationState::NotInbound
        {
            return Err(RvoipError::AdmissionRejected(
                "outbound lifecycle claim is not publishable",
            ));
        }
        if self
            .sessions_by_connection
            .contains_key(&lifecycle.connection_id)
        {
            return Err(RvoipError::InvalidState(
                "outbound connection is already bound to a session",
            ));
        }
        let mut session_guard = session.write().expect("session lock poisoned");
        if matches!(
            session_guard.state,
            SessionState::Ending | SessionState::Ended | SessionState::Failed
        ) {
            return Err(RvoipError::InvalidState(
                "originate_connection: target session is ended",
            ));
        }
        session_guard.connections.insert(
            lifecycle.connection_id.clone(),
            ConnectionRef {
                id: lifecycle.connection_id.clone(),
                participant_id: participant_id.clone(),
            },
        );
        let activated_session = session_guard.state == SessionState::Initiating;
        if activated_session {
            session_guard.state = SessionState::Active;
        }
        self.sessions_by_connection
            .insert(lifecycle.connection_id.clone(), session_id.clone());
        let resumed_grace = self.resume_session_grace(session_id);
        entry.inbound_publication = InboundPublicationState::Published;
        entry.normalized_lifecycle_was_visible = true;
        self.emit(Event::ConnectionOutbound {
            connection_id: lifecycle.connection_id.clone(),
            at: Utc::now(),
        });
        // Live Session recordings and transcriptions cover late joiners. With
        // none running anywhere this is one atomic load.
        if self.session_observers_active() {
            self.schedule_session_coverage(
                session_id.clone(),
                Some(lifecycle.connection_id.clone()),
            );
        }
        Ok(ConnectionSessionBinding {
            connection_id: lifecycle.connection_id.clone(),
            session_id: session_id.clone(),
            participant_id,
            lifecycle: lifecycle.clone(),
            inserted: true,
            activated_session,
            resumed_grace,
        })
    }

    /// Close `session_id`'s grace window because a Connection joined it.
    /// Called under the Session's lock right after the bind. Returns whether
    /// a window was open; the caller reports `SessionGraceRejoined` through
    /// [`Self::report_grace_rejoined`] once its locks are released.
    fn resume_session_grace(&self, session_id: &SessionId) -> bool {
        self.session_grace_period().is_some() && self.close_session_grace(session_id)
    }

    /// Remove `session_id`'s grace window, if any, and abort its timer.
    fn close_session_grace(&self, session_id: &SessionId) -> bool {
        match self.session_grace.remove(session_id) {
            Some((_, window)) => {
                window.close();
                true
            }
            None => false,
        }
    }

    /// Report `SessionGraceRejoined` for a bind that closed a grace window.
    /// Called with no registry, lifecycle or Session lock held.
    fn report_grace_rejoined(&self, binding: &ConnectionSessionBinding) {
        if binding.resumed_grace {
            self.emit(Event::SessionGraceRejoined {
                session_id: binding.session_id.clone(),
                connection_id: binding.connection_id.clone(),
                at: Utc::now(),
            });
        }
    }

    /// If `conn` is currently in a cross-transport bridge, return the
    /// peer `ConnectionId` on the other leg. Gap plan §4.3 / v1 punch
    /// list — used by the DTMF auto-route in the `AdapterEvent::Dtmf`
    /// handler to forward digits across the bridge when one side
    /// signals DTMF out-of-band (e.g. UCTP `dtmf.send` envelope) and
    /// the bridged peer needs to inject the corresponding RFC 4733
    /// telephone-event packets onto its outbound RTP.
    pub fn bridge_peer_of(&self, conn: &ConnectionId) -> Option<ConnectionId> {
        let _guard = self
            .bridge_ownership_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let bridge_id = self
            .cross_bridge_owners
            .get(conn)
            .map(|owner| owner.value().clone())?;
        self.cross_bridges.get(&bridge_id).and_then(|entry| {
            let bridge = entry.value();
            if &bridge.a == conn {
                Some(bridge.b.clone())
            } else if &bridge.b == conn {
                Some(bridge.a.clone())
            } else {
                None
            }
        })
    }

    /// Offers one validated inbound application data message to the exact
    /// bridge route that owns its source connection. This path performs no
    /// await and never invokes an application policy on adapter-event ingest.
    fn forward_bridged_data_message(&self, source: &ConnectionId, message: DataMessage) {
        let _guard = self
            .bridge_ownership_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(bridge_id) = self
            .cross_bridge_owners
            .get(source)
            .map(|owner| owner.value().clone())
        else {
            return;
        };
        let Some(route) = self.cross_bridge_data_routes.get(&bridge_id) else {
            return;
        };
        route.try_forward(source, message);
    }

    fn reserve_cross_bridge(
        &self,
        bridge_id: BridgeId,
        a: ConnectionId,
        b: ConnectionId,
    ) -> Result<BridgeReservation> {
        let _guard = self
            .bridge_ownership_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.cross_bridge_owners.contains_key(&a) || self.cross_bridge_owners.contains_key(&b) {
            return Err(RvoipError::AdmissionRejected("connection already bridged"));
        }
        self.cross_bridge_owners
            .insert(a.clone(), bridge_id.clone());
        self.cross_bridge_owners
            .insert(b.clone(), bridge_id.clone());
        Ok(BridgeReservation {
            bridge_id,
            a,
            b,
            owners: Arc::clone(&self.cross_bridge_owners),
            lock: Arc::clone(&self.bridge_ownership_lock),
            committed: false,
        })
    }

    fn reserve_cross_bridge_replacement_destination(
        &self,
        expected_bridge_id: &BridgeId,
        ingress: &ConnectionId,
        expected_destination: &ConnectionId,
        replacement_destination: ConnectionId,
        replacement_bridge_id: BridgeId,
    ) -> Result<ReplacementDestinationReservation> {
        let _guard = self
            .bridge_ownership_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let endpoints_match = self
            .cross_bridges
            .get(expected_bridge_id)
            .is_some_and(|bridge| {
                (&bridge.a == ingress && &bridge.b == expected_destination)
                    || (&bridge.b == ingress && &bridge.a == expected_destination)
            });
        let ingress_owner_matches = self
            .cross_bridge_owners
            .get(ingress)
            .is_some_and(|owner| owner.value() == expected_bridge_id);
        let destination_owner_matches = self
            .cross_bridge_owners
            .get(expected_destination)
            .is_some_and(|owner| owner.value() == expected_bridge_id);
        if !endpoints_match || !ingress_owner_matches || !destination_owner_matches {
            return Err(RvoipError::BridgeNotFound(expected_bridge_id.clone()));
        }
        if self
            .cross_bridge_owners
            .contains_key(&replacement_destination)
        {
            return Err(RvoipError::AdmissionRejected(
                "replacement destination is already bridged",
            ));
        }
        self.cross_bridge_owners.insert(
            replacement_destination.clone(),
            replacement_bridge_id.clone(),
        );
        Ok(ReplacementDestinationReservation {
            bridge_id: replacement_bridge_id,
            destination: replacement_destination,
            owners: Arc::clone(&self.cross_bridge_owners),
            lock: Arc::clone(&self.bridge_ownership_lock),
            committed: false,
        })
    }

    fn detach_cross_bridge_generation(
        bridge_id: &BridgeId,
        cross_bridges: &DashMap<BridgeId, CrossBridgeHandle>,
        data_routes: &DashMap<BridgeId, CrossBridgeDataRoute>,
        owners: &DashMap<ConnectionId, BridgeId>,
        ownership_lock: &Mutex<()>,
    ) -> (Option<CrossBridgeHandle>, Option<CrossBridgeDataRoute>) {
        let _guard = ownership_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let handle = cross_bridges.remove(bridge_id).map(|(_, handle)| handle);
        let data_route = data_routes.remove(bridge_id).map(|(_, route)| route);

        // Registry removal, forwarding quiescence, and ownership release are
        // one synchronous commit. Cleanup may yield or be cancelled after
        // this returns, but a removed generation cannot strand endpoint
        // ownership or continue forwarding into a subsequent bridge.
        if let Some(handle) = handle.as_ref() {
            handle.deactivate_media();
        }
        if let Some(data_route) = data_route.as_ref() {
            data_route.abort_workers();
        }
        let endpoints = handle
            .as_ref()
            .map(|handle| (&handle.a, &handle.b))
            .or_else(|| data_route.as_ref().map(|route| (&route.a, &route.b)));
        if let Some((a, b)) = endpoints {
            for connection_id in [a, b] {
                let owned_by_bridge = owners
                    .get(connection_id)
                    .is_some_and(|owner| owner.value() == bridge_id);
                if owned_by_bridge {
                    owners.remove(connection_id);
                }
            }
        }
        (handle, data_route)
    }

    async fn remove_cross_bridge_internal(&self, bridge_id: &BridgeId) -> Result<bool> {
        let (handle, data_route) = Self::detach_cross_bridge_generation(
            bridge_id,
            &self.cross_bridges,
            &self.cross_bridge_data_routes,
            &self.cross_bridge_owners,
            &self.bridge_ownership_lock,
        );
        let Some(mut handle) = handle else {
            if let Some(mut data_route) = data_route {
                data_route.stop().await;
            }
            return Ok(false);
        };
        let (result, ()) = tokio::join!(handle.stop(), async move {
            if let Some(mut data_route) = data_route {
                data_route.stop().await;
            }
        });
        result.map(|_| true)
    }

    fn cross_bridge_terminal_task(
        &self,
        bridge_id: BridgeId,
        statuses: Vec<MediaGraphRouteStatus>,
        mut data_terminal: tokio::sync::watch::Receiver<Option<BridgedDataTerminalReason>>,
    ) -> impl Future<Output = ()> + Send + 'static {
        let cross_bridges = Arc::clone(&self.cross_bridges);
        let data_routes = Arc::clone(&self.cross_bridge_data_routes);
        let owners = Arc::clone(&self.cross_bridge_owners);
        let ownership_lock = Arc::clone(&self.bridge_ownership_lock);
        let events = self.events.clone();
        let cross_crate_publisher = self.cross_crate_publisher.clone();
        let mut statuses = statuses.into_iter();
        let first_status = statuses.next();
        let second_status = statuses.next();
        debug_assert!(
            statuses.next().is_none(),
            "a bridge has at most two media routes"
        );
        let supervised_bridge_id = bridge_id.clone();
        async move {
            let first_terminal = async move {
                match first_status {
                    Some(status) => {
                        let _ = status.wait_terminal().await;
                        true
                    }
                    None => std::future::pending().await,
                }
            };
            let second_terminal = async move {
                match second_status {
                    Some(status) => {
                        let _ = status.wait_terminal().await;
                        true
                    }
                    None => std::future::pending().await,
                }
            };
            let data_route_terminal = async move {
                loop {
                    if matches!(
                        *data_terminal.borrow_and_update(),
                        Some(BridgedDataTerminalReason::PolicyPanicked)
                    ) {
                        return true;
                    }
                    if data_terminal.changed().await.is_err() {
                        return false;
                    }
                }
            };
            let should_remove = tokio::select! {
                terminal = first_terminal => terminal,
                terminal = second_terminal => terminal,
                terminal = data_route_terminal => terminal,
            };
            if !should_remove {
                return;
            }
            let (handle, data_route) = Self::detach_cross_bridge_generation(
                &supervised_bridge_id,
                &cross_bridges,
                &data_routes,
                &owners,
                &ownership_lock,
            );
            let Some(mut handle) = handle else {
                return;
            };
            let (result, ()) = tokio::join!(handle.stop(), async move {
                if let Some(mut data_route) = data_route {
                    data_route.stop().await;
                }
            });
            match result {
                Ok(()) => {
                    let event = Event::ConnectionsUnbridged {
                        bridge_id: supervised_bridge_id,
                        at: Utc::now(),
                    };
                    let _ =
                        Self::emit_to_channels(&events, cross_crate_publisher.as_deref(), event);
                }
                Err(error) => warn!(
                    bridge_id = %supervised_bridge_id,
                    %error,
                    "failed to converge bridge after a route terminated"
                ),
            }
        }
    }

    fn remove_recording_owner(&self, recording_id: &crate::ids::RecordingId) -> bool {
        let Some((_, mut handle)) = self.recordings.remove(recording_id) else {
            return false;
        };
        self.close_recording_spans(recording_id, None);
        drop(handle._permit.take());
        let mut media = std::mem::take(&mut handle.media);
        let sink = Arc::clone(&handle.sink);
        let vcon_ref = handle.vcon_ref.take();
        drop(handle);
        self.emit(Event::RecordingStopped {
            recording_id: recording_id.clone(),
            at: Utc::now(),
        });
        let recording_id = recording_id.clone();
        let events = self.events.clone();
        let cross_crate_publisher = self.cross_crate_publisher.clone();
        tokio::spawn(async move {
            let _ = media.drain_and_wait().await;
            let artifact = match sink.close().await {
                Ok(artifact) => artifact,
                Err(_) => {
                    let _ = Self::emit_to_channels(
                        &events,
                        cross_crate_publisher.as_deref(),
                        Event::RecordingFailed {
                            recording_id,
                            reason: RecordingFailure::SinkCloseFailed,
                            at: Utc::now(),
                        },
                    );
                    return;
                }
            };
            let event = Event::RecordingComplete {
                recording_id,
                sink: artifact.url,
                vcon_ref,
                at: Utc::now(),
            };
            let _ = Self::emit_to_channels(&events, cross_crate_publisher.as_deref(), event);
        });
        true
    }

    /// Stop tapping `connection_id` for a running recording, letting its
    /// queued frames reach the sink, and keep the recording going.
    fn retire_recording_leg(
        &self,
        recording_id: &crate::ids::RecordingId,
        connection_id: &ConnectionId,
    ) {
        let Some(mut entry) = self.recordings.get_mut(recording_id) else {
            return;
        };
        let handle = entry.value_mut();
        for route_id in handle.media.route_ids_for(connection_id) {
            self.retired_tap_routes.insert(route_id);
        }
        let legs = handle.media.take_for(connection_id);
        handle.connection_ids.retain(|id| id != connection_id);
        Self::release_coverage(&handle.covered, connection_id);
        drop(entry);
        if legs.is_empty() {
            self.close_recording_spans(recording_id, Some(connection_id));
            return;
        }
        // The span ends once the leg's queued frames have been written.
        let spans = Arc::clone(&self.recording_spans);
        let recording_id = recording_id.clone();
        let connection_id = connection_id.clone();
        tokio::spawn(async move {
            for (mut route, mut task) in legs {
                if let Some(route) = route.take() {
                    let _ = route.drain().await;
                }
                if tokio::time::timeout(Duration::from_secs(3), &mut task)
                    .await
                    .is_err()
                {
                    task.abort();
                }
            }
            Self::close_spans_in(&spans, &recording_id, Some(&connection_id));
        });
    }

    /// Close `connection_id`'s ASR stream in a running transcription and
    /// keep the transcription going.
    fn retire_transcription_leg(
        &self,
        transcription_id: &crate::ids::TranscriptionId,
        connection_id: &ConnectionId,
    ) {
        let Some(mut entry) = self.transcriptions.get_mut(transcription_id) else {
            return;
        };
        let handle = entry.value_mut();
        for route_id in handle.media.route_ids_for(connection_id) {
            self.retired_tap_routes.insert(route_id);
        }
        let segmented = handle.segments.is_some();
        if let Some(run) = &handle.segments {
            run.note_leg_reason(connection_id, TranscriptionEndReason::AudioEnded);
        }
        let legs = handle.media.take_for(connection_id);
        if let Some(stop) = handle.leg_stops.remove(connection_id) {
            // Signal rather than abort, so the task closes its ASR stream.
            stop.cancel();
        }
        handle.connection_ids.retain(|id| id != connection_id);
        Self::release_coverage(&handle.covered, connection_id);
        drop(entry);
        if legs.is_empty() {
            return;
        }
        let timeout = self.provider_teardown_timeout();
        let transcription_id = transcription_id.clone();
        let events = self.events.clone();
        let cross_crate_publisher = self.cross_crate_publisher.clone();
        // Tracked, so a shutdown drain waits for this leg's close as well.
        self.transcription_teardown_tasks.spawn(async move {
            let deadline = tokio::time::Instant::now() + timeout;
            let mut timed_out = false;
            for (mut route, mut task) in legs {
                if let Some(route) = route.take() {
                    let _ = route.remove().await;
                }
                if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                    task.abort();
                    timed_out = true;
                }
            }
            if timed_out && !segmented {
                Self::report_transcription_teardown(
                    &events,
                    cross_crate_publisher.as_deref(),
                    transcription_id,
                    Err(ProviderTeardownFailure::TimedOut),
                );
            }
        });
    }

    /// Remove a transcription and tear its legs down. `reason` is why it is
    /// ending; a per-segment run reports it, unless a leg failed.
    fn remove_transcription_owner(
        &self,
        id: &crate::ids::TranscriptionId,
        reason: TranscriptionEndReason,
    ) -> bool {
        let Some((_, mut handle)) = self.transcriptions.remove(id) else {
            return false;
        };
        self.forget_session_transcription(handle.session_id.as_ref(), id);
        let segments = handle.segments.take();
        if let Some(run) = &segments {
            run.note_cancel(reason);
        }
        // Signal rather than abort, so the task still closes its ASR stream.
        let stop = handle.media.begin_cooperative_stop();
        drop(handle);
        let timeout = self.provider_teardown_timeout();
        let id = id.clone();
        let events = self.events.clone();
        let cross_crate_publisher = self.cross_crate_publisher.clone();
        self.transcription_teardown_tasks.spawn(async move {
            Self::complete_teardown(
                &events,
                cross_crate_publisher.as_deref(),
                id,
                segments,
                stop,
                timeout,
            )
            .await;
        });
        true
    }

    /// Finish a torn-down transcription. A run of the older starts reports a
    /// failed teardown. A per-segment run instead waits, bounded, for its legs
    /// to emit their ends, then emits its own end once if it was announced.
    async fn complete_teardown(
        events: &broadcast::Sender<Event>,
        cross_crate_publisher: Option<&CrossCrateEventPublisher>,
        transcription_id: crate::ids::TranscriptionId,
        segments: Option<Arc<SegmentRun>>,
        stop: CooperativeStop,
        timeout: Duration,
    ) {
        let outcome = stop.finish(timeout).await;
        match segments {
            None => Self::report_transcription_teardown(
                events,
                cross_crate_publisher,
                transcription_id,
                outcome,
            ),
            Some(run) => {
                // Every admitted leg is awaited: the legs signalled above were
                // aborted at their deadline and finish at once, and a leg of a
                // run retired earlier is still counted. So the run's end comes
                // after every leg's end.
                if !run.wait_legs_idle(timeout).await {
                    warn!(
                        transcription_id = %run.transcription_id,
                        "a transcription leg did not end in time; closing the run"
                    );
                }
                // Legs still live are closed out here, and the run's end is
                // emitted after them, under the run's lock.
                run.close(|event| {
                    let _ = Self::emit_to_channels(events, cross_crate_publisher, event);
                });
            }
        }
    }

    /// Emit [`Event::TranscriptionFailed`] when bounded transcription
    /// teardown did not finish cleanly. A failing `AsrStream::close` is
    /// reported by the transcription task itself.
    fn report_transcription_teardown(
        events: &broadcast::Sender<Event>,
        cross_crate_publisher: Option<&CrossCrateEventPublisher>,
        transcription_id: crate::ids::TranscriptionId,
        outcome: std::result::Result<(), ProviderTeardownFailure>,
    ) {
        let reason = match outcome {
            Ok(()) => return,
            Err(ProviderTeardownFailure::TimedOut) => TranscriptionFailure::TeardownTimedOut,
            Err(ProviderTeardownFailure::CloseFailed) => TranscriptionFailure::CloseFailed,
            Err(_) => TranscriptionFailure::TaskFailed,
        };
        let _ = Self::emit_to_channels(
            events,
            cross_crate_publisher,
            Event::TranscriptionFailed {
                transcription_id,
                reason,
                at: Utc::now(),
            },
        );
    }

    /// Current bound on cooperative provider teardown.
    fn provider_teardown_timeout(&self) -> Duration {
        Duration::from_millis(self.provider_teardown_timeout_ms.load(Ordering::Relaxed))
    }

    /// Set how long AI-attachment and transcription teardown waits for the
    /// provider to finish (cancel in-flight TTS, close the ASR stream and the
    /// dialog session) before the task is aborted. The default is five
    /// seconds. A teardown that times out or whose ASR close fails emits [`Event::AiTeardownFailed`]
    /// for AI attachments; local routes and admission permits are released
    /// either way.
    pub fn set_provider_teardown_timeout(&self, timeout: Duration) {
        let millis = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        self.provider_teardown_timeout_ms
            .store(millis, Ordering::Relaxed);
    }

    /// Finish an AI attachment teardown: wait (bounded) for the provider task
    /// to close its ASR stream and dialog session, release the admission
    /// permit, and report the attachment terminal.
    #[allow(clippy::too_many_arguments)]
    async fn complete_ai_teardown(
        events: &broadcast::Sender<Event>,
        cross_crate_publisher: Option<&CrossCrateEventPublisher>,
        attachment_id: crate::ids::AiAttachmentId,
        stop: CooperativeStop,
        status: Arc<AiProviderStatus>,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
        timeout: Duration,
        announced: bool,
    ) {
        let outcome = stop.finish(timeout).await.and_then(|()| {
            status
                .close_failure
                .get()
                .map_or(Ok(()), |failure| Err(*failure))
        });
        drop(permit);
        // Never report the end of an attachment that was never announced.
        if !announced {
            return;
        }
        if let Err(reason) = outcome {
            let _ = Self::emit_to_channels(
                events,
                cross_crate_publisher,
                Event::AiTeardownFailed {
                    attachment_id: attachment_id.clone(),
                    reason,
                    at: Utc::now(),
                },
            );
        }
        // Built only when someone can receive it.
        if cross_crate_publisher.is_some() || events.receiver_count() > 0 {
            let _ = Self::emit_to_channels(
                events,
                cross_crate_publisher,
                Event::AiTerminated {
                    attachment_id: attachment_id.clone(),
                    outcome: status.end_with(AiTerminalOutcome::Ended),
                    at: Utc::now(),
                },
            );
        }
        let _ = Self::emit_to_channels(
            events,
            cross_crate_publisher,
            Event::AiDetached {
                attachment_id,
                at: Utc::now(),
            },
        );
    }

    /// Take an AI attachment's Participant out of its Session. The Session
    /// may already be gone, which leaves nothing to do.
    fn leave_ai_participant(&self, participant: Option<(SessionId, ParticipantId)>) {
        if let Some((session_id, participant_id)) = participant {
            let _ = self.leave_session_now(session_id, participant_id);
        }
    }

    /// The Participant an `attach_ai` attachment joined to its Session, while
    /// the attachment is live. `None` for an unknown attachment, or one whose
    /// Connection was not bound to a Session when it attached.
    pub fn ai_attachment_participant(
        &self,
        attachment_id: &crate::ids::AiAttachmentId,
    ) -> Option<ParticipantId> {
        self.ai_attachments
            .get(attachment_id)
            .and_then(|handle| handle.value().participant.as_ref().map(|(_, p)| p.clone()))
    }

    fn remove_ai_owner(&self, id: &crate::ids::AiAttachmentId) -> bool {
        self.remove_ai_owner_with(id, AiTerminalOutcome::Ended)
    }

    /// [`Self::remove_ai_owner`], reporting `trigger` as the outcome unless
    /// the attachment had already ended on its own.
    fn remove_ai_owner_with(
        &self,
        id: &crate::ids::AiAttachmentId,
        trigger: AiTerminalOutcome,
    ) -> bool {
        let Some((_, mut handle)) = self.ai_attachments.remove(id) else {
            return false;
        };
        self.leave_ai_participant(handle.participant.take());
        // Recorded before the signal: the task passes it to the dialog session.
        handle.status.end_with(trigger);
        // Signal rather than abort, so the task still cancels TTS and closes
        // its ASR stream and dialog session; the teardown finishes on a spawned task because this
        // path runs from synchronous Connection cleanup.
        let stop = handle.media.begin_cooperative_stop();
        let permit = handle._permit.take();
        let status = Arc::clone(&handle.status);
        let announced = status.claim_for_teardown();
        drop(handle);
        let events = self.events.clone();
        let cross_crate_publisher = self.cross_crate_publisher.clone();
        let timeout = self.provider_teardown_timeout();
        let attachment_id = id.clone();
        self.ai_teardown_tasks.spawn(async move {
            Self::complete_ai_teardown(
                &events,
                cross_crate_publisher.as_deref(),
                attachment_id,
                stop,
                status,
                permit,
                timeout,
                announced,
            )
            .await;
        });
        true
    }

    /// Tear down every AI attachment on `conn` through the bounded provider
    /// teardown.
    fn remove_ai_owners_for_connection(&self, conn: &ConnectionId) {
        let ai_ids: Vec<_> = self
            .ai_attachments
            .iter()
            .filter(|entry| &entry.value().connection_id == conn)
            .map(|entry| entry.key().clone())
            .collect();
        for attachment_id in ai_ids {
            self.remove_ai_owner(&attachment_id);
        }
    }

    /// Number of live AI attachments.
    #[must_use]
    pub fn ai_attachment_count(&self) -> usize {
        self.ai_attachments.len()
    }

    /// Number of AI-attachment teardowns still running (closing provider
    /// streams).
    #[must_use]
    pub fn ai_teardown_count(&self) -> usize {
        self.ai_teardown_tasks.task_count()
    }

    /// Number of live transcriptions.
    #[must_use]
    pub fn transcription_count(&self) -> usize {
        self.transcriptions.len()
    }

    /// Number of transcription teardowns still running.
    #[must_use]
    pub fn transcription_teardown_count(&self) -> usize {
        self.transcription_teardown_tasks.task_count()
    }

    /// How long a drain waits for provider teardowns: the teardown bound plus
    /// a margin for the terminal events that follow it.
    fn provider_drain_deadline(&self) -> tokio::time::Instant {
        tokio::time::Instant::now() + self.provider_teardown_timeout() + Duration::from_millis(500)
    }

    /// Stop admitting AI attachments, tear down every live one through the
    /// bounded provider teardown (cancel TTS, close ASR, release the AI quota
    /// slot, emit `AiTeardownFailed` when needed and then `AiDetached`), and
    /// join the teardowns, including ones already running, within the
    /// provider teardown timeout (see [`Self::set_provider_teardown_timeout`])
    /// plus a short margin.
    ///
    /// An `attach_ai` already past its admission check when this begins
    /// (awaiting its ASR provider, say) is waited for as well: it sees the
    /// drain and tears its attachment down before returning.
    ///
    /// Terminal: `attach_ai` is refused once this begins. Returns how many
    /// teardowns (and attaches in flight) were still running at the
    /// deadline; those keep running and are not aborted.
    pub async fn drain_ai_attachments(&self) -> usize {
        self.begin_ai_attachment_drain();
        self.ai_teardown_tasks
            .join_until(self.provider_drain_deadline())
            .await
    }

    /// Stop admitting transcriptions, stop every live one (closing its ASR
    /// stream under the bounded provider teardown) and join the teardowns
    /// within the provider teardown timeout plus a short margin.
    ///
    /// A `start_transcription` already in flight is waited for as well, as
    /// in [`Self::drain_ai_attachments`].
    ///
    /// Terminal: `start_transcription` is refused once this begins. Returns
    /// how many teardowns (and starts in flight) were still running at the
    /// deadline.
    pub async fn drain_transcriptions(&self) -> usize {
        self.begin_transcription_drain();
        self.transcription_teardown_tasks
            .join_until(self.provider_drain_deadline())
            .await
    }

    /// [`Self::drain_ai_attachments`] and [`Self::drain_transcriptions`]
    /// together. Both stop admission and start every teardown before either
    /// is awaited, so a caller that gives up early (a hung provider, a short
    /// budget) still leaves both refused and every teardown under way. The
    /// two joins then run concurrently. Returns the teardowns still running.
    pub async fn drain_ai_and_transcriptions(&self) -> usize {
        self.begin_ai_attachment_drain();
        self.begin_transcription_drain();
        let deadline = self.provider_drain_deadline();
        let (ai, transcriptions) = tokio::join!(
            self.ai_teardown_tasks.join_until(deadline),
            self.transcription_teardown_tasks.join_until(deadline),
        );
        ai + transcriptions
    }

    /// Refuse new AI attachments and start tearing down every live one.
    fn begin_ai_attachment_drain(&self) {
        self.ai_draining.store(true, Ordering::SeqCst);
        let ids: Vec<_> = self
            .ai_attachments
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        for attachment_id in ids {
            self.remove_ai_owner(&attachment_id);
        }
    }

    /// Refuse new transcriptions and start tearing down every live one.
    fn begin_transcription_drain(&self) {
        self.transcriptions_draining.store(true, Ordering::SeqCst);
        self.transcription_drain.cancel();
        let ids: Vec<_> = self
            .transcriptions
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        for transcription_id in ids {
            self.remove_transcription_owner(&transcription_id, TranscriptionEndReason::Drained);
        }
    }

    fn remove_listener_owner(&self, id: &crate::ids::ListenerId) -> bool {
        let removed = self.listener_tasks.remove(id).is_some();
        self.listener_channels.remove(id);
        if removed {
            self.emit(Event::ListenerDetached {
                listener_id: id.clone(),
                at: Utc::now(),
            });
        }
        removed
    }

    fn supervise_recording_routes(
        self: &Arc<Self>,
        recording_id: crate::ids::RecordingId,
        statuses: Vec<MediaGraphRouteStatus>,
    ) {
        for status in statuses {
            let weak = Arc::downgrade(self);
            let recording_id = recording_id.clone();
            tokio::spawn(async move {
                let _ = status.wait_terminal().await;
                if let Some(orchestrator) = weak.upgrade() {
                    if orchestrator
                        .retired_tap_routes
                        .remove(status.id())
                        .is_some()
                    {
                        return;
                    }
                    orchestrator.remove_recording_owner(&recording_id);
                }
            });
        }
    }

    fn supervise_transcription_routes(
        self: &Arc<Self>,
        transcription_id: crate::ids::TranscriptionId,
        legs: Vec<(Option<ConnectionId>, MediaGraphRouteStatus)>,
    ) {
        for (connection_id, status) in legs {
            let weak = Arc::downgrade(self);
            let transcription_id = transcription_id.clone();
            tokio::spawn(async move {
                let _ = status.wait_terminal().await;
                if let Some(orchestrator) = weak.upgrade() {
                    if orchestrator
                        .retired_tap_routes
                        .remove(status.id())
                        .is_some()
                    {
                        return;
                    }
                    // In a per-member Session transcription, one member's ended
                    // audio ends only that member's leg; the others keep running.
                    let per_member = orchestrator
                        .transcriptions
                        .get(&transcription_id)
                        .is_some_and(|entry| entry.session_id.is_some());
                    match connection_id {
                        Some(connection_id) if per_member => {
                            orchestrator
                                .retire_transcription_leg(&transcription_id, &connection_id);
                            // Retiring marks the route for this supervisor, which
                            // is already past its check.
                            orchestrator.retired_tap_routes.remove(status.id());
                        }
                        _ => {
                            orchestrator.remove_transcription_owner(
                                &transcription_id,
                                TranscriptionEndReason::AudioEnded,
                            );
                        }
                    }
                }
            });
        }
    }

    fn supervise_ai_routes(
        self: &Arc<Self>,
        attachment_id: crate::ids::AiAttachmentId,
        statuses: Vec<MediaGraphRouteStatus>,
    ) {
        for status in statuses {
            let weak = Arc::downgrade(self);
            let attachment_id = attachment_id.clone();
            tokio::spawn(async move {
                let reason = status.wait_terminal().await;
                if let Some(orchestrator) = weak.upgrade() {
                    orchestrator
                        .remove_ai_owner_with(&attachment_id, Self::ai_route_outcome(reason));
                }
            });
        }
    }

    /// End an AI attachment's Connection after its agent said goodbye
    /// ([`crate::harness::DialogAction::HangUp`]). On a tracked task, because
    /// ending the Connection tears the attachment down and waits for it; a
    /// drain of AI attachments waits for it too. It holds the orchestrator
    /// only while it runs, and for at most [`Config::session_end_timeout`].
    fn hang_up_after_goodbye(self: &Arc<Self>, connection_id: ConnectionId) {
        let orchestrator = Arc::downgrade(self);
        let limit = self.config.session_end_timeout;
        self.ai_teardown_tasks.spawn(async move {
            let Some(orchestrator) = orchestrator.upgrade() else {
                return;
            };
            let _ = tokio::time::timeout(
                limit,
                orchestrator.end_connection(connection_id, EndReason::Normal),
            )
            .await;
        });
    }

    /// The outcome of an AI attachment whose media route ended first.
    fn ai_route_outcome(reason: MediaGraphRouteTerminalReason) -> AiTerminalOutcome {
        match reason {
            MediaGraphRouteTerminalReason::SlowConsumerEvicted
            | MediaGraphRouteTerminalReason::GraphAborted => {
                AiTerminalOutcome::Failed(AiTerminalFailure::Media)
            }
            _ => AiTerminalOutcome::Ended,
        }
    }

    fn supervise_listener_route(
        self: &Arc<Self>,
        listener_id: crate::ids::ListenerId,
        status: MediaGraphRouteStatus,
    ) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let _ = status.wait_terminal().await;
            if let Some(orchestrator) = weak.upgrade() {
                if orchestrator
                    .retired_tap_routes
                    .remove(status.id())
                    .is_some()
                {
                    return;
                }
                orchestrator.remove_listener_owner(&listener_id);
            }
        });
    }

    fn cancel_connection_playbacks(&self, conn: &ConnectionId) {
        for route in self.playback_routes.iter() {
            if &route.value().0 == conn {
                route.value().1.cancel();
            }
        }
    }

    /// Remove observer attachments that name an abruptly-ended Connection.
    ///
    /// Session-scoped attachments may own routes for several Connections. If
    /// any source ends, the whole attachment is stopped: silently continuing a
    /// partial recording/transcription would produce an artifact whose shape
    /// no longer matches the caller's request.
    fn cleanup_media_attachments_for_connection(&self, conn: &ConnectionId) {
        self.cancel_connection_playbacks(conn);

        // A Session recording or transcription outlives any one member: it
        // retires the leaving Connection's leg and keeps running. One aimed
        // at this Connection stops.
        let recording_ids: Vec<_> = self
            .recordings
            .iter()
            .filter(|entry| entry.value().connection_ids.contains(conn))
            .map(|entry| (entry.key().clone(), entry.value().session_id.is_some()))
            .collect();
        for (recording_id, session_scoped) in recording_ids {
            if session_scoped {
                self.retire_recording_leg(&recording_id, conn);
            } else {
                self.remove_recording_owner(&recording_id);
            }
        }

        let transcription_ids: Vec<_> = self
            .transcriptions
            .iter()
            .filter(|entry| entry.value().connection_ids.contains(conn))
            .map(|entry| (entry.key().clone(), entry.value().session_id.is_some()))
            .collect();
        for (transcription_id, session_scoped) in transcription_ids {
            if session_scoped {
                self.retire_transcription_leg(&transcription_id, conn);
            } else {
                self.remove_transcription_owner(
                    &transcription_id,
                    TranscriptionEndReason::AudioEnded,
                );
            }
        }

        self.remove_ai_owners_for_connection(conn);

        let listener_ids: Vec<_> = self
            .listener_tasks
            .iter()
            .filter(|entry| entry.value().connection_ids.contains(conn))
            .map(|entry| entry.key().clone())
            .collect();
        for listener_id in listener_ids {
            // MediaTaskHandle::drop aborts the parent; its JoinSet aborts each
            // child, and each child's MediaTapRoute removes its graph sink.
            self.remove_listener_owner(&listener_id);
        }
    }

    fn begin_connection_teardown(
        &self,
        conn: &ConnectionId,
        termination: InboundAdmissionTermination,
    ) -> ForgottenConnection {
        let removed = {
            let _registry = self
                .connection_registry_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Retire the intrinsic fence before releasing any ownership.
            // Compatibility mode retains an external-ID tombstone instead.
            if let Some(state) = self.connection_lifecycles.get(conn) {
                if self.bounded_connection_lifecycles_enabled() {
                    state.key().retire_lifecycle();
                }
                let mut state = state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let lifecycle_generation = state.generation;
                state.revoke_outbound_peer_dependency();
                state.active = false;
                state.retired = true;
                if let Some(entry) = self.connections.get(conn) {
                    Self::complete_inbound_admission_terminal(
                        &entry,
                        lifecycle_generation,
                        termination,
                    );
                }
                state.generation = state.generation.saturating_add(1);
            } else if self.bounded_connection_lifecycles_enabled() {
                // Covers terminal-before-originate-return without a map tombstone.
                conn.retire_lifecycle();
            } else if self.connection_lifecycles.len()
                < self.connection_id_budget.load(Ordering::Relaxed)
            {
                // Unknown terminal events are retained as tombstones too.
                // This closes the originate-return race for legacy adapters:
                // a handle whose terminal arrived first cannot subsequently
                // claim and resurrect the same ID.
                self.connection_lifecycles.insert(
                    conn.clone(),
                    Arc::new(Mutex::new(ConnectionLifecycleState {
                        generation: 1,
                        active: false,
                        retired: true,
                        admission_outcomes_notified: HashSet::new(),
                        operational_connected_emitted: false,
                        outbound_peer_dependency: None,
                    })),
                );
            } else {
                metrics::counter!("rvoip_core_connection_id_budget_exhausted_total").increment(1);
            }
            self.connections.remove(conn)
        };
        self.cancel_connection_playbacks(conn);
        if let Some(staged) = removed
            .as_ref()
            .and_then(|(_, entry)| entry.staged_inbound_data.as_ref())
        {
            staged.active.store(false, Ordering::Release);
        }
        let was_tracked = removed.is_some();
        let normalized_lifecycle_was_visible =
            removed.is_some_and(|(_, entry)| entry.normalized_lifecycle_was_visible);
        self.drop_connection_subscriptions(conn);
        ForgottenConnection {
            was_tracked,
            normalized_lifecycle_was_visible,
        }
    }

    fn begin_claimed_inbound_teardown(
        &self,
        claimed: &ClaimedInboundRejection,
    ) -> Option<ForgottenConnection> {
        let removed = {
            let _registry = self
                .connection_registry_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let current = self.connection_lifecycles.get(&claimed.connection_id)?;
            if !Arc::ptr_eq(current.value(), &claimed.lifecycle.state) {
                return None;
            }
            let mut lifecycle = claimed
                .lifecycle
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !lifecycle.active
                || lifecycle.retired
                || lifecycle.generation != claimed.lifecycle.generation
            {
                return None;
            }
            let entry = self.connections.get(&claimed.connection_id)?;
            if entry.inbound_publication
                != InboundPublicationState::Rejecting(claimed.lifecycle.generation)
            {
                return None;
            }
            Self::complete_inbound_admission_terminal(
                &entry,
                claimed.lifecycle.generation,
                InboundAdmissionTermination::Failed,
            );
            drop(entry);
            let removed = self
                .connections
                .remove_if(&claimed.connection_id, |_, entry| {
                    entry.inbound_publication
                        == InboundPublicationState::Rejecting(claimed.lifecycle.generation)
                })?;
            if self.bounded_connection_lifecycles_enabled() {
                current.key().retire_lifecycle();
            }
            lifecycle.revoke_outbound_peer_dependency();
            lifecycle.active = false;
            lifecycle.retired = true;
            lifecycle.generation = lifecycle.generation.saturating_add(1);
            removed
        };
        self.cancel_connection_playbacks(&claimed.connection_id);
        debug_assert!(matches!(
            removed.1.inbound_publication,
            InboundPublicationState::Rejecting(_)
        ));
        if let Some(staged) = removed.1.staged_inbound_data.as_ref() {
            staged.active.store(false, Ordering::Release);
        }
        self.drop_connection_subscriptions(&claimed.connection_id);
        Some(ForgottenConnection {
            was_tracked: true,
            normalized_lifecycle_was_visible: claimed.normalized_lifecycle_was_visible,
        })
    }

    #[cfg(test)]
    async fn wait_at_teardown_progress_test_gate(&self, conn: &ConnectionId) {
        let gate = {
            let mut gate = self
                .teardown_progress_test_gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if gate.as_ref().is_some_and(|(id, _, _)| id == conn) {
                gate.take()
            } else {
                None
            }
        };
        if let Some((_, entered, release)) = gate {
            entered.notify_one();
            release.notified().await;
        }
    }

    async fn forget_inbound_connection(
        &self,
        conn: &ConnectionId,
        transport: Transport,
        termination: InboundAdmissionTermination,
    ) -> ForgottenConnection {
        let admission_notification =
            self.claim_current_inbound_admission_notification(conn, transport, false, true);
        let forgotten = self.begin_connection_teardown(conn, termination);
        if let Some(notification) = admission_notification {
            notification.deliver();
        }
        self.finish_connection_teardown(conn, forgotten).await
    }

    async fn finish_connection_teardown(
        &self,
        conn: &ConnectionId,
        forgotten: ForgottenConnection,
    ) -> ForgottenConnection {
        #[cfg(test)]
        self.wait_at_teardown_progress_test_gate(conn).await;
        // Tear down bridge routes before shutting down the source graph.
        if let Some(bridge_id) = self
            .cross_bridge_owners
            .get(conn)
            .map(|owner| owner.value().clone())
        {
            match self.remove_cross_bridge_internal(&bridge_id).await {
                Ok(true) => self.emit(Event::ConnectionsUnbridged {
                    bridge_id,
                    at: Utc::now(),
                }),
                Ok(false) => {}
                Err(error) => warn!(%error, "failed to converge bridge during disconnect"),
            }
        }
        self.cleanup_media_attachments_for_connection(conn);
        if let Some((_, graph)) = self.media_graphs.remove(conn) {
            match graph.shutdown_and_wait().await {
                Ok(MediaGraphSourceState::Shutdown | MediaGraphSourceState::Closed) => {}
                Ok(state @ (MediaGraphSourceState::Aborted | MediaGraphSourceState::Open)) => {
                    metrics::counter!(
                        "rvoip_core_media_graph_teardown_failures_total",
                        "reason" => "forced_abort"
                    )
                    .increment(1);
                    warn!(
                        connection_id = %conn,
                        graph_id = %graph.id(),
                        ?state,
                        "media graph teardown converged through forced abort"
                    );
                }
                Err(error) => {
                    metrics::counter!(
                        "rvoip_core_media_graph_teardown_failures_total",
                        "reason" => error.diagnostic_class()
                    )
                    .increment(1);
                    warn!(
                        connection_id = %conn,
                        graph_id = %graph.id(),
                        %error,
                        "media graph teardown required forced convergence"
                    );
                }
            }
        }
        self.media_graph_inits.remove(conn);
        // P1.10 — if this Connection was bound to a Session, detach it
        // and auto-end the Session when it loses its last Connection.
        // Must run before subscription cleanup so the Session lookup
        // sees a stable connection set.
        self.detach_connection_from_session(conn);
        if self.bounded_connection_lifecycles_enabled() {
            let _registry = self
                .connection_registry_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(current) = self.connection_lifecycles.get(conn) {
                current.key().complete_lifecycle_cleanup();
            } else {
                conn.complete_lifecycle_cleanup();
            }
            self.reclaim_completed_connection_lifecycle_locked(conn);
        }
        forgotten
    }

    // --- Conversation / Session / Participant lifecycle (P1) -----------
    //
    // Implements the 7 lifecycle Commands (`OpenConversation`,
    // `CloseConversation`, `StartSession`, `EndSession`, `JoinSession`,
    // `LeaveSession`, `RouteInboundConnection::Accept`) per
    // INTERFACE_DESIGN.md §3 + PRD §10. Each method is `async` to match
    // the trait-friendly shape the GAP_PLAN promised, even though the
    // work today is purely synchronous lock acquisition + event emit.

    /// Open a new Conversation. Emits `Event::ConversationOpened`.
    /// Returns the freshly-allocated `ConversationId`.
    #[instrument(skip(self, metadata), fields(tenant = %tenant_id, conversation_id))]
    pub async fn open_conversation(
        &self,
        tenant_id: TenantId,
        policy: ConversationPolicy,
        metadata: HashMap<String, String>,
    ) -> Result<ConversationId> {
        self.open_conversation_with_id(ConversationId::new(), tenant_id, policy, metadata)
            .await
    }

    /// Open a Conversation with a caller-supplied id, or return that id when
    /// an Open Conversation already exists (idempotent `conversation.create`).
    pub async fn open_conversation_with_id(
        &self,
        id: ConversationId,
        tenant_id: TenantId,
        policy: ConversationPolicy,
        metadata: HashMap<String, String>,
    ) -> Result<ConversationId> {
        let registry = self.bounded_connection_lifecycles_enabled().then(|| {
            self.connection_registry_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner())
        });
        if let Some(existing) = self.conversations.get(&id).map(|e| Arc::clone(e.value())) {
            let conv = existing.read().expect("conversation lock poisoned");
            if conv.state == ConversationState::Open {
                return Ok(id);
            }
            return Err(RvoipError::InvalidState(
                "open_conversation: conversation is closed",
            ));
        }
        if self.bounded_connection_lifecycles_enabled()
            && self.conversations.len() >= self.connection_id_budget.load(Ordering::Relaxed)
        {
            return Err(RvoipError::AdmissionRejected(
                "retained conversation capacity exhausted",
            ));
        }
        if self.bounded_connection_lifecycles_enabled() && !id.claim_lifecycle() {
            return Err(RvoipError::AdmissionRejected(
                "conversation identity lacks fresh creation authority",
            ));
        }
        let now = Utc::now();
        let conv = Conversation {
            id: id.clone(),
            tenant_id,
            state: ConversationState::Open,
            policy,
            participants: Vec::new(),
            sessions: Vec::new(),
            messages: Vec::new(),
            opened_at: now,
            closed_at: None,
            last_activity_at: now,
            metadata,
        };
        // Queue the first snapshot before the Conversation becomes visible,
        // so no later change can be mirrored ahead of it.
        self.conversation_mirror.put(&conv);
        self.conversations
            .insert(id.clone(), Arc::new(RwLock::new(conv)));
        self.conversations_by_tenant
            .entry(tenant_id_for_index(&self.conversations, &id))
            .or_default()
            .insert(id.clone());
        // The registry lock only orders the capacity check, identity claim
        // and index commit. `emit` is non-blocking today (broadcast send plus
        // a bounded cross-crate queue drained on its own task), but publish
        // after releasing the std mutex anyway so a future synchronous hook
        // cannot self-deadlock by calling back into registry-locking APIs.
        drop(registry);
        self.emit(Event::ConversationOpened {
            conversation_id: id.clone(),
            at: now,
        });
        Ok(id)
    }

    /// Restore Conversations from a versioned store after a restart.
    ///
    /// Opt-in: nothing calls this for you. Call it at start-up, before
    /// traffic, with the store your application has been writing. Every
    /// stored Conversation whose id this Orchestrator does not already hold
    /// is restored as stored, state included. Each Session the record lists
    /// as live is restored in the `Failed` state, with
    /// [`RECOVERED_SESSION_FAILURE_DETAIL`](crate::store::RECOVERED_SESSION_FAILURE_DETAIL)
    /// as its end reason, and an `Event::SessionFailed` is emitted for it:
    /// its media and Connections died with the old process and are never
    /// revived. A restored Conversation's `sessions` list can also name
    /// Sessions that had already ended; those are not restored. Restored
    /// Conversations emit no `ConversationOpened`. With
    /// [`Config::conversation_store_mirroring`](crate::Config::conversation_store_mirroring)
    /// on, each restored Conversation is written to the mirror store.
    ///
    /// # Errors
    ///
    /// Returns the store's error when it cannot list its records, and
    /// `InvalidState` in bounded lifecycle mode, where identities need fresh
    /// creation authority that stored identities cannot carry.
    pub async fn recover_conversations(
        &self,
        store: &dyn crate::store::VersionedConversationStore,
    ) -> Result<crate::store::ConversationRecovery> {
        if self.bounded_connection_lifecycles_enabled() {
            return Err(RvoipError::InvalidState(
                "conversation recovery is not available with bounded lifecycles",
            ));
        }
        let records = store.list_records().await?;
        let mut recovery = crate::store::ConversationRecovery::default();
        let now = Utc::now();
        for record in records {
            let id = record.conversation.id.clone();
            let tenant_id = record.conversation.tenant_id.clone();
            match self.conversations.entry(id.clone()) {
                dashmap::mapref::entry::Entry::Occupied(_) => {
                    recovery.skipped.push(id);
                    continue;
                }
                dashmap::mapref::entry::Entry::Vacant(slot) => {
                    // As in `open_conversation_with_id`: queue the snapshot
                    // before the Conversation becomes visible, so no later
                    // change can be mirrored ahead of it.
                    self.conversation_mirror.put(&record.conversation);
                    slot.insert(Arc::new(RwLock::new(record.conversation)));
                }
            }
            self.conversations_by_tenant
                .entry(tenant_id)
                .or_default()
                .insert(id.clone());
            for recorded in record.live_sessions {
                if self.sessions.contains_key(&recorded.id) {
                    continue;
                }
                let session = Session {
                    id: recorded.id.clone(),
                    conversation_id: id.clone(),
                    state: SessionState::Failed,
                    medium: recorded.medium,
                    participants: HashSet::new(),
                    connections: HashMap::new(),
                    negotiated_capabilities: CapabilityIntersection::default(),
                    started_at: recorded.started_at,
                    ended_at: Some(now),
                    end_reason: Some(EndReason::Failed {
                        detail: crate::store::RECOVERED_SESSION_FAILURE_DETAIL.to_owned(),
                    }),
                    hung_up: HashSet::new(),
                };
                self.sessions
                    .insert(recorded.id.clone(), Arc::new(RwLock::new(session)));
                recovery.failed_sessions.push(recorded.id);
            }
            recovery.restored.push(id);
        }
        for session_id in &recovery.failed_sessions {
            self.emit(Event::SessionFailed {
                session_id: session_id.clone(),
                detail: crate::store::RECOVERED_SESSION_FAILURE_DETAIL.to_owned(),
                at: now,
            });
        }
        Ok(recovery)
    }

    /// Snapshot of live Conversation ids. Used by UCTP `conversation.list`.
    pub fn live_conversation_ids(&self) -> Vec<ConversationId> {
        self.conversations.iter().map(|e| e.key().clone()).collect()
    }

    /// Install or replace per-tenant quotas. Repeating a configured limit is
    /// idempotent even while permits are held. Increases apply to total
    /// capacity; decreases or removal require all affected permits to drain.
    /// Validation precedes every mutation, so a rejected update is atomic.
    pub fn set_tenant_quotas(
        &self,
        tenant: TenantId,
        quotas: crate::config::TenantQuotas,
    ) -> Result<()> {
        let _update = self
            .tenant_quota_update_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let previous = self
            .tenant_quotas
            .get(&tenant)
            .map(|q| *q)
            .unwrap_or_default();
        let changes = [
            (
                &self.recording_sems,
                previous.max_concurrent_recordings,
                quotas.max_concurrent_recordings,
            ),
            (
                &self.ai_sems,
                previous.max_concurrent_ai_sessions,
                quotas.max_concurrent_ai_sessions,
            ),
        ];
        for (semaphores, old, new) in changes {
            if new.is_some_and(|capacity| capacity > Semaphore::MAX_PERMITS) {
                return Err(RvoipError::InvalidState(
                    "tenant quota exceeds semaphore capacity",
                ));
            }
            if let Some(old) = old {
                if new.is_none_or(|new| new < old)
                    && semaphores
                        .get(&tenant)
                        .is_some_and(|sem| sem.available_permits() != old)
                {
                    return Err(RvoipError::InvalidState(
                        "tenant quota decrease or removal requires drained permits",
                    ));
                }
            }
        }
        for (semaphores, old, new) in changes {
            match new {
                None => {
                    semaphores.remove(&tenant);
                }
                Some(new) => {
                    if let Some(old) = old.filter(|old| new >= *old) {
                        if let Some(sem) = semaphores.get(&tenant) {
                            sem.add_permits(new - old);
                            continue;
                        }
                    }
                    semaphores.insert(tenant.clone(), Arc::new(Semaphore::new(new)));
                }
            }
        }
        self.tenant_quotas.insert(tenant, quotas);
        Ok(())
    }

    /// P6 — best-effort snapshot for the periodic capacity scheduler
    /// and on-demand inspection. P9 — also updates the global
    /// Prometheus gauges so a scraper sees current state without
    /// having to subscribe to the event bus.
    pub fn capacity_report(&self) -> Event {
        let active_connections = self.connections.len() as u64;
        let active_bridges = self.cross_bridges.len() as u64;
        let admission_in_use =
            (self.config.max_concurrent_setups - self.admission.available_permits()) as u64;
        let active_sessions = self.sessions.len() as u64;
        let active_conversations = self.conversations.len() as u64;
        let active_recordings = self.recordings.len() as u64;
        let active_ai = self.ai_attachments.len() as u64;

        metrics::gauge!("rvoip_active_connections").set(active_connections as f64);
        metrics::gauge!("rvoip_active_bridges").set(active_bridges as f64);
        metrics::gauge!("rvoip_admission_in_use").set(admission_in_use as f64);
        metrics::gauge!("rvoip_active_sessions").set(active_sessions as f64);
        metrics::gauge!("rvoip_active_conversations").set(active_conversations as f64);
        metrics::gauge!("rvoip_active_recordings").set(active_recordings as f64);
        metrics::gauge!("rvoip_active_ai_attachments").set(active_ai as f64);

        Event::CapacityReport {
            tenant_id: None,
            active_connections,
            active_bridges,
            admission_in_use,
            at: Utc::now(),
        }
    }

    /// Observe core ownership and concurrently query adapters under one
    /// overall deadline. No observation tasks are spawned. Pending adapter
    /// futures are dropped on timeout; failed hooks expose no error text.
    ///
    /// The budget applies to asynchronous adapter collection; the preceding
    /// synchronous core census scans bounded ownership registries. Timeout
    /// relies on adapters obeying the cooperative, cancellation-safe hook
    /// contract. Zero budget skips adapter hooks and marks them TimedOut.
    pub async fn resource_snapshot(
        &self,
        adapter_budget: std::time::Duration,
    ) -> Result<crate::resources::ResourceSnapshot> {
        use crate::resources::*;
        let mut core = CoreResourceCounts::default();
        for entry in self.conversations.iter() {
            let conversation = entry.value().read().unwrap_or_else(|p| p.into_inner());
            if conversation.state == ConversationState::Closed {
                core.conversations.retained_terminal += 1;
            } else {
                core.conversations.live += 1;
            }
        }
        for entry in self.sessions.iter() {
            let session = entry.value().read().unwrap_or_else(|p| p.into_inner());
            if matches!(session.state, SessionState::Ended | SessionState::Failed) {
                core.sessions.retained_terminal += 1;
            } else {
                core.sessions.live += 1;
            }
        }
        core.connection_routes = self.connections.len();
        for entry in self.connection_lifecycles.iter() {
            core.retained_connection_ids += 1;
            if entry
                .value()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .retired
            {
                core.retired_connection_ids += 1;
            }
        }
        core.adapter_cleanup_quarantines = self.adapter_cleanup_quarantines.len();
        core.media_graphs = self.media_graphs.len();
        core.cross_bridges = self.cross_bridges.len();
        core.recordings = self.recordings.len();
        core.ai_attachments = self.ai_attachments.len();
        core.direct_listeners = self.active_direct_listener_count();
        core.prepared_outbound_reservations = self
            .prepared_outbound_capacity_total
            .saturating_sub(self.prepared_outbound_capacity.available_permits());
        core.lifecycle_workers = self.connection_lifecycle_task_count();
        core.periodic_workers = self.periodic_task_count();

        type ObservationFuture =
            std::pin::Pin<Box<dyn Future<Output = AdapterResourceObservation> + Send>>;
        let mut pending: Vec<(
            Transport,
            Option<ObservationFuture>,
            Option<AdapterResourceObservation>,
        )> = self
            .adapters
            .iter()
            .map(|entry| {
                let transport = *entry.key();
                let adapter = Arc::clone(entry.value());
                let future: ObservationFuture = Box::pin(async move {
                    match adapter.resource_snapshot().await {
                        Ok(Some(counts)) => AdapterResourceObservation::Reported(counts),
                        Ok(None) => AdapterResourceObservation::Unsupported,
                        Err(_) => AdapterResourceObservation::Failed,
                    }
                });
                (transport, Some(future), None)
            })
            .collect();
        if !adapter_budget.is_zero() {
            let deadline = tokio::time::Instant::now()
                .checked_add(adapter_budget)
                .ok_or(RvoipError::InvalidState(
                    "resource snapshot deadline overflow",
                ))?;
            let collection = std::future::poll_fn(|cx| {
                let mut complete = true;
                for (_, future, result) in &mut pending {
                    if let Some(worker) = future {
                        if let std::task::Poll::Ready(observation) = worker.as_mut().poll(cx) {
                            *result = Some(observation);
                            *future = None;
                        } else {
                            complete = false;
                        }
                    }
                }
                if complete {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            });
            let _ = tokio::time::timeout_at(deadline, collection).await;
        }
        let adapters = pending
            .into_iter()
            .map(|(transport, _, observation)| {
                AdapterResourceSnapshot::new(
                    transport,
                    observation.unwrap_or(AdapterResourceObservation::TimedOut),
                )
            })
            .collect();
        Ok(ResourceSnapshot { core, adapters })
    }

    /// P9 — sample current `QualitySnapshot` for every active
    /// Connection at the configured cadence and emit
    /// `Event::MediaQuality`. Spawns one task that ticks `every`.
    pub fn spawn_media_quality_sampler(self: &Arc<Self>, every: std::time::Duration) {
        if let Err(error) = self.try_spawn_media_quality_sampler(every) {
            warn!(%error, "periodic worker was not started");
        }
    }

    /// Start this periodic worker once. Repeated requests while the worker is
    /// running retain the original cadence; if the previous worker exited
    /// (for example by panicking), a replacement starts with this request's
    /// cadence. Zero intervals and startup after shutdown return an error.
    pub fn try_spawn_media_quality_sampler(
        self: &Arc<Self>,
        every: std::time::Duration,
    ) -> Result<()> {
        if every.is_zero() {
            return Err(RvoipError::InvalidState(
                "periodic interval must be nonzero",
            ));
        }
        let owner = Arc::downgrade(self);
        self.start_periodic_task(PeriodicTaskKind::MediaQuality, async move {
            let mut tick = tokio::time::interval(every);
            tick.tick().await;
            loop {
                tick.tick().await;
                let Some(me) = owner.upgrade() else {
                    break;
                };
                // Snapshot connections.
                let conns: Vec<(ConnectionId, Transport)> = me
                    .connections
                    .iter()
                    .map(|e| (e.key().clone(), e.value().transport))
                    .collect();
                for (cid, transport) in conns {
                    let Some(streams) = me.connection_media_streams(&cid, transport).await else {
                        continue;
                    };
                    let Some(totaled) = measured_connection_quality(&streams) else {
                        continue;
                    };
                    me.emit(Event::MediaQuality {
                        connection_id: cid,
                        snapshot: totaled,
                        at: Utc::now(),
                    });
                }
            }
        })
    }

    /// Current media quality of one Connection, pulled on demand.
    ///
    /// This is the same per-Connection reading the periodic sampler
    /// ([`Self::spawn_media_quality_sampler`]) publishes as
    /// `Event::MediaQuality`: the average over the Connection's streams that
    /// have reported a measurement. `None` when the Connection is unknown,
    /// its adapter cannot list streams, or no stream has measured anything
    /// yet (an unmeasured stream would otherwise read as flawless).
    ///
    /// Each Connection is its own leg: a bridge that transcodes between two
    /// Connections does not merge their readings.
    pub async fn connection_quality(
        &self,
        connection_id: &ConnectionId,
    ) -> Option<crate::stream::QualitySnapshot> {
        let transport = self.connections.get(connection_id)?.transport;
        let streams = self
            .connection_media_streams(connection_id, transport)
            .await?;
        measured_connection_quality(&streams)
    }

    /// RTCP feedback (NACK, PLI, FIR) and SSRC identity of one Connection,
    /// merged over its streams.
    ///
    /// `None` when the Connection is unknown, its adapter cannot list
    /// streams, or none of its streams tracks feedback (see
    /// [`crate::stream::MediaStream::feedback_stats`]). The reading covers
    /// this leg only: across a transcoding or repacketizing bridge each
    /// Connection reports its own SSRCs and its own feedback, and an ingress
    /// leg's SSRCs never appear in the egress leg's reading.
    pub async fn connection_feedback_stats(
        &self,
        connection_id: &ConnectionId,
    ) -> Option<crate::stream::MediaFeedbackStats> {
        let transport = self.connections.get(connection_id)?.transport;
        let streams = self
            .connection_media_streams(connection_id, transport)
            .await?;
        let mut merged: Option<crate::stream::MediaFeedbackStats> = None;
        for stream in &streams {
            if let Some(stats) = stream.feedback_stats() {
                merged.get_or_insert_with(Default::default).merge(&stats);
            }
        }
        merged
    }

    /// The Connection's streams as its adapter lists them, or `None` when
    /// the adapter is not registered or the listing fails.
    async fn connection_media_streams(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
    ) -> Option<Vec<Arc<dyn crate::stream::MediaStream>>> {
        let adapter = self.adapter(transport).ok()?;
        adapter.streams(connection_id.clone()).await.ok()
    }

    /// P10 — drive idle-close of `Ephemeral` Conversations. Spawns
    /// one task that ticks `every` and closes (without `force`) any
    /// Conversation whose `last_activity_at` is older than its policy's
    /// `idle_close_secs` AND has no `Active` Sessions. Conversations that
    /// still hold any non-terminal Session are left open.
    ///
    /// Shutdown safety: periodic drain aborts this worker, but only at an
    /// `.await`. A non-forcing `close_conversation` never awaits (it does not
    /// end Sessions), so each close either completes atomically within one
    /// poll or is not started; drain cannot leave a Conversation half-closed.
    pub fn spawn_idle_closer(self: &Arc<Self>, every: std::time::Duration) {
        if let Err(error) = self.try_spawn_idle_closer(every) {
            warn!(%error, "periodic worker was not started");
        }
    }

    /// Start this periodic worker once. Repeated requests while the worker is
    /// running retain the original cadence; if the previous worker exited
    /// (for example by panicking), a replacement starts with this request's
    /// cadence. Zero intervals and startup after shutdown return an error.
    pub fn try_spawn_idle_closer(self: &Arc<Self>, every: std::time::Duration) -> Result<()> {
        if every.is_zero() {
            return Err(RvoipError::InvalidState(
                "periodic interval must be nonzero",
            ));
        }
        let owner = Arc::downgrade(self);
        self.start_periodic_task(PeriodicTaskKind::IdleCloser, async move {
            let mut tick = tokio::time::interval(every);
            tick.tick().await;
            loop {
                tick.tick().await;
                let Some(me) = owner.upgrade() else {
                    break;
                };
                let now = Utc::now();
                let mut to_close: Vec<ConversationId> = Vec::new();
                for entry in me.conversations.iter() {
                    let c = entry.value().read().expect("conv lock poisoned");
                    let ConversationPolicy::Ephemeral { idle_close_secs } = c.policy else {
                        continue;
                    };
                    if c.state != ConversationState::Open {
                        continue;
                    }
                    let idle = (now - c.last_activity_at).num_seconds().max(0) as u64;
                    if idle < idle_close_secs {
                        continue;
                    }
                    // Skip if any Session is Active.
                    let any_active = c.sessions.iter().any(|sid| {
                        me.sessions
                            .get(sid)
                            .map(|s| {
                                s.value().read().expect("sess lock poisoned").state
                                    == SessionState::Active
                            })
                            .unwrap_or(false)
                    });
                    if any_active {
                        continue;
                    }
                    to_close.push(entry.key().clone());
                }
                for cid in to_close {
                    // `force = false` keeps this close free of await points,
                    // which is what makes aborting the worker during drain
                    // safe. Do not switch to a forcing close here without
                    // moving it off the abortable periodic worker.
                    let _ = me.close_conversation(cid, false).await;
                }
            }
        })
    }

    /// P6 — start the periodic capacity-report emitter using the
    /// cadence in `Config::capacity_report_interval`. Returns
    /// immediately. The task is supervised, holds only a weak owner between
    /// ticks, and is cancelled by periodic drain or Orchestrator drop.
    pub fn spawn_capacity_scheduler(self: &Arc<Self>) {
        if let Err(error) = self.try_spawn_capacity_scheduler() {
            warn!(%error, "periodic worker was not started");
        }
    }

    /// Start this periodic worker once. Repeated requests while the worker is
    /// running retain the original cadence; if the previous worker exited
    /// (for example by panicking), a replacement starts with this request's
    /// cadence. Zero intervals and startup after shutdown return an error.
    pub fn try_spawn_capacity_scheduler(self: &Arc<Self>) -> Result<()> {
        let Some(interval) = self.config.capacity_report_interval else {
            return Ok(());
        };
        if interval.is_zero() {
            return Err(RvoipError::InvalidState(
                "periodic interval must be nonzero",
            ));
        }
        let owner = Arc::downgrade(self);
        self.start_periodic_task(PeriodicTaskKind::Capacity, async move {
            let mut tick = tokio::time::interval(interval);
            // Skip the immediate tick — first emit happens after one
            // interval.
            tick.tick().await;
            loop {
                tick.tick().await;
                let Some(me) = owner.upgrade() else {
                    break;
                };
                me.emit(me.capacity_report());
            }
        })
    }

    fn tenant_of_conversation(&self, conv_id: &ConversationId) -> Option<TenantId> {
        self.conversations.get(conv_id).map(|e| {
            e.value()
                .read()
                .expect("conv lock poisoned")
                .tenant_id
                .clone()
        })
    }

    fn session_admission_counter(&self, tenant: &TenantId) -> Arc<AtomicUsize> {
        Arc::clone(
            self.session_admissions
                .entry(tenant.clone())
                .or_insert_with(|| Arc::new(AtomicUsize::new(0)))
                .value(),
        )
    }

    /// Reserve a Session slot for the Conversation's tenant. The check and
    /// the increment are one atomic step, so concurrent starts can never
    /// exceed `max_concurrent_sessions`. The reservation covers every
    /// nonterminal Session state (`Initiating`, `Active`, `Ending`) and is
    /// released when the Session ends or is removed.
    fn reserve_session_admission(&self, conv_id: &ConversationId) -> Result<SessionReservation> {
        let tenant = self
            .tenant_of_conversation(conv_id)
            .ok_or_else(|| RvoipError::ConversationNotFound(conv_id.clone()))?;
        let max = self
            .tenant_quotas
            .get(&tenant)
            .and_then(|q| q.value().max_concurrent_sessions);
        let in_use = self.session_admission_counter(&tenant);
        in_use
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| match max {
                Some(max) if current >= max => None,
                _ => Some(current + 1),
            })
            .map_err(|_| {
                RvoipError::AdmissionRejected("tenant max_concurrent_sessions exceeded")
            })?;
        Ok(SessionReservation { in_use })
    }

    /// Return a Session's admission reservation. Idempotent.
    fn release_session_admission(&self, session_id: &SessionId) {
        self.session_reservations.remove(session_id);
    }

    /// Session admission for a tenant: the configured
    /// `max_concurrent_sessions`, how many Sessions hold a reservation now
    /// (every `Initiating`, `Active` or `Ending` Session started under the
    /// tenant), and how many more can start.
    pub fn tenant_session_usage(&self, tenant: &TenantId) -> crate::config::TenantSessionUsage {
        let configured = self
            .tenant_quotas
            .get(tenant)
            .and_then(|q| q.value().max_concurrent_sessions);
        let in_use = self
            .session_admissions
            .get(tenant)
            .map(|counter| counter.value().load(Ordering::Acquire))
            .unwrap_or(0);
        crate::config::TenantSessionUsage {
            configured,
            in_use,
            available: configured.map(|max| max.saturating_sub(in_use)),
        }
    }

    /// Recording capacity for a tenant: the configured
    /// `max_concurrent_recordings`, how many recordings hold a slot now, and
    /// how many more can start. Without a limit, `in_use` counts the live
    /// recordings attributed to the tenant.
    pub fn tenant_recording_usage(&self, tenant: &TenantId) -> crate::config::QuotaUsage {
        self.quota_usage(
            tenant,
            &self.recording_sems,
            |quotas| quotas.max_concurrent_recordings,
            || {
                self.recordings
                    .iter()
                    .filter(|entry| {
                        entry
                            .value()
                            .connection_ids
                            .iter()
                            .any(|conn| self.tenant_of_connection(conn).as_ref() == Some(tenant))
                    })
                    .count()
            },
        )
    }

    /// AI capacity for a tenant: the configured `max_concurrent_ai_sessions`,
    /// how many AI attachments hold a slot now, and how many more can start.
    /// A slot stays in use until the attachment's provider teardown finishes.
    /// Without a limit, `in_use` counts the live AI attachments attributed to
    /// the tenant.
    pub fn tenant_ai_usage(&self, tenant: &TenantId) -> crate::config::QuotaUsage {
        self.quota_usage(
            tenant,
            &self.ai_sems,
            |quotas| quotas.max_concurrent_ai_sessions,
            || {
                self.ai_attachments
                    .iter()
                    .filter(|entry| {
                        self.tenant_of_connection(&entry.value().connection_id)
                            .as_ref()
                            == Some(tenant)
                    })
                    .count()
            },
        )
    }

    /// Every quota of a tenant: Sessions, recordings and AI attachments.
    pub fn tenant_quota_usage(&self, tenant: &TenantId) -> crate::config::TenantQuotaUsage {
        crate::config::TenantQuotaUsage {
            sessions: self.tenant_session_usage(tenant),
            recordings: self.tenant_recording_usage(tenant),
            ai_sessions: self.tenant_ai_usage(tenant),
        }
    }

    fn quota_usage(
        &self,
        tenant: &TenantId,
        semaphores: &DashMap<TenantId, Arc<Semaphore>>,
        limit: impl Fn(&crate::config::TenantQuotas) -> Option<usize>,
        count_unlimited: impl FnOnce() -> usize,
    ) -> crate::config::QuotaUsage {
        let limited = {
            // Read the limit and its permits together, so a concurrent resize
            // cannot pair one limit with the other's permits.
            let _update = self
                .tenant_quota_update_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.tenant_quotas
                .get(tenant)
                .and_then(|quotas| limit(quotas.value()))
                .map(|configured| {
                    let available = semaphores
                        .get(tenant)
                        .map(|sem| sem.available_permits())
                        .unwrap_or(configured);
                    (configured, available)
                })
        };
        match limited {
            Some((configured, available)) => crate::config::QuotaUsage {
                configured: Some(configured),
                in_use: configured.saturating_sub(available),
                available: Some(available.min(configured)),
            },
            None => crate::config::QuotaUsage {
                configured: None,
                in_use: count_unlimited(),
                available: None,
            },
        }
    }

    /// The tenant of the Conversation a Connection's Session belongs to.
    fn tenant_of_connection(&self, connection_id: &ConnectionId) -> Option<TenantId> {
        let session_id = self.session_of(connection_id)?;
        let conversation_id = self
            .sessions
            .get(&session_id)?
            .value()
            .read()
            .expect("sess lock poisoned")
            .conversation_id
            .clone();
        let tenant_id = self
            .conversations
            .get(&conversation_id)?
            .value()
            .read()
            .expect("conv lock poisoned")
            .tenant_id
            .clone();
        Some(tenant_id)
    }

    /// Close a Conversation. `force=false` rejects with `InvalidState`
    /// when any Session under the Conversation is still active;
    /// `force=true` first ends those Sessions, all at once and each as
    /// [`Self::end_session`] does it, so their calls are hung up within
    /// [`Config::session_end_timeout`]. It then transitions the Conversation
    /// to Closed and emits `Event::ConversationClosed`. Closing an already-Closed
    /// Conversation is a no-op (idempotent).
    #[instrument(skip(self), fields(conversation_id = %id, force))]
    pub async fn close_conversation(&self, id: ConversationId, force: bool) -> Result<()> {
        let conv_arc = self
            .conversations
            .get(&id)
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| RvoipError::ConversationNotFound(id.clone()))?;

        let active_sessions: Vec<SessionId> = {
            let conv = conv_arc.read().expect("conversation lock poisoned");
            if conv.state == ConversationState::Closed {
                return Ok(());
            }
            conv.sessions
                .iter()
                .filter(|sid| {
                    self.sessions
                        .get(sid)
                        .map(|s| {
                            let st = s.value().read().expect("session lock poisoned").state;
                            !matches!(st, SessionState::Ended | SessionState::Failed)
                        })
                        .unwrap_or(false)
                })
                .cloned()
                .collect()
        };

        if !active_sessions.is_empty() && !force {
            return Err(RvoipError::InvalidState(
                "close_conversation: active sessions exist; pass force=true to end them",
            ));
        }

        if force {
            let mut ending: Vec<_> = active_sessions
                .into_iter()
                .map(|sid| Box::pin(self.end_session(sid, EndReason::Normal)))
                .collect();
            std::future::poll_fn(|cx| {
                ending.retain_mut(|end| end.as_mut().poll(cx).is_pending());
                if ending.is_empty() {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            })
            .await;
        }

        let now = Utc::now();
        {
            let mut conv = conv_arc.write().expect("conversation lock poisoned");
            conv.state = ConversationState::Closed;
            conv.closed_at = Some(now);
            conv.last_activity_at = now;
            self.conversation_mirror.put(&conv);
        }
        self.emit(Event::ConversationClosed {
            conversation_id: id,
            at: now,
        });
        Ok(())
    }

    /// Explicitly release completed history after its owner has archived the
    /// required call evidence. Closed objects cannot be reopened after release.
    /// Refuses live sessions, attached connections, outstanding vCon builders,
    /// or an in-flight conversation owner. No age rule can evict a live call.
    ///
    /// **Applications in bounded mode must call this after teardown.** A
    /// closed conversation and its ended sessions keep counting against the
    /// retained conversation/session budget set by
    /// [`Self::configure_bounded_connection_lifecycles`] until they are
    /// released here; nothing releases them automatically. Once the budget is
    /// full, `open_conversation*` and `start_session` reject new work with
    /// `AdmissionRejected`. `close_conversation` and the periodic idle closer
    /// (`spawn_idle_closer`) only close; they never release.
    ///
    /// Returns `Ok(true)` when the conversation was released, `Ok(false)` when
    /// it is unknown (for example already released), and an error outside
    /// bounded mode or while the history is still open, owned, or live.
    pub fn release_closed_conversation(&self, id: &ConversationId) -> Result<bool> {
        if !self.bounded_connection_lifecycles_enabled() {
            return Err(RvoipError::InvalidState(
                "closed history release requires bounded lifecycle authority",
            ));
        }
        // Bounded creation and removal share this lock, including tenant
        // index commits, so empty index rows can be removed without losing a
        // simultaneous new conversation's membership.
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let removed = self.conversations.remove_if(id, |_, arc| {
            if Arc::strong_count(arc) != 1 {
                return false;
            }
            let Ok(conv) = arc.try_read() else {
                return false;
            };
            let releasable = conv.state == ConversationState::Closed
                && conv.sessions.iter().all(|sid| {
                    #[cfg(feature = "vcon")]
                    if self.session_vcons.contains_key(sid) {
                        return false;
                    }
                    self.sessions.get(sid).is_none_or(|session| {
                        let Ok(session) = session.try_read() else {
                            return false;
                        };
                        matches!(session.state, SessionState::Ended | SessionState::Failed)
                            && session
                                .connections
                                .keys()
                                .all(|id| !self.connections.contains_key(id))
                    })
                });
            if releasable {
                conv.id.retire_lifecycle();
            }
            releasable
        });
        let Some((_, arc)) = removed else {
            if self.conversations.contains_key(id) {
                return Err(RvoipError::InvalidState(
                    "conversation history is still owned or live",
                ));
            }
            return Ok(false);
        };
        self.conversation_mirror.delete(id);
        let conv = arc.read().expect("conversation lock poisoned");
        for sid in &conv.sessions {
            self.drop_session_subscriptions(sid);
            self.session_quality.remove(sid);
            self.sessions.remove(sid);
            self.release_session_admission(sid);
            if let Some((_, recordings)) = self.session_recordings.remove(sid) {
                for (recording_id, _) in recordings {
                    self.recording_spans.remove(&recording_id);
                }
            }
            self.session_transcriptions.remove(sid);
        }
        if let Some(index) = self.conversations_by_tenant.get(&conv.tenant_id) {
            index.remove(id);
        }
        self.conversations_by_tenant
            .remove_if(&conv.tenant_id, |_, index| index.is_empty());
        metrics::counter!("rvoip_core_closed_conversations_released_total").increment(1);
        Ok(true)
    }

    /// Re-open a Closed Conversation so an application's identity match can continue
    /// the same `cid` inside the reopen window. No-op if already Open.
    pub async fn reopen_conversation(&self, id: ConversationId) -> Result<()> {
        let conv_arc = self
            .conversations
            .get(&id)
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| RvoipError::ConversationNotFound(id.clone()))?;
        let now = Utc::now();
        {
            let mut conv = conv_arc.write().expect("conversation lock poisoned");
            if conv.state == ConversationState::Open {
                return Ok(());
            }
            conv.state = ConversationState::Open;
            conv.closed_at = None;
            conv.last_activity_at = now;
            self.conversation_mirror.put(&conv);
        }
        self.emit(Event::ConversationOpened {
            conversation_id: id,
            at: now,
        });
        Ok(())
    }

    /// Start a new Session within an Open Conversation. Emits
    /// `Event::SessionStarted`. `invitees` populates the
    /// `Session::participants` set immediately; matching `Participant`
    /// entries are added to the Conversation when each invitee actually
    /// joins via `join_session` (so identity_ref / kind / role land
    /// from a real join, not from the invite).
    #[instrument(skip(self, invitees), fields(conversation_id = %conversation_id, medium = ?medium, session_id))]
    pub async fn start_session(
        &self,
        conversation_id: ConversationId,
        medium: SessionMedium,
        invitees: Vec<ParticipantId>,
    ) -> Result<SessionId> {
        if self.sessions_draining.load(Ordering::SeqCst) {
            return Err(RvoipError::InvalidState("sessions are draining"));
        }
        let registry = self.bounded_connection_lifecycles_enabled().then(|| {
            self.connection_registry_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner())
        });
        if self.bounded_connection_lifecycles_enabled()
            && self.sessions.len() >= self.connection_id_budget.load(Ordering::Relaxed)
        {
            return Err(RvoipError::AdmissionRejected(
                "retained session capacity exhausted",
            ));
        }
        let conv_arc = self
            .conversations
            .get(&conversation_id)
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| RvoipError::ConversationNotFound(conversation_id.clone()))?;

        {
            let conv = conv_arc.read().expect("conversation lock poisoned");
            if conv.state != ConversationState::Open {
                return Err(RvoipError::InvalidState(
                    "start_session: conversation is not Open",
                ));
            }
        }
        // P6 — quota admission. The reservation is owned by the Session from
        // here on; nothing below can fail before it is stored.
        let reservation = self.reserve_session_admission(&conversation_id)?;

        let sid = SessionId::new();
        let now = Utc::now();
        #[cfg(feature = "vcon")]
        let vcon_invitees = invitees.clone();
        let session = Session {
            id: sid.clone(),
            conversation_id: conversation_id.clone(),
            state: SessionState::Initiating,
            medium,
            participants: invitees.into_iter().collect(),
            connections: HashMap::new(),
            negotiated_capabilities: CapabilityIntersection::default(),
            started_at: now,
            ended_at: None,
            end_reason: None,
            hung_up: HashSet::new(),
        };
        self.sessions
            .insert(sid.clone(), Arc::new(RwLock::new(session)));
        self.session_reservations.insert(sid.clone(), reservation);
        // P3 — every Session gets a vCon builder bound to it on start
        // when canonical vCon support is enabled.
        #[cfg(feature = "vcon")]
        if self.config.capture_session_vcon {
            let builder = Arc::new(crate::vcon::DefaultVconBuilder::new());
            for participant_id in vcon_invitees {
                builder.add_party(crate::vcon::VconParty {
                    participant_id,
                    display_name: None,
                    did: None,
                    stir: None,
                    validation: crate::identity::IdentityAssurance::Anonymous,
                });
            }
            self.session_vcons.insert(sid.clone(), builder);
        }

        {
            let mut conv = conv_arc.write().expect("conversation lock poisoned");
            conv.sessions.push(sid.clone());
            conv.last_activity_at = now;
            self.conversation_mirror.put(&conv);
        }

        // Publish outside the registry lock, as in open_conversation_with_id.
        drop(registry);
        self.emit(Event::SessionStarted {
            session_id: sid.clone(),
            conversation_id,
            at: now,
        });
        // A drain sets its flag before it scans Sessions, and this Session
        // was inserted before this read; the map's shard lock orders the
        // two, so either the drain ends this Session or it is ended here.
        if self.sessions_draining.load(Ordering::SeqCst) {
            let _ = self.end_session_inner(sid, EndReason::Normal);
            return Err(RvoipError::InvalidState("sessions are draining"));
        }
        Ok(sid)
    }

    /// End a Session and hang up its calls.
    ///
    /// The order is:
    /// 1. The Session moves to [`SessionState::Ending`]. From here on it
    ///    admits no new Connection or Participant (inbound accept, outbound
    ///    originate and `join_session` are refused).
    /// 2. Every member Connection is ended through its adapter, all at once:
    ///    a SIP call gets its BYE (or CANCEL, while it still rings), a WebRTC
    ///    peer is closed, an in-process AI agent ends and its running tools
    ///    are cancelled. Each may take up to [`Config::session_end_timeout`]
    ///    (5 s by default). One that has already gone away, or that
    ///    [`Self::end_connection`] already ended, counts as
    ///    [`ConnectionShutdownOutcome::Ended`](crate::session::ConnectionShutdownOutcome::Ended)
    ///    and is not asked again.
    /// 3. The Session is finalized, whatever the outcomes were: subscriptions
    ///    and the Connection bindings are dropped, AI attachments are torn
    ///    down, the vCon is written and its recordings linked, and
    ///    `Event::SessionEnded` is emitted.
    ///
    /// Each Connection still reports its own `ConnectionEnded` (or
    /// `ConnectionFailed`) once; whether that comes before or after
    /// `SessionEnded` is not guaranteed. A Connection that did not answer in
    /// time stays registered until its adapter gives it up.
    /// [`Session::hung_up`] lists the Connections this end hung up.
    ///
    /// Ending an already ended Session does nothing and returns a report with
    /// `finalized == false`. When another caller is already ending it, this
    /// call waits for that one, for at most its own time limit, and then
    /// finalizes the Session itself if it has to; the first caller's reason
    /// is kept. So once any call returns, the Session has ended. Dropping
    /// this future finalizes the Session at once; the hang-ups it started
    /// carry on, within the same time limit, until
    /// [`Self::drain_connection_lifecycle_tasks`]. An agent or tool may
    /// therefore end its own Session.
    ///
    /// Only this Session's own Connections are hung up. A call in another
    /// Session that was bridged to one of them stays up, unbridged. A
    /// recording of the whole Session keeps running, without its legs, until
    /// [`Self::stop_recording`] or a drain. A transfer still in progress is
    /// not waited for.
    ///
    /// Use [`Self::end_session_bounded`] to choose the time limit, or
    /// [`Self::end_session_keep_connections`] to leave the calls up.
    #[instrument(skip(self), fields(session_id = %session_id, reason = ?reason))]
    pub async fn end_session(
        &self,
        session_id: SessionId,
        reason: EndReason,
    ) -> Result<crate::session::SessionShutdownReport> {
        self.end_session_within(session_id, reason, self.config.session_end_timeout)
            .await
    }

    /// [`Self::end_session`] with an explicit time limit per Connection
    /// instead of [`Config::session_end_timeout`].
    #[instrument(skip(self), fields(session_id = %session_id, reason = ?reason))]
    pub async fn end_session_bounded(
        &self,
        session_id: SessionId,
        reason: EndReason,
        per_connection_timeout: Duration,
    ) -> Result<crate::session::SessionShutdownReport> {
        self.end_session_within(session_id, reason, per_connection_timeout)
            .await
    }

    /// End a Session but leave its Connections up.
    ///
    /// The Session is finalized at once, as in step 3 of
    /// [`Self::end_session`]. Its Connections lose their Session and any
    /// attached AI, and stay connected: they can join another Session
    /// ([`Self::route_inbound_connection`]) or be ended with
    /// [`Self::end_connection`]. Ending an already ended Session is a no-op.
    /// When another caller is already hanging up this Session's calls, this
    /// only finalizes the Session; it does not save the calls.
    #[instrument(skip(self), fields(session_id = %session_id, reason = ?reason))]
    pub async fn end_session_keep_connections(
        &self,
        session_id: SessionId,
        reason: EndReason,
    ) -> Result<()> {
        self.end_session_inner(session_id, reason).map(|_| ())
    }

    async fn end_session_within(
        &self,
        session_id: SessionId,
        reason: EndReason,
        limit: Duration,
    ) -> Result<crate::session::SessionShutdownReport> {
        use crate::session::{ConnectionShutdownOutcome, SessionShutdownReport};

        let sess_arc = self
            .sessions
            .get(&session_id)
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| RvoipError::SessionNotFound(session_id.clone()))?;
        let members = {
            let mut sess = sess_arc.write().expect("session lock poisoned");
            match sess.state {
                SessionState::Ended | SessionState::Failed => {
                    return Ok(SessionShutdownReport {
                        session_id,
                        connections: Vec::new(),
                        finalized: false,
                    });
                }
                SessionState::Ending => None,
                SessionState::Initiating | SessionState::Active => {
                    // Binding commits check the state under this lock, so no
                    // Connection joins after this snapshot.
                    sess.state = SessionState::Ending;
                    sess.end_reason = Some(reason.clone());
                    Some(sess.connections.keys().cloned().collect::<Vec<_>>())
                }
            }
        };
        let Some(members) = members else {
            let finalized = self
                .finish_ending_session(&sess_arc, session_id.clone(), reason, limit)
                .await?;
            return Ok(SessionShutdownReport {
                session_id,
                connections: Vec::new(),
                finalized,
            });
        };
        // Finalizes the Session if this future is dropped while the
        // Connections are ending, so it never stays `Ending`.
        let mut abandoned = FinalizeOnDrop {
            core: self,
            session_id: Some(session_id.clone()),
            reason: reason.clone(),
        };

        // Who is still up, and what the application already asked of them.
        // Read outside the Session lock: binding takes the two the other way
        // round.
        let members: Vec<_> = members
            .into_iter()
            .map(|id| {
                let request = self.connections.get(&id).map(|entry| entry.end_request);
                (id, request)
            })
            .collect();
        let hung_up: HashSet<ConnectionId> = members
            .iter()
            .filter(|(_, request)| {
                request.is_some_and(|request| request != ConnectionEndRequest::Accepted)
            })
            .map(|(id, _)| id.clone())
            .collect();
        if !hung_up.is_empty() {
            sess_arc.write().expect("session lock poisoned").hung_up = hung_up;
        }

        let mut connections = Vec::with_capacity(members.len());
        let mut ending = Vec::with_capacity(members.len());
        // Only used when the supervisor is full or draining.
        let mut unsupervised = tokio::task::JoinSet::new();
        for (connection_id, request) in members {
            // Gone already, or its `end_connection` succeeded.
            if matches!(request, None | Some(ConnectionEndRequest::Accepted)) {
                connections.push((connection_id, ConnectionShutdownOutcome::Ended));
                continue;
            }
            let adapter = match self.adapter_for_cleanup(&connection_id) {
                Ok(adapter) => adapter,
                Err(RvoipError::ConnectionNotFound(_)) => {
                    connections.push((connection_id, ConnectionShutdownOutcome::Ended));
                    continue;
                }
                Err(error) => {
                    connections.push((
                        connection_id,
                        ConnectionShutdownOutcome::Failed {
                            error: error.to_string(),
                        },
                    ));
                    continue;
                }
            };
            let (done, outcome) = oneshot::channel();
            let hang_up = {
                let connection_id = connection_id.clone();
                let reason = reason.clone();
                async move {
                    let outcome =
                        match tokio::time::timeout(limit, adapter.end(connection_id, reason)).await
                        {
                            Ok(Ok(())) | Ok(Err(RvoipError::ConnectionNotFound(_))) => {
                                ConnectionShutdownOutcome::Ended
                            }
                            Ok(Err(error)) => ConnectionShutdownOutcome::Failed {
                                error: error.to_string(),
                            },
                            Err(_) => ConnectionShutdownOutcome::TimedOut,
                        };
                    let _ = done.send(outcome);
                }
            };
            if let Err(hang_up) = self.session_hangup_tasks.try_spawn(hang_up) {
                unsupervised.spawn(hang_up);
            }
            if request == Some(ConnectionEndRequest::Abandoned) {
                // The application already waited for this one and gave up.
                // Ask again, but do not make it wait twice.
                connections.push((connection_id, ConnectionShutdownOutcome::TimedOut));
            } else {
                ending.push((connection_id, outcome));
            }
        }
        for (connection_id, outcome) in ending {
            // The sender only goes away unanswered when shutdown stops the
            // hang-up, or the adapter panics.
            let outcome = outcome
                .await
                .unwrap_or_else(|_| ConnectionShutdownOutcome::Failed {
                    error: "the hang-up was stopped before it finished".into(),
                });
            connections.push((connection_id, outcome));
        }
        for (connection_id, outcome) in &connections {
            if *outcome != ConnectionShutdownOutcome::Ended {
                warn!(
                    connection_id = %connection_id,
                    ?outcome,
                    "connection did not end cleanly while its session was ended"
                );
            }
        }

        abandoned.session_id = None;
        let finalized = self.end_session_inner(session_id.clone(), reason)?;
        Ok(SessionShutdownReport {
            session_id,
            connections,
            finalized,
        })
    }

    /// Wait up to `limit` for another caller to finish ending this Session,
    /// then finalize it here if that did not happen. Returns whether this
    /// call finalized it.
    async fn finish_ending_session(
        &self,
        session: &RwLock<Session>,
        session_id: SessionId,
        reason: EndReason,
        limit: Duration,
    ) -> Result<bool> {
        let finished = async {
            loop {
                let ended = self.session_ended.notified();
                tokio::pin!(ended);
                // Register before looking, so the wake-up cannot be missed.
                ended.as_mut().enable();
                let state = session.read().expect("session lock poisoned").state;
                if matches!(state, SessionState::Ended | SessionState::Failed) {
                    return;
                }
                ended.await;
            }
        };
        let _ = tokio::time::timeout(limit, finished).await;
        self.end_session_inner(session_id, reason)
    }

    /// Drain every Session for process shutdown, within one budget.
    ///
    /// In order:
    /// 1. New Sessions are refused (terminal: `start_session` fails from
    ///    here on).
    /// 2. Every live Session is ended through [`Self::end_session_bounded`],
    ///    all at once, so each transport Connection is asked to end. A
    ///    Session whose shutdown does not finish in the budget, or that
    ///    another caller was already ending, is finalized directly and
    ///    listed in [`SessionDrainReport::sessions_forced`](crate::session::SessionDrainReport::sessions_forced).
    ///    Hang-ups still running for a Session that already ended get the
    ///    same share of the budget to finish.
    /// 3. Remaining recordings are stopped, then transcriptions and AI
    ///    attachments are drained together
    ///    ([`Self::drain_ai_and_transcriptions`]; terminal for both).
    /// 4. Every tenant that still holds a quota slot is reported with its
    ///    [`Self::tenant_quota_usage`].
    ///
    /// Connection lifecycle tasks are not drained here; call
    /// [`Self::drain_connection_lifecycle_tasks`] afterwards (as
    /// `RvoipApp::drain_for_shutdown` does).
    pub async fn drain_sessions(
        self: &Arc<Self>,
        budget: Duration,
    ) -> crate::session::SessionDrainReport {
        let deadline = tokio::time::Instant::now() + budget;
        self.sessions_draining.store(true, Ordering::SeqCst);

        // 2. End every live Session, all at once. Leave a quarter of the
        // budget for finalizing stragglers and the provider drains.
        let per_connection_timeout = budget.saturating_mul(3) / 4;
        let hang_up_deadline = tokio::time::Instant::now() + per_connection_timeout;
        let live: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|entry| {
                matches!(
                    entry.value().read().expect("session lock poisoned").state,
                    SessionState::Initiating | SessionState::Active
                )
            })
            .map(|entry| entry.key().clone())
            .collect();
        let mut ending = tokio::task::JoinSet::new();
        // Sessions whose bounded shutdown has not returned yet.
        let mut unfinished: HashSet<SessionId> = live.iter().cloned().collect();
        for session_id in live {
            let core = Arc::clone(self);
            ending.spawn(async move {
                let result = core
                    .end_session_bounded(
                        session_id.clone(),
                        EndReason::Normal,
                        per_connection_timeout,
                    )
                    .await;
                (session_id, result)
            });
        }
        let mut sessions = Vec::new();
        let _ = tokio::time::timeout_at(deadline, async {
            while let Some(joined) = ending.join_next().await {
                match joined {
                    Ok((session_id, result)) => {
                        unfinished.remove(&session_id);
                        match result {
                            Ok(report) if report.finalized => sessions.push(report),
                            Ok(_) => {}
                            Err(error) => {
                                warn!(%error, "bounded session shutdown refused during drain")
                            }
                        }
                    }
                    Err(error) => {
                        warn!(%error, "bounded session shutdown task failed during drain")
                    }
                }
            }
        })
        .await;
        // Aborting a shutdown finalizes its Session on drop; it is listed as
        // forced, since its Connections were not all seen to end.
        ending.abort_all();
        while ending.join_next().await.is_some() {}
        let mut sessions_forced: Vec<SessionId> = unfinished.into_iter().collect();
        sessions_forced.sort_by(|a, b| a.to_string().cmp(&b.to_string()));
        // Anything still live or Ending (an abandoned or concurrent
        // shutdown, or a Session that started while the drain began) is
        // finalized now so its quota slot returns.
        let stragglers: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|entry| {
                !matches!(
                    entry.value().read().expect("session lock poisoned").state,
                    SessionState::Ended | SessionState::Failed
                )
            })
            .map(|entry| entry.key().clone())
            .collect();
        for session_id in stragglers {
            if matches!(
                self.end_session_inner(session_id.clone(), EndReason::Normal),
                Ok(true)
            ) && !sessions_forced.contains(&session_id)
            {
                sessions_forced.push(session_id);
            }
        }

        // Hang-ups whose caller stopped waiting (or whose Session was just
        // finalized above) still get their share of the budget.
        self.session_hangup_tasks
            .settle_until(hang_up_deadline)
            .await;

        // 3. Recordings, then transcriptions and AI.
        let recording_ids: Vec<_> = self
            .recordings
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        let mut stopping = tokio::task::JoinSet::new();
        for recording_id in recording_ids {
            let core = Arc::clone(self);
            stopping.spawn(async move { core.stop_recording(recording_id).await.is_ok() });
        }
        let mut recordings_stopped = 0;
        let _ = tokio::time::timeout_at(deadline, async {
            while let Some(joined) = stopping.join_next().await {
                if matches!(joined, Ok(true)) {
                    recordings_stopped += 1;
                }
            }
        })
        .await;
        stopping.abort_all();
        while stopping.join_next().await.is_some() {}
        let recordings_remaining = self.recordings.len();

        // Both drains stop admission and start every teardown before the
        // first await, so running out of budget here leaves neither open.
        let ai_teardowns_remaining =
            match tokio::time::timeout_at(deadline, self.drain_ai_and_transcriptions()).await {
                Ok(remaining) => remaining,
                Err(_) => self.ai_teardown_count() + self.transcription_teardown_count(),
            };

        // 4. Per-tenant leftovers.
        let mut tenants: HashSet<TenantId> = self
            .tenant_quotas
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        tenants.extend(
            self.conversations_by_tenant
                .iter()
                .map(|entry| entry.key().clone()),
        );
        let mut tenants_in_use: Vec<_> = tenants
            .into_iter()
            .filter_map(|tenant| {
                let usage = self.tenant_quota_usage(&tenant);
                (usage.sessions.in_use > 0
                    || usage.recordings.in_use > 0
                    || usage.ai_sessions.in_use > 0)
                    .then_some((tenant, usage))
            })
            .collect();
        tenants_in_use.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));

        crate::session::SessionDrainReport {
            sessions,
            sessions_forced,
            recordings_stopped,
            recordings_remaining,
            ai_teardowns_remaining,
            tenants_in_use,
        }
    }

    /// Finalize a Session without touching its Connections. Returns `true`
    /// when this call finalized it, `false` when it had already ended. A
    /// reason recorded when the end began is kept.
    fn end_session_inner(&self, session_id: SessionId, reason: EndReason) -> Result<bool> {
        let sess_arc = self
            .sessions
            .get(&session_id)
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| RvoipError::SessionNotFound(session_id.clone()))?;

        let now = Utc::now();
        let (conv_id, members) = {
            let mut sess = sess_arc.write().expect("session lock poisoned");
            if matches!(sess.state, SessionState::Ended | SessionState::Failed) {
                return Ok(false);
            }
            sess.state = SessionState::Ended;
            sess.ended_at = Some(now);
            sess.end_reason.get_or_insert(reason);
            self.release_session_admission(&session_id);
            // Binding commits insert the membership and the reverse index
            // together under this session lock and refuse an Ended session,
            // so this snapshot covers every binding this session owns.
            (
                sess.conversation_id.clone(),
                sess.connections.keys().cloned().collect::<Vec<_>>(),
            )
        };

        // Multi-party cleanup + reverse-index cleanup. Remove only this
        // session's own bindings: ending one call must not scan, and
        // write-lock, every other live call's reverse-index entry.
        self.drop_session_subscriptions(&session_id);
        for connection_id in members {
            // A concurrent detach and rebind may already have given the
            // connection another owner; never remove that binding.
            let unbound = self
                .sessions_by_connection
                .remove_if(&connection_id, |_, owner| owner == &session_id)
                .is_some();
            // AI providers attached to this Session's Connections end with
            // the Session: cancel TTS and close ASR under the bounded
            // provider teardown, reporting `AiTeardownFailed`/`AiDetached`.
            // A Connection that already moved to another Session keeps its
            // attachments.
            if unbound {
                self.remove_ai_owners_for_connection(&connection_id);
            }
        }

        self.finalize_ended_session(session_id, conv_id, now);
        self.session_ended.notify_waiters();
        Ok(true)
    }

    /// Shared tail of every Session end, explicit or automatic: link the
    /// Session's recordings to its finalized vCon (emitting `VconReady` and
    /// one `RecordingVconLinked` per recording), clear the per-Session vCon
    /// and recording rows, touch the Conversation, snapshot quality and emit
    /// `SessionEnded`. The caller has already moved the Session to `Ended`
    /// under its lock, so this runs exactly once per Session.
    fn finalize_ended_session(
        &self,
        session_id: SessionId,
        conv_id: ConversationId,
        now: chrono::DateTime<Utc>,
    ) {
        // An explicit end during a grace window closes the window; its timer
        // then finds nothing to do.
        if self.session_grace_period().is_some() {
            self.close_session_grace(&session_id);
        }
        // Recordings started under this Session; linked to its vCon below.
        let session_recordings = self
            .session_recordings
            .remove(&session_id)
            .map(|(_, recordings)| recordings)
            .unwrap_or_default();
        let recording_spans = session_recordings
            .iter()
            .map(|(recording_id, _)| {
                self.recording_spans
                    .remove(recording_id)
                    .map(|(_, spans)| spans)
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();
        #[cfg(not(feature = "vcon"))]
        drop((session_recordings, recording_spans));

        // P3 — finalize the Session's vCon: convert into the canonical
        // model, validate, serialize, persist, then emit VconReady.
        // Every stage is best-effort and never blocks SessionEnded.
        #[cfg(feature = "vcon")]
        {
            let tenant_id = self.conversations.get(&conv_id).map(|e| {
                e.value()
                    .read()
                    .expect("conv lock poisoned")
                    .tenant_id
                    .clone()
            });
            if let (Some((_, builder)), Some(tenant_id)) =
                (self.session_vcons.remove(&session_id), tenant_id)
            {
                let snap = builder.snapshot();
                let vcon_uuid = snap.uuid;
                match crate::vcon::encode_snapshot(&snap) {
                    Ok(bytes) => {
                        let store = Arc::clone(&self.config.vcon_store);
                        let sid_clone = session_id.clone();
                        let conv_id_clone = conv_id.clone();
                        let events_tx = self.events.clone();
                        let cross_crate_publisher = self.cross_crate_publisher.clone();
                        tokio::spawn(async move {
                            match store
                                .put(&tenant_id, &conv_id_clone, &sid_clone, bytes)
                                .await
                            {
                                Ok(handle) => {
                                    let ev = Event::VconReady {
                                        session_id: sid_clone.clone(),
                                        handle: handle.clone(),
                                        uuid: vcon_uuid,
                                        at: Utc::now(),
                                    };
                                    let _ = Self::emit_to_channels(
                                        &events_tx,
                                        cross_crate_publisher.as_deref(),
                                        ev,
                                    );
                                    for ((recording_id, connection_ids), spans) in
                                        session_recordings.into_iter().zip(recording_spans)
                                    {
                                        let _ = Self::emit_to_channels(
                                            &events_tx,
                                            cross_crate_publisher.as_deref(),
                                            Event::RecordingVconLinked {
                                                recording_id: recording_id.clone(),
                                                session_id: sid_clone.clone(),
                                                connection_ids,
                                                handle: handle.clone(),
                                                uuid: vcon_uuid,
                                                at: Utc::now(),
                                            },
                                        );
                                        for span in spans {
                                            let _ = Self::emit_to_channels(
                                                &events_tx,
                                                cross_crate_publisher.as_deref(),
                                                Event::RecordingParticipantProvenance {
                                                    recording_id: recording_id.clone(),
                                                    session_id: sid_clone.clone(),
                                                    handle: handle.clone(),
                                                    participant_id: span.participant_id,
                                                    connection_id: span.connection_id,
                                                    started_at: span.started_at,
                                                    ended_at: span.ended_at,
                                                    at: Utc::now(),
                                                },
                                            );
                                        }
                                    }
                                }
                                Err(e) => {
                                    warn!(?e, "VconStore::put failed; VconReady not emitted");
                                    let _ = Self::emit_to_channels(
                                        &events_tx,
                                        cross_crate_publisher.as_deref(),
                                        Event::VconFailed {
                                            session_id: sid_clone,
                                            reason: VconFailure::StoreFailed,
                                            at: Utc::now(),
                                        },
                                    );
                                }
                            }
                        });
                    }
                    Err(_) => {
                        warn!(
                            "vCon conversion, validation, or serialization failed; VconReady not emitted"
                        );
                        self.emit(Event::VconFailed {
                            session_id: session_id.clone(),
                            reason: VconFailure::EncodeFailed,
                            at: Utc::now(),
                        });
                    }
                }
            }
        }

        if let Some(conv_arc) = self
            .conversations
            .get(&conv_id)
            .map(|e| Arc::clone(e.value()))
        {
            let mut conv = conv_arc.write().expect("conversation lock poisoned");
            conv.last_activity_at = now;
            self.conversation_mirror.put(&conv);
        }

        // P9 — snapshot the per-Session quality aggregator.
        let report = self
            .session_quality
            .remove(&session_id)
            .and_then(|(_, agg)| agg.finish());
        self.emit(Event::SessionEnded {
            report,
            session_id,
            at: now,
        });
    }

    /// The reference a recording in `session_id` carries to that Session's
    /// vCon. `None` without a Session or a vCon builder for it.
    fn session_vcon_ref(&self, session_id: Option<&SessionId>) -> Option<crate::vcon::VconRef> {
        #[cfg(feature = "vcon")]
        {
            let builder = self.session_vcons.get(session_id?)?;
            Some(crate::vcon::VconRef::Local {
                uuid: builder.uuid(),
            })
        }
        #[cfg(not(feature = "vcon"))]
        {
            let _ = session_id;
            None
        }
    }

    /// P3 — read access to a Session's vCon builder. Returns None if
    /// the Session is not active.
    pub fn session_vcon_handle(
        &self,
        session_id: &SessionId,
    ) -> Option<Arc<dyn crate::vcon::VconBuilderHandle>> {
        self.session_vcons
            .get(session_id)
            .map(|e| Arc::clone(e.value()) as Arc<dyn crate::vcon::VconBuilderHandle>)
    }

    /// Join a Participant to a Session. First join transitions the
    /// Session from `Initiating` to `Active`. Adds a matching
    /// `Participant` entry to the parent Conversation if one doesn't
    /// exist yet. Emits `Event::ParticipantJoined`. Rejects with
    /// `InvalidState` for Sessions in `Ending`, `Ended`, or `Failed`.
    pub async fn join_session(
        &self,
        session_id: SessionId,
        participant_id: ParticipantId,
        kind: ParticipantKind,
        role: ParticipantRole,
    ) -> Result<()> {
        self.join_session_now(session_id, participant_id, kind, role)
    }

    /// The body of [`Self::join_session`]. It never awaits, so callers that
    /// hold non-`Send` guards can join a Participant synchronously.
    fn join_session_now(
        &self,
        session_id: SessionId,
        participant_id: ParticipantId,
        kind: ParticipantKind,
        role: ParticipantRole,
    ) -> Result<()> {
        let sess_arc = self
            .sessions
            .get(&session_id)
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| RvoipError::SessionNotFound(session_id.clone()))?;

        let now = Utc::now();
        let conv_id = {
            let mut sess = sess_arc.write().expect("session lock poisoned");
            if matches!(
                sess.state,
                SessionState::Ending | SessionState::Ended | SessionState::Failed
            ) {
                return Err(RvoipError::InvalidState(
                    "join_session: session is ending or ended",
                ));
            }
            sess.participants.insert(participant_id.clone());
            if sess.state == SessionState::Initiating {
                sess.state = SessionState::Active;
            }
            sess.conversation_id.clone()
        };

        if let Some(conv_arc) = self
            .conversations
            .get(&conv_id)
            .map(|e| Arc::clone(e.value()))
        {
            let mut conv = conv_arc.write().expect("conversation lock poisoned");
            let exists = conv.participants.iter().any(|p| p.id == participant_id);
            if !exists {
                conv.participants.push(Participant {
                    id: participant_id.clone(),
                    conversation_id: conv_id.clone(),
                    identity_ref: None,
                    kind,
                    role,
                    display_name: None,
                    joined_at: now,
                    left_at: None,
                });
            }
            conv.last_activity_at = now;
            self.conversation_mirror.put(&conv);
        }

        // P3 — auto-collect the joining party into the Session's vCon.
        #[cfg(feature = "vcon")]
        if let Some(builder) = self
            .session_vcons
            .get(&session_id)
            .map(|e| Arc::clone(e.value()))
        {
            builder.add_party(crate::vcon::VconParty {
                participant_id: participant_id.clone(),
                display_name: None,
                did: None,
                stir: None,
                validation: crate::identity::IdentityAssurance::Anonymous,
            });
        }

        self.emit(Event::ParticipantJoined {
            session_id,
            participant_id,
            at: now,
        });
        Ok(())
    }

    /// Remove a Participant from a Session. Sets `left_at` on the
    /// matching Conversation-level `Participant` entry if present.
    /// Emits `Event::ParticipantLeft`. Idempotent — leaving a Session
    /// the Participant isn't in is a no-op (still emits the event so
    /// downstream consumers see the intent).
    pub async fn leave_session(
        &self,
        session_id: SessionId,
        participant_id: ParticipantId,
    ) -> Result<()> {
        self.leave_session_now(session_id, participant_id)
    }

    /// The body of [`Self::leave_session`]. It never awaits, so synchronous
    /// teardown paths can use it.
    fn leave_session_now(
        &self,
        session_id: SessionId,
        participant_id: ParticipantId,
    ) -> Result<()> {
        let sess_arc = self
            .sessions
            .get(&session_id)
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| RvoipError::SessionNotFound(session_id.clone()))?;

        let now = Utc::now();
        let conv_id = {
            let mut sess = sess_arc.write().expect("session lock poisoned");
            sess.participants.remove(&participant_id);
            sess.conversation_id.clone()
        };

        if let Some(conv_arc) = self
            .conversations
            .get(&conv_id)
            .map(|e| Arc::clone(e.value()))
        {
            let mut conv = conv_arc.write().expect("conversation lock poisoned");
            if let Some(p) = conv
                .participants
                .iter_mut()
                .find(|p| p.id == participant_id)
            {
                p.left_at = Some(now);
            }
            conv.last_activity_at = now;
            self.conversation_mirror.put(&conv);
        }

        self.emit(Event::ParticipantLeft {
            session_id,
            participant_id,
            at: now,
        });
        Ok(())
    }

    /// Change a Conversation Participant's voip-3 role. No-op (no event)
    /// when the requested role already matches. Does not move Connections
    /// or bridges.
    pub async fn set_participant_role(
        &self,
        participant_id: ParticipantId,
        role: ParticipantRole,
    ) -> Result<()> {
        let (conversation_id, conv_arc) =
            self.conversation_containing_participant(&participant_id)?;
        let now = Utc::now();
        let from = {
            let mut conv = conv_arc.write().expect("conversation lock poisoned");
            let participant = conv
                .participants
                .iter_mut()
                .find(|participant| participant.id == participant_id)
                .ok_or_else(|| RvoipError::ParticipantNotFound(participant_id.clone()))?;
            let from = participant.role.clone();
            if from == role {
                return Ok(());
            }
            participant.role = role.clone();
            conv.last_activity_at = now;
            self.conversation_mirror.put(&conv);
            from
        };
        self.emit(Event::ParticipantRoleChanged {
            conversation_id,
            session_id: self.unique_active_session_for_participant(&participant_id),
            participant_id,
            from,
            to: role,
            at: now,
        });
        Ok(())
    }

    /// Promote `to` to `Agent` in `session_id`. Every other `Agent` in that
    /// Session becomes `Observer`. Joins `to` if they are not already in
    /// the Session. Does not move Connections or bridges.
    pub async fn take_over(
        &self,
        session_id: SessionId,
        to: ParticipantId,
        to_kind: ParticipantKind,
    ) -> Result<()> {
        let (participants_in_session, conversation_id) =
            self.live_session_participants(&session_id)?;
        let agents = self.session_agents(&conversation_id, &participants_in_session);
        for agent_id in agents.into_iter().filter(|id| *id != to) {
            self.set_participant_role(agent_id, ParticipantRole::Observer)
                .await?;
        }
        if !participants_in_session.contains(&to) {
            self.join_session(session_id, to.clone(), to_kind, ParticipantRole::Agent)
                .await?;
        }
        self.set_participant_role(to, ParticipantRole::Agent).await
    }

    /// `from` must currently be `Agent` in `session_id`. Then the same
    /// demote/promote as [`Self::take_over`]: `from` (and any other Agents
    /// in the Session) become `Observer`, `to` becomes `Agent`.
    pub async fn hand_off(
        &self,
        session_id: SessionId,
        from: ParticipantId,
        to: ParticipantId,
        to_kind: ParticipantKind,
    ) -> Result<()> {
        let (participants_in_session, conversation_id) =
            self.live_session_participants(&session_id)?;
        if !participants_in_session.contains(&from) {
            return Err(RvoipError::InvalidState(
                "hand_off: from is not in the session",
            ));
        }
        let from_is_agent = self
            .conversations
            .get(&conversation_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::ConversationNotFound(conversation_id.clone()))?
            .read()
            .expect("conversation lock poisoned")
            .participants
            .iter()
            .find(|participant| participant.id == from)
            .map(|participant| participant.role == ParticipantRole::Agent)
            .ok_or_else(|| RvoipError::ParticipantNotFound(from.clone()))?;
        if !from_is_agent {
            return Err(RvoipError::InvalidState("hand_off: from is not an agent"));
        }
        self.take_over(session_id, to, to_kind).await
    }

    fn conversation_containing_participant(
        &self,
        participant_id: &ParticipantId,
    ) -> Result<(ConversationId, Arc<RwLock<Conversation>>)> {
        for entry in self.conversations.iter() {
            let conv = entry.value().read().expect("conversation lock poisoned");
            if conv
                .participants
                .iter()
                .any(|participant| participant.id == *participant_id)
            {
                return Ok((entry.key().clone(), Arc::clone(entry.value())));
            }
        }
        Err(RvoipError::ParticipantNotFound(participant_id.clone()))
    }

    fn unique_active_session_for_participant(
        &self,
        participant_id: &ParticipantId,
    ) -> Option<SessionId> {
        let mut found = None;
        for entry in self.sessions.iter() {
            let session = entry.value().read().expect("session lock poisoned");
            if session.state == SessionState::Active
                && session.participants.contains(participant_id)
            {
                if found.is_some() {
                    return None;
                }
                found = Some(entry.key().clone());
            }
        }
        found
    }

    fn live_session_participants(
        &self,
        session_id: &SessionId,
    ) -> Result<(HashSet<ParticipantId>, ConversationId)> {
        let session = self
            .sessions
            .get(session_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| RvoipError::SessionNotFound(session_id.clone()))?;
        let session = session.read().expect("session lock poisoned");
        if matches!(
            session.state,
            SessionState::Ending | SessionState::Ended | SessionState::Failed
        ) {
            return Err(RvoipError::InvalidState(
                "take_over: session is ending or ended",
            ));
        }
        Ok((
            session.participants.clone(),
            session.conversation_id.clone(),
        ))
    }

    fn session_agents(
        &self,
        conversation_id: &ConversationId,
        participants_in_session: &HashSet<ParticipantId>,
    ) -> Vec<ParticipantId> {
        let Some(conv_arc) = self
            .conversations
            .get(conversation_id)
            .map(|entry| Arc::clone(entry.value()))
        else {
            return Vec::new();
        };
        let conv = conv_arc.read().expect("conversation lock poisoned");
        conv.participants
            .iter()
            .filter(|participant| {
                participants_in_session.contains(&participant.id)
                    && participant.role == ParticipantRole::Agent
            })
            .map(|participant| participant.id.clone())
            .collect()
    }

    /// P1.12 — reverse lookup `ConnectionId → SessionId`. Populated by
    /// `route_inbound_connection` on `InboundAction::Accept`; cleared
    /// by `forget_connection`.
    pub fn session_of(&self, connection_id: &ConnectionId) -> Option<SessionId> {
        self.sessions_by_connection
            .get(connection_id)
            .map(|e| e.value().clone())
    }

    /// Read-only handle to a live Conversation. Holds the inner Arc
    /// across the borrow; the caller manages the `RwLock`. Returns
    /// `None` if the Conversation was never opened or has already been
    /// purged.
    pub fn conversation(&self, id: &ConversationId) -> Option<Arc<RwLock<Conversation>>> {
        self.conversations.get(id).map(|e| Arc::clone(e.value()))
    }

    /// The configured [`Config::conversation_store`](crate::Config::conversation_store).
    ///
    /// With [`Config::conversation_store_mirroring`](crate::Config::conversation_store_mirroring)
    /// enabled it holds a best-effort copy of the live Conversations; see
    /// [`crate::conversation_mirror`].
    pub fn conversation_store(&self) -> Arc<dyn crate::store::ConversationStore> {
        self.conversation_mirror.store()
    }

    /// Conversation store mirror writes that did not reach the store since
    /// this Orchestrator started: store errors plus writes dropped because
    /// the mirror queue was full or no runtime was available. Always zero
    /// while mirroring is disabled.
    pub fn conversation_store_failures(&self) -> u64 {
        self.conversation_mirror.failures()
    }

    /// Read-only handle to a live Session. See [`Self::conversation`]
    /// for the locking contract.
    pub fn session(&self, id: &SessionId) -> Option<Arc<RwLock<Session>>> {
        self.sessions.get(id).map(|e| Arc::clone(e.value()))
    }

    /// P1.10 — Connection has gone away (adapter `Ended` / `Failed`).
    /// If it was bound to a Session, remove it from
    /// `Session.connections`. When the removal drops the last
    /// Connection from an `Active` Session, auto-transition to `Ended`
    /// and emit `SessionEnded`. Inline (no spawn) — the work is all
    /// synchronous lock acquisition + event emission.
    fn detach_connection_from_session(&self, conn: &ConnectionId) {
        let Some((_, sid)) = self.sessions_by_connection.remove(conn) else {
            return;
        };
        let Some(sess_arc) = self.sessions.get(&sid).map(|e| Arc::clone(e.value())) else {
            return;
        };
        let now = Utc::now();
        let grace = self.session_grace_period();
        let (auto_end, grace_generation, conv_id) = {
            let mut sess = sess_arc.write().expect("session lock poisoned");
            sess.connections.remove(conn);
            // Transition under the same lock that removed the last member, so
            // a concurrent `end_session` sees `Ended` and the Session is
            // finalized exactly once.
            let emptied = sess.state == SessionState::Active && sess.connections.is_empty();
            let mut grace_generation = None;
            if emptied {
                if grace.is_some() {
                    // Keep the Session open for a rejoin; a later bind or
                    // the expiry timer settles it under this same lock.
                    let generation = self
                        .session_grace_generation
                        .fetch_add(1, Ordering::Relaxed);
                    if let Some(previous) = self
                        .session_grace
                        .insert(sid.clone(), GraceWindow::new(generation))
                    {
                        previous.close();
                    }
                    grace_generation = Some(generation);
                } else {
                    sess.state = SessionState::Ended;
                    sess.ended_at = Some(now);
                    sess.end_reason = Some(EndReason::Normal);
                    self.release_session_admission(&sid);
                }
            }
            (
                emptied && grace_generation.is_none(),
                grace_generation,
                sess.conversation_id.clone(),
            )
        };
        if let (Some(generation), Some(grace)) = (grace_generation, grace) {
            self.start_session_grace(sid, generation, grace, now);
            return;
        }
        if !auto_end {
            return;
        }
        self.drop_session_subscriptions(&sid);
        // The automatic end finalizes exactly like `end_session`: the vCon
        // is written, recordings are linked to it, and per-Session rows are
        // cleared.
        self.finalize_ended_session(sid, conv_id, now);
    }

    /// `Config::session_grace_period`, or `None` when grace windows are off.
    /// With it off, no call touches the grace bookkeeping.
    fn session_grace_period(&self) -> Option<Duration> {
        self.config
            .session_grace_period
            .filter(|grace| !grace.is_zero())
    }

    /// When a grace window opened at `now` closes. Saturates at the latest
    /// representable time, so a huge period never overflows.
    fn grace_expiry(now: chrono::DateTime<Utc>, grace: Duration) -> chrono::DateTime<Utc> {
        chrono::Duration::from_std(grace)
            .ok()
            .and_then(|grace| now.checked_add_signed(grace))
            .unwrap_or(chrono::DateTime::<Utc>::MAX_UTC)
    }

    /// Announce a Session's grace window and arm its expiry.
    fn start_session_grace(
        &self,
        session_id: SessionId,
        generation: u64,
        grace: Duration,
        now: chrono::DateTime<Utc>,
    ) {
        let expires_at = Self::grace_expiry(now, grace);
        self.emit(Event::SessionGraceStarted {
            session_id: session_id.clone(),
            expires_at,
            at: now,
        });
        let Some(owner) = self.self_weak.get().cloned() else {
            return;
        };
        let timer = tokio::spawn({
            let session_id = session_id.clone();
            async move {
                tokio::time::sleep(grace).await;
                // The Orchestrator may be gone; then there is nothing to end.
                if let Some(core) = owner.upgrade() {
                    core.expire_session_grace(session_id, generation);
                }
            }
        })
        .abort_handle();
        // The window may already be closed (a rejoin or an end raced this);
        // then nothing will abort the timer later, so abort it now.
        match self.session_grace.get_mut(&session_id) {
            Some(mut window) if window.generation == generation => window.timer = Some(timer),
            _ => timer.abort(),
        }
    }

    /// End a Session whose grace window `generation` passed with no
    /// Connection rejoining. A rejoin, an explicit end or a newer window
    /// makes this a no-op.
    fn expire_session_grace(&self, session_id: SessionId, generation: u64) {
        let Some(sess_arc) = self
            .sessions
            .get(&session_id)
            .map(|e| Arc::clone(e.value()))
        else {
            self.close_session_grace(&session_id);
            return;
        };
        let now = Utc::now();
        let conv_id = {
            let mut sess = sess_arc.write().expect("session lock poisoned");
            if self
                .session_grace
                .remove_if(&session_id, |_, window| window.generation == generation)
                .is_none()
            {
                return;
            }
            if !(sess.state == SessionState::Active && sess.connections.is_empty()) {
                return;
            }
            sess.state = SessionState::Ended;
            sess.ended_at = Some(now);
            sess.end_reason = Some(EndReason::Normal);
            self.release_session_admission(&session_id);
            sess.conversation_id.clone()
        };
        self.emit(Event::SessionGraceExpired {
            session_id: session_id.clone(),
            at: now,
        });
        self.drop_session_subscriptions(&session_id);
        self.finalize_ended_session(session_id, conv_id, now);
    }

    /// Whether `session_id` is waiting out its grace window with no
    /// Connection (see `Config::session_grace_period`).
    pub fn session_in_grace(&self, session_id: &SessionId) -> bool {
        self.session_grace.contains_key(session_id)
    }

    // --- Multi-party subscription routing (v0.x MP1) -------------------
    //
    // Wire layer (`stream.subscribe` / `stream.unsubscribe` from the UCTP
    // coordinator) lands in MP2; media-path fanout that consults
    // `subscribers_for` lands in MP3. The methods below are the stable
    // surface those two PRs target.

    /// Add a subscription: `subscriber` will receive media datagrams
    /// from `publisher`'s `strm_id` Stream within `sid`. Idempotent.
    ///
    /// v0.x scope: stores the routing row only. The wire-side handler
    /// translating `stream.subscribe` envelopes into one or more
    /// `add_subscription` calls lands in MP2; the media-path fanout
    /// that drives this lookup lands in MP3.
    pub fn add_subscription(
        &self,
        sid: SessionId,
        subscriber: ConnectionId,
        publisher: ConnectionId,
        strm_id: StreamId,
    ) {
        let table = self.subscriptions.for_session(&sid);
        table.add(publisher, strm_id, subscriber);
    }

    /// Atomically admit a validated batch of direct subscriber routes against
    /// the Orchestrator-wide worker limit.
    pub fn try_add_direct_subscriptions(
        &self,
        sid: &SessionId,
        subscriber: &ConnectionId,
        routes: &[(ConnectionId, StreamId)],
    ) -> std::result::Result<(), crate::subscriptions::DirectSubscriptionAdmissionError> {
        self.subscriptions.try_add_direct(sid, subscriber, routes)
    }

    /// Number of distinct direct subscriber Connections currently holding a
    /// worker permit across every UCTP ingress substrate.
    pub fn active_direct_listener_count(&self) -> usize {
        self.subscriptions.active_direct_listener_count()
    }

    /// Configured process-wide ceiling for direct fanout listeners.
    pub fn direct_listener_limit(&self) -> usize {
        self.subscriptions.direct_listener_limit()
    }

    /// Remove one exact publisher Stream route and release direct-listener
    /// permits whose final route depended on it.
    pub fn drop_publisher_stream_subscriptions(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        stream: &StreamId,
    ) {
        match self.stream_layers.end_layer(sid, publisher, stream) {
            crate::subscriptions::LayerEnd::NotLayer => {
                self.subscriptions
                    .drop_publisher_stream(sid, publisher, stream);
                self.subscriber_streams
                    .retain(|session, _, route_publisher, route_stream| {
                        session != sid || route_publisher != publisher || route_stream != stream
                    });
            }
            // Other layers of the source go on: the ended layer's viewers
            // keep their subscriptions and their subscriber-side stream,
            // which is keyed by the source.
            crate::subscriptions::LayerEnd::SourceContinues => {}
            crate::subscriptions::LayerEnd::SourceEnded(emptied) => {
                self.retire_layered_source(sid, publisher, &emptied, None);
            }
        }
    }

    /// Tear down a layered source with no layers left: the subscriptions of
    /// its ended layers, and the subscriber-side streams keyed by the
    /// source. `keep` names a Stream that goes on as an ordinary Stream;
    /// its subscriptions and streams stay.
    fn retire_layered_source(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        emptied: &crate::subscriptions::EmptiedSource,
        keep: Option<&StreamId>,
    ) {
        for stream in &emptied.retired {
            if Some(stream) != keep {
                self.subscriptions
                    .drop_publisher_stream(sid, publisher, stream);
            }
        }
        self.subscriber_streams
            .retain(|session, _, route_publisher, route_stream| {
                session != sid
                    || route_publisher != publisher
                    || Some(route_stream) == keep
                    || (route_stream != &emptied.source && !emptied.retired.contains(route_stream))
            });
    }

    /// Whether `connection` is a Connection this orchestrator tracks.
    fn connection_is_live(&self, connection: &ConnectionId) -> bool {
        self.connections.contains_key(connection)
    }

    /// Remove a single subscription. Idempotent — removing a
    /// subscription that doesn't exist is a no-op (returns `false`).
    pub fn remove_subscription(
        &self,
        sid: &SessionId,
        subscriber: &ConnectionId,
        publisher: &ConnectionId,
        strm_id: &StreamId,
    ) -> bool {
        let removed = self
            .subscriptions
            .remove_direct(sid, subscriber, publisher, strm_id);
        // Release the subscriber-side stream this route used. A layered
        // source shares one stream across its layers, keyed by the source,
        // so it goes only once the subscriber follows none of them.
        match self.stream_layers.source_of_member(sid, publisher, strm_id) {
            None => {
                self.subscriber_streams
                    .remove(sid, subscriber, publisher, strm_id);
            }
            Some((source, members)) => {
                let still_follows = members.iter().any(|member| {
                    self.subscribers_for(sid, publisher, member)
                        .contains(subscriber)
                });
                if !still_follows {
                    self.subscriber_streams
                        .remove(sid, subscriber, publisher, &source);
                }
            }
        }
        removed
    }

    /// Snapshot the set of Connections subscribed to `(publisher,
    /// strm_id)` within `sid`. The media-path fanout (MP3) iterates
    /// the returned vec without holding any subscription-table lock.
    pub fn subscribers_for(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        strm_id: &StreamId,
    ) -> Vec<ConnectionId> {
        self.subscriptions
            .subscriber_snapshot(sid, publisher, strm_id)
            .map(|snapshot| snapshot.to_vec())
            .unwrap_or_default()
    }

    /// Drop every subscription, publisher row, and subscriber-side media
    /// stream that names `conn`. This narrower synchronous cleanup hook is
    /// used by authenticated transport coordinators during abrupt teardown,
    /// before their asynchronous terminal adapter event is delivered.
    pub fn drop_connection_subscriptions(&self, conn: &ConnectionId) {
        // Publisher authority is retired first. Subscription admission holds
        // that registry's mutation lock through route insertion, so teardown
        // either prevents the insert or follows it and removes the route.
        if let Some(registry) = self.publisher_registry.get() {
            registry.drop_publisher(conn);
        }
        self.subscriptions.drop_connection(conn);
        self.stream_layers.drop_connection(conn);
        self.subscriber_streams.drop_connection(conn);
    }

    /// Drop the entire subscription table for a Session. Called on
    /// `session.ended`. Idempotent.
    pub fn drop_session_subscriptions(&self, sid: &SessionId) {
        // Same mirror as `forget_connection`: clear publisher rows for
        // this Session so a `from_participant` subscribe issued after a
        // late peer joins on a recycled SessionId can't resolve to a
        // dead row from the previous tenant.
        if let Some(reg) = self.publisher_registry.get() {
            reg.drop_session(sid);
        }
        self.subscriptions.drop_session(sid);
        self.stream_layers.drop_session(sid);
        // MP3c: drop all per-subscription MediaStreams owned by this
        // Session.
        self.subscriber_streams.retain(|s, _, _, _| s != sid);
    }

    /// Fan a publisher's `MediaFrame` out to every subscriber of
    /// `(sid, publisher, strm_id)`. v0.x MP3a primitive — adapter
    /// datagram-receive loops call this after unpacking a publisher's
    /// datagram (MP3b wires the publisher-side trigger).
    ///
    /// Per-subscriber stream resolution (plan §12 MP3c / G4):
    /// 1. Try the cached subscriber-side MediaStream for
    ///    `(sid, subscriber, publisher, strm_id)`. Reuses prior
    ///    allocation so each publisher's frames keep landing on the
    ///    same `stream_local_id`.
    /// 2. If absent, ask the subscriber's adapter to allocate a fresh
    ///    one via [`crate::adapter::ConnectionAdapter::allocate_subscriber_stream`].
    ///    The adapter picks the next free `stream_local_id`, registers
    ///    the MediaStream for inbound routing, and emits a
    ///    `stream.opened` envelope so the peer learns the new id.
    /// 3. If the adapter doesn't support allocation (returns
    ///    `NotImplemented` — e.g. SIP, WebRTC, or any adapter that
    ///    doesn't own the multi-party wire surface), fall back to the
    ///    legacy "first matching MediaStream by kind" path. Keeps
    ///    single-publisher rooms working unchanged. The stream found
    ///    this way is cached like an allocated one, so later frames take
    ///    step 1 and neither ask the adapter again nor list its streams;
    ///    a cached stream that has closed is dropped from the cache and
    ///    resolved afresh on the next frame.
    ///
    /// Returns the number of subscribers a frame was successfully
    /// delivered to. Best-effort: per-subscriber failures (channel
    /// full, adapter error) are logged at `debug` and do not block the
    /// remaining subscribers.
    ///
    /// Refinement still deferred: codec mismatch validation.
    /// `add_subscription` accepts any pair today; codec checking
    /// alongside `PublisherRegistry` codec metadata is plan B2.
    pub async fn fanout_frame(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        strm_id: &StreamId,
        frame: crate::stream::MediaFrame,
    ) -> usize {
        // Layered sources: a subscriber to any layer of the source gets
        // exactly the one layer its choice selects, on one subscriber-side
        // stream keyed by the source. Without any layer registered this is
        // a single atomic load.
        let layer_route = if self.stream_layers.has_layers() {
            self.stream_layers.route(sid, publisher, strm_id)
        } else {
            None
        };
        // Without layers this is a shared snapshot: no allocation.
        let subscribers: Arc<[ConnectionId]> = match &layer_route {
            None => match self
                .subscriptions
                .subscriber_snapshot(sid, publisher, strm_id)
            {
                Some(snapshot) => snapshot,
                None => return 0,
            },
            Some(route) => {
                let mut seen = std::collections::HashSet::new();
                let mut all = Vec::new();
                for member in route.members.iter() {
                    let Some(snapshot) = self
                        .subscriptions
                        .subscriber_snapshot(sid, publisher, member)
                    else {
                        continue;
                    };
                    for subscriber in snapshot.iter() {
                        if seen.insert(subscriber.clone()) {
                            all.push(subscriber.clone());
                        }
                    }
                }
                Arc::from(all)
            }
        };
        // Subscriber-side streams of a layered source are keyed by the
        // source, so every layer reaches the same stream.
        let route_stream = layer_route.as_ref().map_or(strm_id, |route| &route.source);
        let mut delivered = 0;
        for subscriber_connid in subscribers.iter() {
            if let Some(route) = &layer_route {
                let wanted = self.stream_layers.choice(subscriber_connid);
                if route.selected(wanted) != Some(route.layer) {
                    continue;
                }
            }
            let Ok(adapter) = self.adapter_for(subscriber_connid) else {
                continue;
            };
            // (1) Cached per-subscription stream — MP3c path.
            let target_opt =
                self.subscriber_streams
                    .get(sid, subscriber_connid, publisher, route_stream);
            let target = if let Some(s) = target_opt {
                Some(s)
            } else {
                // (2) Try to allocate a fresh per-subscription stream.
                // Adapters that don't carry multi-party responsibility
                // (SIP, WebRTC) return NotImplemented; we fall through
                // to (3) for them.
                let codec = self
                    .publisher_registry
                    .get()
                    .and_then(|reg| reg.entry(sid, &strm_id.to_string()))
                    .and_then(|entry| entry.codec.clone())
                    .unwrap_or_else(crate::capability::default_audio_codec);
                let request = crate::adapter::SubscriberStreamRequest::new(
                    subscriber_connid.clone(),
                    publisher.clone(),
                    route_stream.clone(),
                    frame.kind,
                    codec,
                );
                match adapter.allocate_subscriber_stream_for(request).await {
                    Ok(stream) => {
                        self.subscriber_streams.insert(
                            sid,
                            subscriber_connid,
                            publisher,
                            route_stream,
                            Arc::clone(&stream),
                        );
                        Some(stream)
                    }
                    Err(RvoipError::NotImplemented(_)) => {
                        // (3) Legacy fallback — pick first MediaStream
                        // by kind. Single-publisher rooms / non-UCTP
                        // substrates keep working unchanged. Cached so
                        // the steady state skips (2) and (3) entirely.
                        let legacy = adapter
                            .streams(subscriber_connid.clone())
                            .await
                            .ok()
                            .and_then(|streams| {
                                streams.into_iter().find(|s| s.kind() == frame.kind)
                            });
                        if let Some(stream) = &legacy {
                            self.subscriber_streams.insert(
                                sid,
                                subscriber_connid,
                                publisher,
                                route_stream,
                                Arc::clone(stream),
                            );
                        }
                        legacy
                    }
                    Err(e) => {
                        debug!(
                            error = %e,
                            ?subscriber_connid,
                            "fanout_frame: allocate_subscriber_stream failed"
                        );
                        None
                    }
                }
            };
            let Some(stream) = target else {
                continue;
            };
            let Ok(tx) = stream.try_frames_out() else {
                metrics::counter!(
                    "rvoip_fanout_drops_total",
                    "reason" => "subscriber-not-writable"
                )
                .increment(1);
                continue;
            };
            match tx.try_send(frame.clone()) {
                Ok(()) => delivered += 1,
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    metrics::counter!(
                        "rvoip_fanout_drops_total",
                        "reason" => "subscriber-queue-full"
                    )
                    .increment(1);
                    debug!(
                        ?subscriber_connid,
                        "fanout_frame: slow subscriber queue full"
                    );
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    metrics::counter!(
                        "rvoip_fanout_drops_total",
                        "reason" => "subscriber-closed"
                    )
                    .increment(1);
                    self.subscriber_streams
                        .remove(sid, subscriber_connid, publisher, route_stream);
                }
            }
        }
        delivered
    }

    /// Register publisher Stream `strm_id` as `layer` of the layered source
    /// `source` (for example one simulcast encoding of a camera).
    ///
    /// Once a source has layers, [`Self::fanout_frame`] sends each
    /// subscriber of any of its layer Streams exactly one layer: the one
    /// [`Self::set_subscriber_layer`] selects, or the highest layer when the
    /// subscriber has not chosen. Every layer reaches the subscriber on the
    /// same subscriber-side stream, so switching layers does not open a new
    /// one. `source` names the source; it may be one of its layer Streams.
    ///
    /// Re-registering a Stream moves it; registering a second Stream at a
    /// layer the source already has replaces the first. Streams that are
    /// never registered fan out as before.
    ///
    /// When a layer Stream ends ([`Self::drop_publisher_stream_subscriptions`])
    /// while other layers of its source go on, its subscribers stay with the
    /// source; the source is torn down when its last layer ends.
    ///
    /// # Errors
    ///
    /// [`RvoipError::ConnectionNotFound`] when `publisher` is not a live
    /// Connection, so nothing outlives a torn-down publisher.
    pub fn set_publisher_stream_layer(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        source: &StreamId,
        strm_id: &StreamId,
        layer: crate::subscriptions::MediaLayer,
    ) -> Result<()> {
        if !self.connection_is_live(publisher) {
            return Err(RvoipError::ConnectionNotFound(publisher.clone()));
        }
        if let Some(emptied) = self
            .stream_layers
            .set_layer(sid, publisher, source, strm_id, layer)
        {
            self.retire_layered_source(sid, publisher, &emptied, Some(strm_id));
        }
        // Teardown may have run between the check and the insert.
        if !self.connection_is_live(publisher) {
            self.stream_layers.drop_connection(publisher);
            return Err(RvoipError::ConnectionNotFound(publisher.clone()));
        }
        Ok(())
    }

    /// Undo [`Self::set_publisher_stream_layer`] for `strm_id`. The Stream
    /// then fans out as an ordinary Stream. Idempotent.
    pub fn clear_publisher_stream_layer(
        &self,
        sid: &SessionId,
        publisher: &ConnectionId,
        strm_id: &StreamId,
    ) {
        if let Some(emptied) = self.stream_layers.clear_layer(sid, publisher, strm_id) {
            self.retire_layered_source(sid, publisher, &emptied, Some(strm_id));
        }
    }

    /// Choose which layer subscriber `connection` receives from every
    /// layered source it subscribes to.
    ///
    /// The subscriber gets `layer` where a source has it, otherwise the
    /// closest lower layer, otherwise the source's lowest layer. The choice
    /// takes effect from the next fanned-out frame and lasts until the
    /// Connection is forgotten or [`Self::clear_subscriber_layer`] is
    /// called. It has no effect on Streams that are not registered as
    /// layers.
    ///
    /// # Errors
    ///
    /// [`RvoipError::ConnectionNotFound`] when `connection` is not a live
    /// Connection.
    pub fn set_subscriber_layer(
        &self,
        connection: &ConnectionId,
        layer: crate::subscriptions::MediaLayer,
    ) -> Result<()> {
        if !self.connection_is_live(connection) {
            return Err(RvoipError::ConnectionNotFound(connection.clone()));
        }
        self.stream_layers.set_choice(connection, Some(layer));
        // Teardown may have run between the check and the insert.
        if !self.connection_is_live(connection) {
            self.stream_layers.set_choice(connection, None);
            return Err(RvoipError::ConnectionNotFound(connection.clone()));
        }
        Ok(())
    }

    /// Remove `connection`'s layer choice; it then receives each layered
    /// source's highest layer. Idempotent.
    pub fn clear_subscriber_layer(&self, connection: &ConnectionId) {
        self.stream_layers.set_choice(connection, None);
    }

    /// The layer `connection` asked for with [`Self::set_subscriber_layer`].
    #[must_use]
    pub fn subscriber_layer(
        &self,
        connection: &ConnectionId,
    ) -> Option<crate::subscriptions::MediaLayer> {
        self.stream_layers.choice(connection)
    }

    /// Process-shared `PublisherRegistry` for the multi-party fanout
    /// path. Adapters build an `OrchestratorSubscriptionHandler` from
    /// this registry plus the orchestrator itself; the registry is
    /// the bridge from "publisher emitted `stream.opened`" (registered
    /// from the publishing coordinator) to "subscriber sent
    /// `stream.subscribe` with this strm_id" (resolved by the
    /// subscriber's coordinator's handler).
    pub fn publisher_registry(&self) -> Arc<crate::subscriptions::PublisherRegistry> {
        // Lazily ensure the registry exists. We don't pre-allocate it
        // in `new()` because Orchestrators that never run multi-party
        // routing shouldn't pay for the storage; but we want a single
        // shared instance once it's requested.
        Arc::clone(self.publisher_registry_inner())
    }

    fn publisher_registry_inner(&self) -> &Arc<crate::subscriptions::PublisherRegistry> {
        self.publisher_registry
            .get_or_init(|| Arc::new(crate::subscriptions::PublisherRegistry::new()))
    }

    fn emit_to_channels(
        events: &broadcast::Sender<Event>,
        cross_crate_publisher: Option<&CrossCrateEventPublisher>,
        event: Event,
    ) -> Option<CrossCrateEnqueueResult> {
        let cross_crate_result =
            cross_crate_publisher.map(|publisher| publisher.enqueue(event.to_cross_crate()));
        // Cross-crate backpressure must never suppress rich in-process events.
        let _ = events.send(event);
        cross_crate_result
    }

    /// Let AI activity events carry content: the text on
    /// [`Event::AiTranscript`], the arguments on [`Event::AiToolIntent`], and
    /// the names of the tools an `attach_ai` agent calls. Off by default, so
    /// those fields are `None` and only attribution is published. Transcripts
    /// and arguments never reach the cross-crate bus either way.
    pub fn set_ai_activity_content(&self, enabled: bool) {
        self.ai_activity_content.store(enabled, Ordering::Relaxed);
    }

    /// Whether AI activity events carry content; see
    /// [`Self::set_ai_activity_content`].
    pub fn ai_activity_content(&self) -> bool {
        self.ai_activity_content.load(Ordering::Relaxed)
    }

    /// Publish what an AI provider observed on a call as
    /// [`Event::AiSpeechStarted`], [`Event::AiSpeechStopped`],
    /// [`Event::AiTranscript`] or [`Event::AiToolIntent`], attributed to the
    /// speaker's Participant in the source Connection's Session.
    ///
    /// Events are published in the order they are reported, on the same
    /// best-effort broadcast as every other event: a subscriber that lags
    /// loses events. Content is dropped unless
    /// [`Self::set_ai_activity_content`] enabled it.
    ///
    /// Fails with [`RvoipError::ConnectionNotFound`] when the source
    /// Connection has no Session or the speaker Connection is not in it,
    /// [`RvoipError::SessionNotFound`] when the Session ended while the
    /// report was being resolved, and [`RvoipError::InvalidState`] when the
    /// Session's lock is poisoned.
    pub fn report_ai_activity(&self, report: crate::ai_activity::AiActivityReport) -> Result<()> {
        use crate::ai_activity::{sanitize_tool_name, AiActivityKind};
        let crate::ai_activity::AiActivityReport {
            source,
            speaker,
            kind,
        } = report;
        let session_id = self
            .session_of(&source)
            .ok_or_else(|| RvoipError::ConnectionNotFound(source.clone()))?;
        let participant_id = {
            let session = self
                .sessions
                .get(&session_id)
                .ok_or_else(|| RvoipError::SessionNotFound(session_id.clone()))?;
            let session = session
                .read()
                .map_err(|_| RvoipError::InvalidState("session lock is poisoned"))?;
            session
                .connections
                .get(&speaker)
                .map(|connection| connection.participant_id.clone())
                .ok_or_else(|| RvoipError::ConnectionNotFound(speaker.clone()))?
        };
        let content = self.ai_activity_content();
        let at = Utc::now();
        let event = match kind {
            AiActivityKind::SpeechStarted => Event::AiSpeechStarted {
                session_id,
                participant_id,
                connection_id: source,
                at,
            },
            AiActivityKind::SpeechStopped => Event::AiSpeechStopped {
                session_id,
                participant_id,
                connection_id: source,
                at,
            },
            AiActivityKind::Transcript { is_final, text } => Event::AiTranscript {
                session_id,
                participant_id,
                connection_id: source,
                is_final,
                text: content.then_some(text),
                at,
            },
            AiActivityKind::ToolIntent {
                tool_name,
                arguments,
            } => Event::AiToolIntent {
                session_id,
                participant_id,
                connection_id: source,
                call_id: None,
                tool_name: sanitize_tool_name(tool_name),
                arguments: arguments.filter(|_| content),
                at,
            },
        };
        self.emit(event);
        Ok(())
    }

    /// Publish an event on the in-process broadcast channel and, if a
    /// coordinator is configured, enqueue it on the bounded cross-crate FIFO.
    pub(crate) fn emit(&self, event: Event) {
        let _ = Self::emit_to_channels(&self.events, self.cross_crate_publisher.as_deref(), event);
    }

    fn publish_inbound_if_current(&self, pending: &PendingInboundPublication) -> bool {
        if self.ensure_operational_event_stream_healthy().is_err() {
            return false;
        }
        if !self.adapter_connection_is_live(pending.transport, &pending.connection_id) {
            return false;
        }
        let gated = self.inbound_admission_gate.get().is_some();
        let confirmation_adapter = self.inbound_admission_confirmation_adapter(pending.transport);
        let Ok(mut lifecycles) =
            self.lock_connection_lifecycles(std::slice::from_ref(&pending.lifecycle))
        else {
            return false;
        };
        let Some(mut entry) = self.connections.get_mut(&pending.connection_id) else {
            return false;
        };
        if entry.transport != pending.transport || entry.direction != Direction::Inbound {
            return false;
        }
        let expected_state = if gated {
            InboundPublicationState::Pending(pending.lifecycle.generation)
        } else {
            InboundPublicationState::Unseen
        };
        if entry.inbound_publication != expected_state {
            return entry.inbound_publication == InboundPublicationState::Published;
        }
        if let Some(principal) = pending.principal.as_ref() {
            if entry
                .principal
                .as_ref()
                .is_none_or(|registered| !registered.has_same_owner(principal))
            {
                return false;
            }
        }
        if gated
            && entry
                .principal
                .as_ref()
                .is_some_and(|principal| principal.is_expired())
        {
            return false;
        }
        let deferred_principal = entry.deferred_principal_authentication.take();
        let deferred_authentication = entry.deferred_authentication.take();
        let retained_principal = entry.principal.clone();
        entry.inbound_publication = InboundPublicationState::Published;
        entry.normalized_lifecycle_was_visible = true;
        let admission_notification = if let Some(adapter) = confirmation_adapter {
            let state = lifecycles
                .first_mut()
                .expect("one lifecycle was locked for inbound publication");
            if state
                .admission_outcomes_notified
                .insert((pending.lifecycle.generation, pending.transport))
            {
                Some(InboundAdmissionNotification {
                    adapter,
                    connection_id: pending.connection_id.clone(),
                    lifecycle_generation: pending.lifecycle.generation,
                    accepted: true,
                })
            } else {
                None
            }
        } else {
            None
        };
        drop(entry);
        drop(lifecycles);

        self.emit(Event::ConnectionInbound {
            connection_id: pending.connection_id.clone(),
            at: pending.observed_at,
        });
        if let Some(deferred) = deferred_principal {
            self.emit(Event::ConnectionAuthenticated {
                connection_id: pending.connection_id.clone(),
                identity_id: deferred.principal.subject.clone(),
                participant_id: deferred.participant_id.clone(),
                assurance: deferred.principal.assurance.clone(),
                at: deferred.at,
            });
            self.emit(Event::ConnectionPrincipalAuthenticated {
                connection_id: pending.connection_id.clone(),
                participant_id: deferred.participant_id,
                principal: deferred.principal,
                at: deferred.at,
            });
        } else if let (Some(participant_id), Some(principal)) =
            (pending.participant_id.as_ref(), retained_principal)
        {
            self.emit(Event::ConnectionAuthenticated {
                connection_id: pending.connection_id.clone(),
                identity_id: principal.subject.clone(),
                participant_id: participant_id.clone(),
                assurance: principal.assurance.clone(),
                at: pending.observed_at,
            });
            self.emit(Event::ConnectionPrincipalAuthenticated {
                connection_id: pending.connection_id.clone(),
                participant_id: participant_id.clone(),
                principal,
                at: pending.observed_at,
            });
        } else if let Some(deferred) = deferred_authentication {
            self.emit(Event::ConnectionAuthenticated {
                connection_id: pending.connection_id.clone(),
                identity_id: deferred.identity_id,
                participant_id: deferred.participant_id,
                assurance: deferred.assurance,
                at: deferred.at,
            });
        }
        if let Some(notification) = admission_notification {
            notification.deliver();
        }
        true
    }

    async fn reject_claimed_unadmitted_connection(
        self: &Arc<Self>,
        claimed: ClaimedInboundRejection,
        reason: RejectReason,
        result: &'static str,
    ) -> bool {
        self.reject_claimed_unadmitted_connection_with(
            claimed,
            reason,
            result,
            RetiredCleanup::Inline,
        )
        .await
    }

    /// Retire a claimed, unadmitted inbound connection synchronously, then run
    /// its bounded cleanup (adapter reject/end, core teardown and failure
    /// publication) as `cleanup` selects. With [`RetiredCleanup::Supervised`]
    /// the result only reports that the connection was retired.
    async fn reject_claimed_unadmitted_connection_with(
        self: &Arc<Self>,
        claimed: ClaimedInboundRejection,
        reason: RejectReason,
        result: &'static str,
        cleanup: RetiredCleanup,
    ) -> bool {
        let transport = claimed.transport;
        let connection_id = claimed.connection_id.clone();
        let normalized_lifecycle_was_visible = claimed.normalized_lifecycle_was_visible;
        let admission_notification = self.claim_ticketed_inbound_admission_notification(
            &claimed.lifecycle,
            transport,
            false,
        );
        // Retire the lifecycle and erase all principal/attachment context
        // synchronously, before invoking an adapter that may hang or retain a
        // hostile peer indefinitely. Adapter cleanup is tracked separately.
        let forgotten = self.begin_claimed_inbound_teardown(&claimed);
        if let Some(notification) = admission_notification {
            notification.deliver();
        }
        let Some(forgotten) = forgotten else {
            return false;
        };
        let cleanup_generation = claimed.lifecycle.generation;
        self.adapter_cleanup_quarantines.insert(
            connection_id.clone(),
            AdapterCleanupQuarantine {
                transport,
                lifecycle_generation: cleanup_generation,
            },
        );
        let owner = Arc::clone(self);
        let completion = async move {
            let adapter = owner.adapter(transport).ok();
            let adapter_cleanup = async {
                let stopped = if let Some(adapter) = adapter {
                    let rejected = tokio::time::timeout(
                        INBOUND_ADMISSION_ADAPTER_ATTEMPT_TIMEOUT,
                        adapter.reject(connection_id.clone(), reason),
                    )
                    .await
                    .is_ok_and(|result| result.is_ok());
                    if rejected {
                        true
                    } else {
                        tokio::time::timeout(
                            INBOUND_ADMISSION_ADAPTER_ATTEMPT_TIMEOUT,
                            adapter.end(
                                connection_id.clone(),
                                EndReason::Failed {
                                    detail: "inbound admission rejected".into(),
                                },
                            ),
                        )
                        .await
                        .is_ok_and(|result| result.is_ok())
                    }
                } else {
                    false
                };
                if stopped {
                    owner.resolve_adapter_cleanup_quarantine(
                        &connection_id,
                        transport,
                        cleanup_generation,
                    );
                }
                stopped
            };
            // Core teardown is never canceled by an uncooperative adapter.
            // Inline, the caller's admission permit stays held while this
            // completes; supervised, the lifecycle supervisor's capacity bounds
            // it. Adapter reject/end each has its own deadline and runs
            // concurrently.
            let core_cleanup = owner.finish_connection_teardown(&connection_id, forgotten);
            let (stopped, forgotten) = tokio::join!(adapter_cleanup, core_cleanup);
            debug_assert!(forgotten.was_tracked);
            if normalized_lifecycle_was_visible {
                owner
                    .emit_core_connection_failure(
                        connection_id.clone(),
                        transport,
                        "connection authentication policy rejected".into(),
                    )
                    .await;
            }
            if !stopped {
                metrics::counter!(
                    "rvoip_core_inbound_admission_cleanup_total",
                    "result" => "quarantined",
                    "transport" => format!("{transport:?}")
                )
                .increment(1);
                return false;
            }
            metrics::counter!(
                "rvoip_core_inbound_admission_total",
                "result" => result,
                "transport" => format!("{transport:?}")
            )
            .increment(1);
            true
        };
        match cleanup {
            RetiredCleanup::Inline => completion.await,
            RetiredCleanup::Supervised => {
                let completion = async move {
                    completion.await;
                };
                if let Err(completion) = self.connection_lifecycle_tasks.try_spawn(completion) {
                    completion.await;
                }
                true
            }
        }
    }

    async fn reject_expected_unadmitted_connection(
        self: &Arc<Self>,
        pending: &PendingInboundPublication,
        reason: RejectReason,
        result: &'static str,
    ) -> bool {
        let Some(claimed) = self.claim_pending_inbound_rejection(
            &pending.connection_id,
            pending.transport,
            Some(&pending.lifecycle),
        ) else {
            return false;
        };
        self.reject_claimed_unadmitted_connection(claimed, reason, result)
            .await
    }

    /// Like [`Self::reject_expected_unadmitted_connection`], but hands the
    /// cleanup to the lifecycle supervisor once the connection is retired.
    /// Saturated admission is rejected on the adapter's serial event
    /// consumer, and adapter reject/end can each take up to its attempt
    /// timeout; that must not delay every other connection's events.
    async fn schedule_expected_unadmitted_rejection(
        self: &Arc<Self>,
        pending: &PendingInboundPublication,
        reason: RejectReason,
        result: &'static str,
    ) -> bool {
        let Some(claimed) = self.claim_pending_inbound_rejection(
            &pending.connection_id,
            pending.transport,
            Some(&pending.lifecycle),
        ) else {
            return false;
        };
        self.reject_claimed_unadmitted_connection_with(
            claimed,
            reason,
            result,
            RetiredCleanup::Supervised,
        )
        .await
    }

    async fn wait_for_inbound_admission(
        self: Arc<Self>,
        pending: PendingInboundPublication,
        decision: tokio::sync::oneshot::Receiver<InboundAdmissionDecision>,
        decision_timeout: Duration,
        _permit: tokio::sync::OwnedSemaphorePermit,
    ) {
        let decision = tokio::time::timeout(decision_timeout, decision).await;
        // The private pre-answer channel is an admission-generation lease, not
        // an application connection. Quiesce every in-flight staged send and
        // close its receiver before either final publication or teardown.
        self.revoke_staged_inbound_data(
            &pending.connection_id,
            pending.transport,
            pending.lifecycle.generation,
        )
        .await;
        match decision {
            Ok(Ok(InboundAdmissionDecision {
                disposition: InboundAdmissionDisposition::Accept,
                completion,
            })) => {
                let published = self.publish_inbound_if_current(&pending);
                if published {
                    metrics::counter!(
                        "rvoip_core_inbound_admission_total",
                        "result" => "accepted",
                        "transport" => format!("{:?}", pending.transport)
                    )
                    .increment(1);
                } else {
                    self.reject_expected_unadmitted_connection(
                        &pending,
                        RejectReason::ServerError,
                        "stale_accept",
                    )
                    .await;
                }
                if let Some(completion) = completion {
                    let _ = completion.send(published);
                }
            }
            Ok(Ok(InboundAdmissionDecision {
                disposition: InboundAdmissionDisposition::Reject(reason),
                completion,
            })) => {
                let rejected = self
                    .reject_expected_unadmitted_connection(&pending, reason, "rejected")
                    .await;
                if let Some(completion) = completion {
                    let _ = completion.send(rejected);
                }
            }
            Ok(Err(_)) => {
                self.reject_expected_unadmitted_connection(
                    &pending,
                    RejectReason::ServerError,
                    "decision_closed",
                )
                .await;
            }
            Err(_) => {
                self.reject_expected_unadmitted_connection(
                    &pending,
                    RejectReason::ServerError,
                    "decision_timeout",
                )
                .await;
            }
        }
    }

    async fn gate_or_publish_inbound(self: &Arc<Self>, pending: PendingInboundPublication) {
        if self.ensure_operational_event_stream_healthy().is_err() {
            if let Some(claimed) =
                self.claim_route_policy_rejection(&pending.connection_id, pending.transport)
            {
                self.reject_claimed_unadmitted_connection(
                    claimed,
                    RejectReason::ServerError,
                    "operational_stream_unavailable",
                )
                .await;
            }
            return;
        }
        let Some(gate) = self.inbound_admission_gate.get() else {
            if !self.publish_inbound_if_current(&pending)
                && self.ensure_operational_event_stream_healthy().is_err()
            {
                if let Some(claimed) =
                    self.claim_route_policy_rejection(&pending.connection_id, pending.transport)
                {
                    self.reject_claimed_unadmitted_connection(
                        claimed,
                        RejectReason::ServerError,
                        "operational_stream_unavailable",
                    )
                    .await;
                }
            }
            return;
        };

        let termination = {
            let _registry = self
                .connection_registry_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(current) = self.connection_lifecycles.get(&pending.connection_id) else {
                return;
            };
            if !Arc::ptr_eq(current.value(), &pending.lifecycle.state) {
                return;
            }
            let lifecycle = pending
                .lifecycle
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !lifecycle.active
                || lifecycle.retired
                || lifecycle.generation != pending.lifecycle.generation
            {
                return;
            }
            let Some(mut entry) = self.connections.get_mut(&pending.connection_id) else {
                return;
            };
            if entry.transport != pending.transport
                || entry.inbound_publication != InboundPublicationState::Unseen
            {
                None
            } else {
                let (sender, receiver) = watch::channel(None);
                entry.inbound_publication =
                    InboundPublicationState::Pending(pending.lifecycle.generation);
                entry.inbound_admission_terminal = Some(InboundAdmissionTerminalSignal {
                    lifecycle_generation: pending.lifecycle.generation,
                    sender,
                });
                Some(receiver)
            }
        };
        let Some(termination) = termination else {
            return;
        };

        let permit = match Arc::clone(&gate.permits).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                self.schedule_expected_unadmitted_rejection(
                    &pending,
                    RejectReason::ServerError,
                    "capacity",
                )
                .await;
                return;
            }
        };
        let (decision, resolved) = tokio::sync::oneshot::channel();
        let admission = InboundAdmission::new(
            pending.connection_id.clone(),
            pending.transport,
            pending.observed_at,
            pending.lifecycle.generation,
            Arc::downgrade(self),
            decision,
            termination,
        );
        if let Err(error) = gate.sender.try_send(admission) {
            drop(resolved);
            drop(error.into_inner());
            self.schedule_expected_unadmitted_rejection(
                &pending,
                RejectReason::ServerError,
                "queue_unavailable",
            )
            .await;
            return;
        }

        let decision_timeout = gate.decision_timeout;
        let orchestrator = Arc::clone(self);
        tokio::spawn(async move {
            orchestrator
                .wait_for_inbound_admission(pending, resolved, decision_timeout, permit)
                .await;
        });
    }

    /// Atomically linearize a fail-closed decision against publication and
    /// capture the exact lifecycle identity the cleanup is allowed to erase.
    fn claim_pending_inbound_rejection(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        expected: Option<&ConnectionLifecycleTicket>,
    ) -> Option<ClaimedInboundRejection> {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current = self.connection_lifecycles.get(connection_id)?;
        if let Some(expected) = expected {
            if expected.connection_id != *connection_id
                || !Arc::ptr_eq(current.value(), &expected.state)
            {
                return None;
            }
        }
        let lifecycle_state = Arc::clone(current.value());
        let lifecycle = lifecycle_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !lifecycle.active
            || lifecycle.retired
            || expected.is_some_and(|expected| expected.generation != lifecycle.generation)
        {
            return None;
        }
        let generation = lifecycle.generation;
        let mut entry = self.connections.get_mut(connection_id)?;
        if entry.transport != transport
            || entry.inbound_publication != InboundPublicationState::Pending(generation)
        {
            return None;
        }
        entry.inbound_publication = InboundPublicationState::Rejecting(generation);
        drop(entry);
        drop(lifecycle);
        drop(current);
        Some(ClaimedInboundRejection {
            connection_id: connection_id.clone(),
            transport,
            lifecycle: ConnectionLifecycleTicket {
                connection_id: connection_id.clone(),
                generation,
                state: lifecycle_state,
            },
            normalized_lifecycle_was_visible: false,
        })
    }

    fn decide_operational_adapter_event(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        connected_event: bool,
    ) -> OperationalEventDecision {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(current) = self.connection_lifecycles.get(connection_id) else {
            return OperationalEventDecision::Drop;
        };
        let lifecycle_state = Arc::clone(current.value());
        let mut lifecycle = lifecycle_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !lifecycle.active || lifecycle.retired {
            return OperationalEventDecision::Drop;
        }
        let generation = lifecycle.generation;
        let Some(mut entry) = self.connections.get_mut(connection_id) else {
            return OperationalEventDecision::Drop;
        };
        if entry.transport != transport {
            return OperationalEventDecision::Drop;
        }
        match entry.inbound_publication {
            InboundPublicationState::Published => {
                if connected_event && self.operational_event_stream.get().is_some() {
                    if lifecycle.operational_connected_emitted {
                        OperationalEventDecision::Drop
                    } else {
                        lifecycle.operational_connected_emitted = true;
                        OperationalEventDecision::Published
                    }
                } else {
                    OperationalEventDecision::Published
                }
            }
            InboundPublicationState::Pending(pending_generation)
                if pending_generation == generation =>
            {
                entry.inbound_publication = InboundPublicationState::Rejecting(generation);
                OperationalEventDecision::Reject(ClaimedInboundRejection {
                    connection_id: connection_id.clone(),
                    transport,
                    lifecycle: ConnectionLifecycleTicket {
                        connection_id: connection_id.clone(),
                        generation,
                        state: Arc::clone(&lifecycle_state),
                    },
                    normalized_lifecycle_was_visible: false,
                })
            }
            InboundPublicationState::NotInbound
            | InboundPublicationState::Unseen
            | InboundPublicationState::Pending(_)
            | InboundPublicationState::Rejecting(_) => OperationalEventDecision::Drop,
        }
    }

    fn claim_route_policy_rejection(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
    ) -> Option<ClaimedInboundRejection> {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current = self.connection_lifecycles.get(connection_id)?;
        let lifecycle_state = Arc::clone(current.value());
        let lifecycle = lifecycle_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !lifecycle.active || lifecycle.retired {
            return None;
        }
        let generation = lifecycle.generation;
        let mut entry = self.connections.get_mut(connection_id)?;
        if entry.transport != transport {
            return None;
        }
        let normalized_lifecycle_was_visible = match entry.inbound_publication {
            InboundPublicationState::Pending(pending_generation)
                if pending_generation == generation =>
            {
                false
            }
            InboundPublicationState::Published => true,
            InboundPublicationState::Unseen => false,
            InboundPublicationState::NotInbound
            | InboundPublicationState::Pending(_)
            | InboundPublicationState::Rejecting(_) => return None,
        };
        entry.inbound_publication = InboundPublicationState::Rejecting(generation);
        Some(ClaimedInboundRejection {
            connection_id: connection_id.clone(),
            transport,
            lifecycle: ConnectionLifecycleTicket {
                connection_id: connection_id.clone(),
                generation,
                state: Arc::clone(&lifecycle_state),
            },
            normalized_lifecycle_was_visible,
        })
    }

    fn decide_principal_adapter_event(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        participant_id: &str,
        principal: &AuthenticatedPrincipal,
    ) -> PrincipalEventDecision {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(current) = self.connection_lifecycles.get(connection_id) else {
            return PrincipalEventDecision::Drop;
        };
        let lifecycle_state = Arc::clone(current.value());
        let lifecycle = lifecycle_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !lifecycle.active || lifecycle.retired {
            return PrincipalEventDecision::Drop;
        }
        let generation = lifecycle.generation;
        let Some(mut entry) = self.connections.get_mut(connection_id) else {
            return PrincipalEventDecision::Drop;
        };
        if entry.transport != transport {
            return PrincipalEventDecision::Drop;
        }
        let (pending, normalized_lifecycle_was_visible) = match entry.inbound_publication {
            InboundPublicationState::Pending(pending_generation)
                if pending_generation == generation =>
            {
                (true, false)
            }
            InboundPublicationState::Published => (false, true),
            InboundPublicationState::NotInbound
            | InboundPublicationState::Unseen
            | InboundPublicationState::Pending(_)
            | InboundPublicationState::Rejecting(_) => return PrincipalEventDecision::Drop,
        };
        let tenantless = principal.tenant.as_deref().is_none_or(str::is_empty);
        let expired = principal.is_expired();
        let owner_mismatch = entry
            .principal
            .as_ref()
            .is_some_and(|current| !current.has_same_owner(principal));
        if tenantless || expired || owner_mismatch {
            entry.inbound_publication = InboundPublicationState::Rejecting(generation);
            return PrincipalEventDecision::Reject(ClaimedInboundRejection {
                connection_id: connection_id.clone(),
                transport,
                lifecycle: ConnectionLifecycleTicket {
                    connection_id: connection_id.clone(),
                    generation,
                    state: Arc::clone(&lifecycle_state),
                },
                normalized_lifecycle_was_visible,
            });
        }
        if pending {
            if entry.principal.is_some() {
                // Admission policy evaluates one immutable authorization
                // snapshot. Same-owner duplicates cannot change its scopes,
                // method, assurance, or expiry while a decision is pending.
                return PrincipalEventDecision::Handled;
            }
            entry.principal = Some(principal.clone());
            entry.deferred_principal_authentication = Some(DeferredPrincipalAuthentication {
                participant_id: participant_id.to_owned(),
                principal: principal.clone(),
                at: Utc::now(),
            });
            PrincipalEventDecision::Handled
        } else {
            // Once published, a valid same-owner refresh replaces the
            // retained authorization atomically and is projected to policy
            // consumers. Invalid refreshes took the rejection path above.
            entry.principal = Some(principal.clone());
            let at = Utc::now();
            drop(entry);
            self.emit(Event::ConnectionAuthenticated {
                connection_id: connection_id.clone(),
                identity_id: principal.subject.clone(),
                participant_id: participant_id.to_owned(),
                assurance: principal.assurance.clone(),
                at,
            });
            self.emit(Event::ConnectionPrincipalAuthenticated {
                connection_id: connection_id.clone(),
                participant_id: participant_id.to_owned(),
                principal: principal.clone(),
                at,
            });
            PrincipalEventDecision::Handled
        }
    }

    fn decide_atomic_published_duplicate(
        &self,
        connection_id: &ConnectionId,
        transport: Transport,
        principal: &AuthenticatedPrincipal,
    ) -> AtomicPublishedDuplicateDecision {
        let _registry = self
            .connection_registry_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(current) = self.connection_lifecycles.get(connection_id) else {
            return AtomicPublishedDuplicateDecision::Drop;
        };
        let lifecycle_state = Arc::clone(current.value());
        let lifecycle = lifecycle_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !lifecycle.active || lifecycle.retired {
            return AtomicPublishedDuplicateDecision::Drop;
        }
        let generation = lifecycle.generation;
        let Some(mut entry) = self.connections.get_mut(connection_id) else {
            return AtomicPublishedDuplicateDecision::Drop;
        };
        if entry.transport != transport
            || entry.inbound_publication != InboundPublicationState::Published
        {
            return AtomicPublishedDuplicateDecision::Drop;
        }
        let same_owner = entry
            .principal
            .as_ref()
            .is_some_and(|current| current.has_same_owner(principal));
        if !same_owner
            || principal.tenant.as_deref().is_none_or(str::is_empty)
            || principal.is_expired()
        {
            entry.inbound_publication = InboundPublicationState::Rejecting(generation);
            return AtomicPublishedDuplicateDecision::Reject(ClaimedInboundRejection {
                connection_id: connection_id.clone(),
                transport,
                lifecycle: ConnectionLifecycleTicket {
                    connection_id: connection_id.clone(),
                    generation,
                    state: Arc::clone(&lifecycle_state),
                },
                normalized_lifecycle_was_visible: true,
            });
        }
        // Atomic connection handoff is not a refresh API. A same-owner
        // duplicate is harmless once its adapter-owned attachment context is
        // drained, but it cannot replace the authorization snapshot retained
        // for the published lifecycle.
        AtomicPublishedDuplicateDecision::Drop
    }

    /// Serial consumer for one adapter's orchestrator event stream.
    ///
    /// Events are handled one at a time, in adapter order. Terminal events
    /// retire their connection here and hand the slow part (bridge and media
    /// graph teardown, then the terminal publication) to the lifecycle
    /// supervisor, so one slow teardown cannot stall every other connection
    /// on this transport.
    async fn consume_adapter_events(
        owner: Weak<Self>,
        transport: Transport,
        mut events: mpsc::Receiver<OrchestratorAdapterEvent>,
    ) {
        while let Some(event) = events.recv().await {
            let Some(orchestrator) = owner.upgrade() else {
                break;
            };
            orchestrator
                .handle_orchestrator_adapter_event(transport, event)
                .await;
        }
        debug!(?transport, "adapter event stream ended");
    }

    async fn handle_orchestrator_adapter_event(
        self: &Arc<Self>,
        transport: Transport,
        event: OrchestratorAdapterEvent,
    ) {
        match event {
            OrchestratorAdapterEvent::Public(event) => {
                self.handle_adapter_event(transport, event).await;
            }
            OrchestratorAdapterEvent::TerminalReceipt { event, consumed } => {
                self.handle_adapter_event(transport, event).await;
                consumed.send_replace(true);
            }
            OrchestratorAdapterEvent::AuthenticatedInboundConnection {
                connection,
                participant_id,
                principal,
            } => {
                if !self.adapter_identity_is_authoritative(&connection.id) {
                    self.reject_colliding_adapter_route(transport, connection.id)
                        .await;
                    return;
                }
                if !self.adapter_connection_is_live(transport, &connection.id) {
                    return;
                }
                let malformed = connection.transport != transport
                    || connection.direction != Direction::Inbound
                    || principal.tenant.as_deref().is_none_or(str::is_empty)
                    || principal.is_expired();
                if malformed {
                    let _ = self
                        .adapter(transport)
                        .ok()
                        .and_then(|adapter| adapter.take_inbound_context(&connection.id));
                    if let Some(claimed) =
                        self.claim_route_policy_rejection(&connection.id, transport)
                    {
                        self.reject_claimed_unadmitted_connection(
                            claimed,
                            RejectReason::ServerError,
                            "malformed_inbound",
                        )
                        .await;
                    } else {
                        self.retire_untracked_connection_id(&connection.id);
                        self.reject_colliding_adapter_route(transport, connection.id)
                            .await;
                    }
                    return;
                }
                if self.connection_owned_by_other_transport(&connection.id, transport) {
                    self.reject_colliding_adapter_route(transport, connection.id)
                        .await;
                    return;
                }
                let existing_state = self
                    .connections
                    .get(&connection.id)
                    .map(|entry| entry.inbound_publication);
                let update_pending = existing_state
                    .is_some_and(|state| matches!(state, InboundPublicationState::Pending(_)));
                let incompatible_existing = existing_state.is_some_and(|state| {
                    matches!(
                        state,
                        InboundPublicationState::NotInbound | InboundPublicationState::Unseen
                    )
                });
                if incompatible_existing {
                    self.reject_colliding_adapter_route(transport, connection.id)
                        .await;
                    return;
                }
                if existing_state == Some(InboundPublicationState::Published) {
                    let _ = self
                        .adapter(transport)
                        .ok()
                        .and_then(|adapter| adapter.take_inbound_context(&connection.id));
                    if let AtomicPublishedDuplicateDecision::Reject(claimed) = self
                        .decide_atomic_published_duplicate(&connection.id, transport, &principal)
                    {
                        self.reject_claimed_unadmitted_connection(
                            claimed,
                            RejectReason::ServerError,
                            "atomic_owner_changed",
                        )
                        .await;
                    }
                    return;
                }
                if existing_state
                    .is_some_and(|state| matches!(state, InboundPublicationState::Rejecting(_)))
                {
                    // A repeated atomic handoff must not retain a second
                    // adapter-owned attachment context while cleanup is in
                    // progress.
                    let _ = self
                        .adapter(transport)
                        .ok()
                        .and_then(|adapter| adapter.take_inbound_context(&connection.id));
                    return;
                }
                let inbound_context = self
                    .adapter(transport)
                    .ok()
                    .and_then(|adapter| adapter.take_inbound_context(&connection.id))
                    .filter(|context| {
                        connection.transport == transport
                            && context.connection_id() == &connection.id
                            && context.transport() == transport
                    });
                if update_pending {
                    let update = {
                        let _registry = self
                            .connection_registry_lock
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let Some(current) = self.connection_lifecycles.get(&connection.id) else {
                            return;
                        };
                        let lifecycle_state = Arc::clone(current.value());
                        let lifecycle = lifecycle_state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if !lifecycle.active || lifecycle.retired {
                            return;
                        }
                        let generation = lifecycle.generation;
                        let Some(mut entry) = self.connections.get_mut(&connection.id) else {
                            return;
                        };
                        if entry.transport != transport {
                            AtomicPendingUpdate::TransportCollision
                        } else {
                            match entry.inbound_publication {
                                InboundPublicationState::Published => {
                                    let same_owner = entry
                                        .principal
                                        .as_ref()
                                        .is_some_and(|current| current.has_same_owner(&principal));
                                    if same_owner {
                                        AtomicPendingUpdate::Handled
                                    } else {
                                        entry.inbound_publication =
                                            InboundPublicationState::Rejecting(generation);
                                        AtomicPendingUpdate::Reject(ClaimedInboundRejection {
                                            connection_id: connection.id.clone(),
                                            transport,
                                            lifecycle: ConnectionLifecycleTicket {
                                                connection_id: connection.id.clone(),
                                                generation,
                                                state: Arc::clone(&lifecycle_state),
                                            },
                                            normalized_lifecycle_was_visible: true,
                                        })
                                    }
                                }
                                InboundPublicationState::Pending(pending_generation)
                                    if pending_generation == generation =>
                                {
                                    if entry
                                        .principal
                                        .as_ref()
                                        .is_some_and(|current| !current.has_same_owner(&principal))
                                    {
                                        entry.inbound_publication =
                                            InboundPublicationState::Rejecting(generation);
                                        AtomicPendingUpdate::Reject(ClaimedInboundRejection {
                                            connection_id: connection.id.clone(),
                                            transport,
                                            lifecycle: ConnectionLifecycleTicket {
                                                connection_id: connection.id.clone(),
                                                generation,
                                                state: Arc::clone(&lifecycle_state),
                                            },
                                            normalized_lifecycle_was_visible: false,
                                        })
                                    } else {
                                        if !entry.inbound_context_retired
                                            && entry.inbound_context.is_none()
                                        {
                                            let context_principal = entry
                                                .principal
                                                .clone()
                                                .unwrap_or_else(|| principal.clone());
                                            entry.inbound_context = match inbound_context {
                                                Some(context)
                                                    if context.is_bound_to(
                                                        &connection.id,
                                                        transport,
                                                        &context_principal,
                                                    ) =>
                                                {
                                                    Some(context)
                                                }
                                                Some(_) => {
                                                    entry.inbound_context_retired = true;
                                                    None
                                                }
                                                None => None,
                                            };
                                        }
                                        if entry.principal.is_none() {
                                            entry.principal = Some(principal.clone());
                                            entry.deferred_principal_authentication =
                                                Some(DeferredPrincipalAuthentication {
                                                    participant_id,
                                                    principal,
                                                    at: Utc::now(),
                                                });
                                        }
                                        AtomicPendingUpdate::Handled
                                    }
                                }
                                InboundPublicationState::NotInbound
                                | InboundPublicationState::Unseen
                                | InboundPublicationState::Pending(_)
                                | InboundPublicationState::Rejecting(_) => {
                                    AtomicPendingUpdate::Handled
                                }
                            }
                        }
                    };
                    match update {
                        AtomicPendingUpdate::Handled => {}
                        AtomicPendingUpdate::Reject(claimed) => {
                            self.reject_claimed_unadmitted_connection(
                                claimed,
                                RejectReason::ServerError,
                                "principal_changed",
                            )
                            .await;
                        }
                        AtomicPendingUpdate::TransportCollision => {
                            self.reject_colliding_adapter_route(transport, connection.id)
                                .await;
                        }
                    }
                    return;
                }
                if !self.track_connection(&connection.id, transport, inbound_context)
                    || !self.track_connection_principal(
                        &connection.id,
                        transport,
                        principal.clone(),
                    )
                {
                    self.reject_colliding_adapter_route(transport, connection.id)
                        .await;
                    return;
                }
                if self.mark_connection_inbound(&connection.id).is_err() {
                    return;
                }
                if !self.adapter_connection_is_live(transport, &connection.id) {
                    self.forget_inbound_connection(
                        &connection.id,
                        transport,
                        InboundAdmissionTermination::RemoteEnded,
                    )
                    .await;
                    return;
                }
                let at = Utc::now();
                let lifecycle = match self
                    .capture_connection_lifecycles(std::slice::from_ref(&connection.id))
                {
                    Ok(mut lifecycle) => lifecycle.remove(0),
                    Err(_) => return,
                };
                self.gate_or_publish_inbound(PendingInboundPublication {
                    connection_id: connection.id,
                    transport,
                    participant_id: Some(participant_id),
                    principal: Some(principal),
                    observed_at: at,
                    lifecycle,
                })
                .await;
            }
        }
    }

    /// Retire a connection for its adapter-reported terminal event, then hand
    /// its teardown and terminal publication to the lifecycle supervisor.
    ///
    /// Retirement runs synchronously, in adapter event order, while the
    /// caller still holds the operational order lock, so later events (and
    /// core-originated publications) can no longer find the connection live.
    /// The order lock is then released: teardown awaits bridge and media
    /// graph shutdown, and holding the lock or the serial adapter consumer
    /// across it stalled every other connection. The publication re-acquires
    /// the lock after teardown. A saturated or draining supervisor runs the
    /// remaining work inline, which applies backpressure instead of dropping
    /// the outcome.
    async fn retire_adapter_terminal(
        self: &Arc<Self>,
        transport: Transport,
        connection_id: ConnectionId,
        termination: InboundAdmissionTermination,
        outcome: AdapterTerminalOutcome,
        operational_order: Option<tokio::sync::MutexGuard<'_, ()>>,
    ) {
        // Retiring the core route precedes media/session teardown and
        // authoritative publication. Cancellation or a supervisor abort
        // anywhere in that window must make the stream visibly unusable
        // rather than silently erase the terminal outcome.
        let mut delivery_guard = self
            .operational_event_stream
            .get()
            .map(OperationalEventStream::delivery_guard);
        let admission_notification = self.claim_current_inbound_admission_notification(
            &connection_id,
            transport,
            false,
            true,
        );
        let forgotten = self.begin_connection_teardown(&connection_id, termination);
        if let Some(notification) = admission_notification {
            notification.deliver();
        }
        drop(operational_order);
        let owner = Arc::clone(self);
        let completion = async move {
            owner
                .finish_adapter_terminal(transport, connection_id, forgotten, outcome)
                .await;
            if let Some(guard) = delivery_guard.as_mut() {
                guard.disarm();
            }
        };
        if let Err(completion) = self.connection_lifecycle_tasks.try_spawn(completion) {
            completion.await;
        }
    }

    async fn finish_adapter_terminal(
        &self,
        transport: Transport,
        connection_id: ConnectionId,
        forgotten: ForgottenConnection,
        outcome: AdapterTerminalOutcome,
    ) {
        let forgotten = self
            .finish_connection_teardown(&connection_id, forgotten)
            .await;
        self.resolve_adapter_cleanup_quarantine_from_terminal(&connection_id, transport);
        if !forgotten.was_tracked || !forgotten.normalized_lifecycle_was_visible {
            return;
        }
        let _operational_order = if self.operational_event_stream.get().is_some() {
            Some(self.operational_event_order.lock().await)
        } else {
            None
        };
        let at = Utc::now();
        match outcome {
            AdapterTerminalOutcome::Ended(reason) => {
                let _ = self
                    .emit_operational(
                        connection_id.clone(),
                        transport,
                        at,
                        OperationalEventKind::Ended {
                            reason: OperationalEndReason::from(&reason),
                        },
                    )
                    .await;
                self.emit(Event::ConnectionEnded {
                    connection_id,
                    reason,
                    at,
                });
            }
            AdapterTerminalOutcome::Failed(detail) => {
                let _ = self
                    .emit_operational(
                        connection_id.clone(),
                        transport,
                        at,
                        OperationalEventKind::Failed {
                            reason: OperationalFailureReason::from_adapter(transport, &detail),
                        },
                    )
                    .await;
                self.emit(Event::ConnectionFailed {
                    connection_id,
                    detail,
                    at,
                });
            }
        }
    }

    async fn handle_adapter_event(self: &Arc<Self>, transport: Transport, event: AdapterEvent) {
        let identity = match &event {
            AdapterEvent::InboundConnection { connection } => Some(&connection.id),
            AdapterEvent::Connected { connection_id }
            | AdapterEvent::Progress { connection_id, .. }
            | AdapterEvent::Authenticated { connection_id, .. }
            | AdapterEvent::PrincipalAuthenticated { connection_id, .. }
            | AdapterEvent::Dtmf { connection_id, .. }
            | AdapterEvent::Quality { connection_id, .. }
            | AdapterEvent::MediaCommitted { connection_id, .. }
            | AdapterEvent::Message { connection_id, .. }
            | AdapterEvent::DataMessage { connection_id, .. }
            | AdapterEvent::TransferStatus { connection_id, .. }
            | AdapterEvent::StepUpResponse { connection_id, .. }
            | AdapterEvent::Ended { connection_id, .. }
            | AdapterEvent::Failed { connection_id, .. } => Some(connection_id),
            _ => None,
        };
        // Dispatch APIs accept serialized lookup IDs; some adapters echo that
        // lookup ID in terminal/operational events. Such references may address
        // an existing lifecycle, but can never mint a lifecycle or tombstone.
        let birth = matches!(&event, AdapterEvent::InboundConnection { .. });
        let valid_identity = |id: &ConnectionId| {
            self.adapter_identity_is_authoritative(id)
                || (self.bounded_connection_lifecycles_enabled()
                    && !birth
                    && !id.has_lifecycle_fence()
                    && self.connection_lifecycles.contains_key(id))
        };
        if let Some(id) = identity.filter(|id| !valid_identity(id)) {
            if matches!(&event, AdapterEvent::InboundConnection { .. }) {
                self.reject_colliding_adapter_route(transport, id.clone())
                    .await;
            }
            return;
        }

        let needs_authoritative_order = matches!(
            &event,
            AdapterEvent::Connected { .. }
                | AdapterEvent::MediaCommitted { .. }
                | AdapterEvent::Progress { .. }
                | AdapterEvent::Ended { .. }
                | AdapterEvent::Failed { .. }
                | AdapterEvent::Dtmf { .. }
                | AdapterEvent::DataMessage { .. }
                | AdapterEvent::TransferStatus { .. }
        );
        let _operational_order =
            if needs_authoritative_order && self.operational_event_stream.get().is_some() {
                Some(self.operational_event_order.lock().await)
            } else {
                None
            };
        let scoped_connection_id = match &event {
            AdapterEvent::InboundConnection { connection } => Some(&connection.id),
            AdapterEvent::Connected { connection_id }
            | AdapterEvent::Progress { connection_id, .. }
            | AdapterEvent::Authenticated { connection_id, .. }
            | AdapterEvent::PrincipalAuthenticated { connection_id, .. }
            | AdapterEvent::Dtmf { connection_id, .. }
            | AdapterEvent::Quality { connection_id, .. }
            | AdapterEvent::MediaCommitted { connection_id, .. }
            | AdapterEvent::Message { connection_id, .. }
            | AdapterEvent::DataMessage { connection_id, .. }
            | AdapterEvent::TransferStatus { connection_id, .. }
            | AdapterEvent::StepUpResponse { connection_id, .. } => Some(connection_id),
            // Terminal events arrive after the adapter removes its route.
            // Native events are not connection-scoped.
            AdapterEvent::Ended { .. }
            | AdapterEvent::Failed { .. }
            | AdapterEvent::Native { .. } => None,
            _ => None,
        };
        if let Some(connection_id) = scoped_connection_id {
            // An adapter forgets its route before it queues the terminal event,
            // so a message or key that arrived just before the hangup is handled when
            // the route is already gone. It is still ahead of that terminal in
            // the adapter's queue, and core retires the connection only when it
            // gets there. Core's own record therefore decides for these events;
            // `decide_operational_adapter_event` below refuses them once the
            // connection is retired.
            let belongs_before_terminal = matches!(
                &event,
                AdapterEvent::Message { .. }
                    | AdapterEvent::DataMessage { .. }
                    | AdapterEvent::Dtmf { .. }
                    | AdapterEvent::TransferStatus { .. }
            );
            if !self.adapter_connection_is_live(transport, connection_id)
                && !(belongs_before_terminal && self.connection_is_published(connection_id))
            {
                debug!(
                    ?transport,
                    ?connection_id,
                    "ignoring stale adapter event for a route that has ended"
                );
                return;
            }
            let malformed_inbound = matches!(
                &event,
                AdapterEvent::InboundConnection { connection }
                    if connection.transport != transport
                        || connection.direction != Direction::Inbound
            );
            if malformed_inbound {
                if let Some(claimed) = self.claim_route_policy_rejection(connection_id, transport) {
                    self.reject_claimed_unadmitted_connection(
                        claimed,
                        RejectReason::ServerError,
                        "malformed_inbound",
                    )
                    .await;
                } else {
                    self.retire_untracked_connection_id(connection_id);
                    self.reject_colliding_adapter_route(transport, connection_id.clone())
                        .await;
                }
                return;
            }
            if self.connection_owned_by_other_transport(connection_id, transport) {
                self.reject_colliding_adapter_route(transport, connection_id.clone())
                    .await;
                return;
            }
            let inbound_collides_with_setup = matches!(
                &event,
                AdapterEvent::InboundConnection { .. }
                    if self.connections.get(connection_id).is_some_and(|entry| {
                        matches!(
                            entry.inbound_publication,
                            InboundPublicationState::NotInbound
                                | InboundPublicationState::Unseen
                        )
                    })
            );
            if inbound_collides_with_setup {
                self.reject_colliding_adapter_route(transport, connection_id.clone())
                    .await;
                return;
            }
            if self.connections.get(connection_id).is_some_and(|entry| {
                matches!(
                    entry.inbound_publication,
                    InboundPublicationState::Rejecting(_)
                )
            }) {
                return;
            }

            // One exact pending admission may opt into a private, bounded set
            // of reserved DataMessage labels. Successfully staged messages are
            // consumed here and deliberately never reach operational events,
            // normalized events, bridges, context projection, or sessions.
            // Every other pre-admission operational message continues through
            // the existing fail-closed rejection below.
            if let AdapterEvent::DataMessage { message, .. } = &event {
                if self.try_deliver_staged_inbound_data(connection_id, transport, message) {
                    return;
                }
            }

            match &event {
                AdapterEvent::InboundConnection { .. } => {}
                AdapterEvent::Authenticated {
                    identity_id,
                    participant_id,
                    assurance,
                    ..
                } => {
                    let Some(mut entry) = self.connections.get_mut(connection_id) else {
                        return;
                    };
                    if matches!(
                        entry.inbound_publication,
                        InboundPublicationState::Pending(_)
                    ) {
                        if entry.deferred_authentication.is_none() {
                            entry.deferred_authentication = Some(DeferredAuthentication {
                                identity_id: identity_id.clone(),
                                participant_id: participant_id.clone(),
                                assurance: assurance.clone(),
                                at: Utc::now(),
                            });
                        }
                        return;
                    }
                    if entry.inbound_publication != InboundPublicationState::Published {
                        return;
                    }
                }
                AdapterEvent::PrincipalAuthenticated {
                    participant_id,
                    principal,
                    ..
                } => match self.decide_principal_adapter_event(
                    connection_id,
                    transport,
                    participant_id,
                    principal,
                ) {
                    PrincipalEventDecision::Handled | PrincipalEventDecision::Drop => return,
                    PrincipalEventDecision::Reject(claimed) => {
                        self.reject_claimed_unadmitted_connection(
                            claimed,
                            RejectReason::ServerError,
                            "principal_policy",
                        )
                        .await;
                        return;
                    }
                },
                AdapterEvent::Connected { .. }
                | AdapterEvent::Progress { .. }
                | AdapterEvent::Dtmf { .. }
                | AdapterEvent::Quality { .. }
                | AdapterEvent::MediaCommitted { .. }
                | AdapterEvent::Message { .. }
                | AdapterEvent::DataMessage { .. }
                | AdapterEvent::TransferStatus { .. }
                | AdapterEvent::StepUpResponse { .. } => {
                    match self.decide_operational_adapter_event(
                        connection_id,
                        transport,
                        matches!(&event, AdapterEvent::Connected { .. }),
                    ) {
                        OperationalEventDecision::Published => {}
                        OperationalEventDecision::Drop => return,
                        OperationalEventDecision::Reject(claimed) => {
                            self.reject_claimed_unadmitted_connection(
                                claimed,
                                RejectReason::ServerError,
                                "event_before_admission",
                            )
                            .await;
                            return;
                        }
                    }
                }
                AdapterEvent::Ended { .. }
                | AdapterEvent::Failed { .. }
                | AdapterEvent::Native { .. } => {}
                _ => {}
            }
        }

        match event {
            AdapterEvent::InboundConnection { connection } => {
                let inbound_context = self
                    .adapter(transport)
                    .ok()
                    .and_then(|adapter| adapter.take_inbound_context(&connection.id))
                    .filter(|context| {
                        connection.transport == transport
                            && context.connection_id() == &connection.id
                            && context.transport() == transport
                    });
                if !self.track_connection(&connection.id, transport, inbound_context) {
                    self.reject_colliding_adapter_route(transport, connection.id)
                        .await;
                    return;
                }
                if self.mark_connection_inbound(&connection.id).is_err() {
                    return;
                }
                if !self.adapter_connection_is_live(transport, &connection.id) {
                    self.forget_inbound_connection(
                        &connection.id,
                        transport,
                        InboundAdmissionTermination::RemoteEnded,
                    )
                    .await;
                    return;
                }
                let observed_at = Utc::now();
                let lifecycle = match self
                    .capture_connection_lifecycles(std::slice::from_ref(&connection.id))
                {
                    Ok(mut lifecycle) => lifecycle.remove(0),
                    Err(_) => return,
                };
                self.gate_or_publish_inbound(PendingInboundPublication {
                    connection_id: connection.id,
                    transport,
                    participant_id: None,
                    principal: None,
                    observed_at,
                    lifecycle,
                })
                .await;
            }
            AdapterEvent::Connected { connection_id } => {
                let at = Utc::now();
                let authoritative = self
                    .emit_operational(
                        connection_id.clone(),
                        transport,
                        at,
                        OperationalEventKind::Connected,
                    )
                    .await;
                // A Session member whose audio stream was not ready when it
                // joined is covered once it connects.
                if self.session_observers_active() {
                    if let Some(session_id) = self.session_of(&connection_id) {
                        self.schedule_session_coverage(session_id, Some(connection_id.clone()));
                    }
                }
                self.emit(Event::ConnectionConnected { connection_id, at });
                if !authoritative {
                    return;
                }
            }
            AdapterEvent::Progress {
                connection_id,
                status_code,
                reason: _,
                early_media,
            } => {
                let at = Utc::now();
                let authoritative = self
                    .emit_operational(
                        connection_id.clone(),
                        transport,
                        at,
                        OperationalEventKind::Progress {
                            status_code,
                            early_media,
                        },
                    )
                    .await;
                let kind = if early_media {
                    crate::events::ConnectionProgressKind::EarlyMedia
                } else {
                    match status_code {
                        180 => crate::events::ConnectionProgressKind::Ringing,
                        408 | 480 => crate::events::ConnectionProgressKind::NoAnswer,
                        486 => crate::events::ConnectionProgressKind::Busy,
                        _ => crate::events::ConnectionProgressKind::Trying,
                    }
                };
                self.emit(Event::ConnectionProgress {
                    connection_id,
                    kind,
                    at,
                });
                if !authoritative {
                    return;
                }
            }
            AdapterEvent::Authenticated {
                connection_id,
                identity_id,
                participant_id,
                assurance,
            } => {
                self.emit(Event::ConnectionAuthenticated {
                    connection_id,
                    identity_id,
                    participant_id,
                    assurance,
                    at: Utc::now(),
                });
            }
            AdapterEvent::PrincipalAuthenticated {
                connection_id,
                participant_id,
                principal,
            } => {
                let at = Utc::now();
                // Preserve the legacy normalized event for existing
                // subscribers, then publish the complete principal additively.
                self.emit(Event::ConnectionAuthenticated {
                    connection_id: connection_id.clone(),
                    identity_id: principal.subject.clone(),
                    participant_id: participant_id.clone(),
                    assurance: principal.assurance.clone(),
                    at,
                });
                self.emit(Event::ConnectionPrincipalAuthenticated {
                    connection_id,
                    participant_id,
                    principal,
                    at,
                });
            }
            AdapterEvent::Ended {
                connection_id,
                reason,
            } => {
                if self.connection_owned_by_other_transport(&connection_id, transport) {
                    return;
                }
                let termination = match &reason {
                    EndReason::Cancelled => InboundAdmissionTermination::Cancelled,
                    EndReason::Normal => InboundAdmissionTermination::RemoteEnded,
                    EndReason::Failed { .. } | EndReason::Timeout | EndReason::BridgeTorn => {
                        InboundAdmissionTermination::Failed
                    }
                };
                self.retire_adapter_terminal(
                    transport,
                    connection_id,
                    termination,
                    AdapterTerminalOutcome::Ended(reason),
                    _operational_order,
                )
                .await;
            }
            AdapterEvent::Failed {
                connection_id,
                detail,
            } => {
                if self.connection_owned_by_other_transport(&connection_id, transport) {
                    return;
                }
                self.retire_adapter_terminal(
                    transport,
                    connection_id,
                    InboundAdmissionTermination::Failed,
                    AdapterTerminalOutcome::Failed(detail),
                    _operational_order,
                )
                .await;
            }
            AdapterEvent::Dtmf {
                connection_id,
                digits,
                duration_ms,
            } => {
                let at = Utc::now();
                let authoritative = self
                    .emit_operational(
                        connection_id.clone(),
                        transport,
                        at,
                        OperationalEventKind::Dtmf {
                            digits: digits.clone(),
                            duration_ms,
                        },
                    )
                    .await;
                // `Event::DtmfReceived` carries digits + connection_id
                // only — duration_ms is dropped at the orchestrator
                // boundary (it's transport-detail). Consumers that need
                // per-digit timing subscribe to the adapter event
                // stream directly. Plan C2.
                self.emit(Event::DtmfReceived {
                    connection_id: connection_id.clone(),
                    digits: digits.clone(),
                    at,
                });
                drop(_operational_order);
                if !authoritative {
                    return;
                }
                self.ai_inputs
                    .deliver_dtmf(&connection_id, &digits, duration_ms);
                // Gap plan §4.3 / v1 punch list — cross-bridge DTMF
                // auto-route. When the connection is part of a
                // cross-transport bridge, forward the digits to the
                // peer leg via the adapter's `send_dtmf`. This is what
                // makes UCTP→SIP DTMF work end-to-end without app
                // code: a UCTP peer signals digits out-of-band via
                // `dtmf.send`, the SIP-side adapter synthesizes RFC
                // 4733 packets onto outbound RTP.
                //
                // The forward does not block adapter-event ingest, but it is
                // retained under the Orchestrator lifecycle so shutdown can
                // abort/join it instead of leaving a detached side effect.
                if let Some(peer) = self.bridge_peer_of(&connection_id) {
                    metrics::counter!("uctp_bridge_dtmf_forwarded_total").increment(1);
                    let peer_for_task = peer.clone();
                    let digits_for_task = digits.clone();
                    let adapter = self.adapter_for(&peer);
                    match adapter {
                        Ok(adapter) => {
                            let src = connection_id.clone();
                            let spawned = self.connection_lifecycle_tasks.spawn(async move {
                                match adapter
                                    .send_dtmf(peer_for_task.clone(), &digits_for_task, duration_ms)
                                    .await
                                {
                                    Ok(()) => {
                                        debug!(
                                            ?src,
                                            ?peer_for_task,
                                            digit_count = digits_for_task.chars().count(),
                                            "orchestrator: auto-forwarded DTMF across cross-transport bridge"
                                        );
                                    }
                                    Err(e) => {
                                        warn!(
                                            ?src,
                                            ?peer_for_task,
                                            error = %e,
                                            "orchestrator: cross-bridge DTMF auto-forward failed"
                                        );
                                    }
                                }
                            });
                            if !spawned {
                                let rejection = if self
                                    .connection_lifecycle_tasks
                                    .draining
                                    .load(Ordering::Acquire)
                                {
                                    "draining"
                                } else {
                                    "capacity"
                                };
                                metrics::counter!(
                                    "rvoip_core_connection_side_effects_rejected_total",
                                    "kind" => "dtmf",
                                    "reason" => rejection
                                )
                                .increment(1);
                                warn!(
                                    ?connection_id,
                                    ?peer,
                                    reason = rejection,
                                    "orchestrator: DTMF forward rejected by lifecycle supervisor"
                                );
                            }
                        }
                        Err(e) => {
                            warn!(
                                ?connection_id,
                                ?peer,
                                error = %e,
                                "orchestrator: cross-bridge DTMF auto-forward — no adapter for peer transport"
                            );
                        }
                    }
                }
            }
            AdapterEvent::MediaCommitted {
                connection_id,
                media,
            } => {
                // Only the bounded vocabulary reaches the authoritative
                // stream; an adapter bug cannot smuggle free text through.
                if !media.valid() {
                    warn!(?transport, "adapter reported invalid committed media");
                    return;
                }
                self.emit_operational(
                    connection_id,
                    transport,
                    Utc::now(),
                    OperationalEventKind::MediaCommitted { media },
                )
                .await;
            }
            AdapterEvent::Quality {
                connection_id,
                snapshot,
            } => {
                // P9 — feed the per-Session aggregator so
                // `Event::SessionEnded.report` carries averaged
                // quality at session end.
                if let Some(sid) = self.session_of(&connection_id) {
                    let mut entry = self.session_quality.entry(sid).or_default();
                    entry.add(&snapshot, None);
                }
                metrics::gauge!("rvoip_media_jitter_ms").set(snapshot.jitter_ms as f64);
                metrics::gauge!("rvoip_media_packet_loss_pct").set(snapshot.packet_loss_pct as f64);
                // Also on the authoritative stream: an application holding
                // the operational receiver has stopped reading the broadcast
                // below, and a call degrading is worth acting on while it is
                // still up.
                let at = Utc::now();
                let scale = |value: f32| -> u32 {
                    // Negative or non-finite readings are treated as zero
                    // rather than wrapping into an enormous unsigned value.
                    if value.is_finite() && value > 0.0 {
                        (value * 100.0).round().min(f64::from(u32::MAX) as f32) as u32
                    } else {
                        0
                    }
                };
                self.emit_operational(
                    connection_id.clone(),
                    transport,
                    at,
                    OperationalEventKind::Quality {
                        jitter_centi_ms: scale(snapshot.jitter_ms),
                        packet_loss_centi_pct: scale(snapshot.packet_loss_pct),
                        mos_centi: snapshot.mos.and_then(|mos| {
                            (mos.is_finite() && mos > 0.0)
                                .then(|| (mos * 100.0).round().min(f32::from(u16::MAX)) as u16)
                        }),
                    },
                )
                .await;
                self.emit(Event::MediaQuality {
                    connection_id,
                    snapshot,
                    at,
                });
            }
            AdapterEvent::Message {
                connection_id,
                text,
            } => {
                let Some((conversation_id, participant_id)) =
                    self.message_context_for_connection(&connection_id)
                else {
                    warn!(
                        ?transport,
                        ?connection_id,
                        "adapter message arrived before connection was accepted into a session"
                    );
                    return;
                };
                let now = Utc::now();
                let message = Message {
                    id: MessageId::new(),
                    conversation_id: conversation_id.clone(),
                    origin: MessageOrigin::Connection(connection_id.clone()),
                    from_participant: participant_id,
                    to: MessageRecipients::All,
                    direction: Direction::Inbound,
                    content_type: ContentType::Text,
                    body: Bytes::from(text),
                    attachments: vec![],
                    in_reply_to: None,
                    timestamp: now,
                };
                if let Err(error) = Self::validate_inline_body(&message) {
                    warn!(
                        ?connection_id,
                        error = %error,
                        "adapter message rejected by inline body policy"
                    );
                    return;
                }
                let message_id = message.id.clone();
                if let Err(error) = self.config.message_store.put(message).await {
                    warn!(
                        ?connection_id,
                        ?conversation_id,
                        error = %error,
                        "MessageStore::put failed for adapter message"
                    );
                    return;
                }
                let Some(conv_arc) = self.conversation(&conversation_id) else {
                    self.discard_late_message(&conversation_id, &message_id)
                        .await;
                    return;
                };
                if let Ok(mut conv) = conv_arc.write() {
                    conv.messages.push(message_id.clone());
                    conv.last_activity_at = now;
                    self.conversation_mirror.put(&conv);
                }
                drop(conv_arc);
                self.emit(Event::MessageReceived {
                    message_id,
                    conversation_id,
                    at: now,
                });
            }
            AdapterEvent::DataMessage {
                connection_id,
                message,
            } => {
                if let Err(error) = message.validate() {
                    warn!(
                        ?connection_id,
                        error = %error,
                        "invalid adapter data message rejected"
                    );
                    return;
                }
                if !self.connections.contains_key(&connection_id) {
                    warn!(
                        ?transport,
                        ?connection_id,
                        "data message rejected for untracked connection"
                    );
                    return;
                }
                let at = Utc::now();
                let authoritative = self
                    .emit_operational(
                        connection_id.clone(),
                        transport,
                        at,
                        OperationalEventKind::DataMessage {
                            message: message.clone(),
                        },
                    )
                    .await;
                self.emit(Event::DataMessageReceived {
                    connection_id: connection_id.clone(),
                    message: message.clone(),
                    at,
                });
                drop(_operational_order);
                if !authoritative {
                    return;
                }

                // Data-channel forwarding is bridge-scoped and bounded. The
                // exact peer and policy were fixed at bridge creation; fields
                // inside the application message are never routing input.
                self.forward_bridged_data_message(&connection_id, message.clone());

                if !matches!(message.label.as_str(), "rvoip-chat" | "rvoip-messages") {
                    return;
                }
                let Some((conversation_id, participant_id)) =
                    self.message_context_for_connection(&connection_id)
                else {
                    warn!(
                        ?transport,
                        ?connection_id,
                        "legacy data-message projection arrived before session attachment"
                    );
                    return;
                };
                let now = Utc::now();
                let media_type = message
                    .content_type
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                let content_type =
                    if media_type == "application/json" || media_type.ends_with("+json") {
                        ContentType::Json
                    } else if media_type.starts_with("text/") {
                        ContentType::Text
                    } else {
                        ContentType::Binary
                    };
                let legacy = Message {
                    id: message.message_id.clone(),
                    conversation_id: conversation_id.clone(),
                    origin: MessageOrigin::Connection(connection_id.clone()),
                    from_participant: participant_id,
                    to: MessageRecipients::All,
                    direction: Direction::Inbound,
                    content_type,
                    body: message.bytes,
                    attachments: vec![],
                    in_reply_to: None,
                    timestamp: now,
                };
                let message_id = legacy.id.clone();
                if let Err(error) = self.config.message_store.put(legacy).await {
                    warn!(
                        ?connection_id,
                        ?conversation_id,
                        error = %error,
                        "MessageStore::put failed for projected data message"
                    );
                    return;
                }
                let Some(conv_arc) = self.conversation(&conversation_id) else {
                    self.discard_late_message(&conversation_id, &message_id)
                        .await;
                    return;
                };
                if let Ok(mut conv) = conv_arc.write() {
                    conv.messages.push(message_id.clone());
                    conv.last_activity_at = now;
                    self.conversation_mirror.put(&conv);
                }
                drop(conv_arc);
                self.emit(Event::MessageReceived {
                    message_id,
                    conversation_id,
                    at: now,
                });
            }
            AdapterEvent::TransferStatus {
                connection_id,
                attempt_id,
                status,
            } => {
                let at = Utc::now();
                let authoritative = self
                    .emit_operational(
                        connection_id.clone(),
                        transport,
                        at,
                        OperationalEventKind::TransferStatus {
                            attempt_id,
                            status: status.clone(),
                        },
                    )
                    .await;
                self.emit(Event::ConnectionTransferStatus {
                    connection_id,
                    status,
                    at,
                });
                if !authoritative {
                    return;
                }
            }
            AdapterEvent::StepUpResponse {
                connection_id,
                method,
                credential,
            } => {
                // P12.6 — re-emit as a public event so the consumer
                // can resolve `(method, credential)` to a real
                // `Credential` and call `complete_step_up`. The
                // orchestrator deliberately doesn't auto-call
                // `complete_step_up` because that requires an
                // `IdentityProvider`, which is consumer-owned per
                // INTERFACE_DESIGN §8.
                self.emit(Event::IdentityStepUpResponseReceived {
                    connection_id,
                    method,
                    credential,
                    at: Utc::now(),
                });
            }
            AdapterEvent::Native { kind, detail } => {
                debug!(
                    ?transport,
                    ?kind,
                    ?detail,
                    "adapter native event (unmapped)"
                );
            }
            _ => {
                metrics::counter!("rvoip_core_unhandled_adapter_events_total").increment(1);
                debug!(
                    ?transport,
                    "adapter event variant has no orchestrator mapping; dropping"
                );
            }
        }
    }

    fn message_context_for_connection(
        &self,
        connection_id: &ConnectionId,
    ) -> Option<(ConversationId, ParticipantId)> {
        let session_id = self.session_of(connection_id)?;
        let session_arc = self.session(&session_id)?;
        let session = session_arc.read().ok()?;
        let participant_id = session
            .connections
            .get(connection_id)
            .map(|connection| connection.participant_id.clone())?;
        Some((session.conversation_id.clone(), participant_id))
    }

    // ------------------------------------------------------------------
    // Command surface — dispatched via ConnectionAdapter.
    // ------------------------------------------------------------------

    pub async fn route_inbound_connection(
        &self,
        connection_id: ConnectionId,
        action: InboundAction,
    ) -> Result<()> {
        let transport = self.connection_transport(&connection_id)?;
        let adapter = if matches!(&action, InboundAction::Reject { .. }) {
            self.adapter_for_cleanup(&connection_id)?
        } else {
            self.adapter_for(&connection_id)?
        };
        match action {
            // P1.8 — bind the Connection to its target Session before
            // accepting, so the first `AdapterEvent::Connected` arrives
            // on a Session that already lists this connection. Auto-
            // transitions Initiating → Active on first attach.
            InboundAction::Accept {
                session_id,
                participant_id,
            } => {
                if !adapter.is_connection_live(&connection_id) {
                    return Err(RvoipError::ConnectionNotFound(connection_id));
                }
                let mut lifecycles =
                    self.capture_connection_lifecycles(std::slice::from_ref(&connection_id))?;
                let lifecycle = lifecycles.remove(0);
                let binding = self.bind_published_connection_to_session(
                    &lifecycle,
                    &session_id,
                    participant_id,
                )?;
                self.report_grace_rejoined(&binding);
                if let Err(error) = adapter.accept(connection_id.clone()).await {
                    self.rollback_connection_session_binding(&binding);
                    let rolled_back = self.rollback_ticketed_connection(&lifecycle).await;
                    self.cleanup_failed_adapter_route(
                        Arc::clone(&adapter),
                        transport,
                        &connection_id,
                        "inbound accept failed",
                    )
                    .await;
                    if rolled_back {
                        self.emit_core_connection_failure(
                            connection_id.clone(),
                            transport,
                            "inbound accept failed".into(),
                        )
                        .await;
                    }
                    return Err(error);
                }
                if !adapter.is_connection_live(&connection_id)
                    || self
                        .validate_connection_lifecycles(std::slice::from_ref(&lifecycle))
                        .is_err()
                {
                    self.rollback_connection_session_binding(&binding);
                    let rolled_back = self.rollback_ticketed_connection(&lifecycle).await;
                    self.cleanup_failed_adapter_route(
                        Arc::clone(&adapter),
                        transport,
                        &connection_id,
                        "inbound route ended during accept",
                    )
                    .await;
                    if rolled_back {
                        self.emit_core_connection_failure(
                            connection_id.clone(),
                            transport,
                            "inbound route ended during accept".into(),
                        )
                        .await;
                    }
                    return Err(RvoipError::ConnectionNotFound(connection_id));
                }
                Ok(())
            }
            InboundAction::Reject { reason } => adapter.reject(connection_id, reason).await,
            // P2 — inbound gateway pattern: accept the inbound leg,
            // originate the outbound leg, bridge them. The outbound's
            // transport selection still uses the v0 "first adapter"
            // heuristic until P6 adds the `transport` field to
            // OriginateRequest; if the outbound and inbound share a
            // transport (common case: SIP↔SIP gateway), that's fine.
            InboundAction::BridgeTo {
                session_id,
                mut outbound,
            } => {
                // 1. Bind inbound to the named Session + accept it.
                if !adapter.is_connection_live(&connection_id) {
                    return Err(RvoipError::ConnectionNotFound(connection_id));
                }
                let mut lifecycles =
                    self.capture_connection_lifecycles(std::slice::from_ref(&connection_id))?;
                let lifecycle = lifecycles.remove(0);
                let binding = self.bind_published_connection_to_session(
                    &lifecycle,
                    &session_id,
                    outbound.participant_id.clone(),
                )?;
                self.report_grace_rejoined(&binding);
                if let Err(error) = adapter.accept(connection_id.clone()).await {
                    self.rollback_connection_session_binding(&binding);
                    let rolled_back = self.rollback_ticketed_connection(&lifecycle).await;
                    self.cleanup_failed_adapter_route(
                        Arc::clone(&adapter),
                        transport,
                        &connection_id,
                        "inbound accept failed",
                    )
                    .await;
                    if rolled_back {
                        self.emit_core_connection_failure(
                            connection_id.clone(),
                            transport,
                            "inbound accept failed".into(),
                        )
                        .await;
                    }
                    return Err(error);
                }
                if !adapter.is_connection_live(&connection_id)
                    || self
                        .validate_connection_lifecycles(std::slice::from_ref(&lifecycle))
                        .is_err()
                {
                    self.rollback_connection_session_binding(&binding);
                    let rolled_back = self.rollback_ticketed_connection(&lifecycle).await;
                    self.cleanup_failed_adapter_route(
                        Arc::clone(&adapter),
                        transport,
                        &connection_id,
                        "inbound route ended during accept",
                    )
                    .await;
                    if rolled_back {
                        self.emit_core_connection_failure(
                            connection_id.clone(),
                            transport,
                            "inbound route ended during accept".into(),
                        )
                        .await;
                    }
                    return Err(RvoipError::ConnectionNotFound(connection_id));
                }

                // 2. Originate the outbound.
                outbound.session_id = session_id;
                let out_handle = match self.originate_connection(outbound).await {
                    Ok(handle) => handle,
                    // The inbound leg has already been accepted and cannot be
                    // made pending again. Preserve its binding so callers can
                    // observe and explicitly tear it down after outbound
                    // compensation fails.
                    Err(error) => return Err(error),
                };
                let out_id = out_handle.connection.id.clone();

                // 3. Bridge them. Errors here roll up; we leave the
                // legs attached to the Session so the caller can
                // observe + tear down explicitly.
                self.bridge_connections(connection_id, out_id).await?;
                Ok(())
            }
        }
    }

    #[instrument(
        skip(self, request),
        fields(
            transport = ?request.transport,
            direction = ?request.direction,
            context_present = !request.context.is_empty(),
            connection_id
        )
    )]
    pub async fn originate_connection(
        &self,
        request: OriginateRequest,
    ) -> Result<ConnectionHandle> {
        self.ensure_operational_event_stream_healthy()?;
        let transport = self.outbound_transport_for(&request)?;
        let adapter = self.adapter(transport)?;
        if adapter.lifecycle_capabilities().staged_outbound_activation {
            return self
                .prepare_outbound_connection(request)
                .await?
                .commit()
                .await;
        }

        // Compatibility-only path for third-party adapters that predate
        // staged activation. New durable callers must use
        // `prepare_outbound_connection`, which rejects these adapters.
        self.originate_connection_legacy(request, transport, adapter)
            .await
    }

    /// Create an event-dormant outbound adapter route without binding it to a
    /// Session or publishing it to operational consumers.
    ///
    /// The returned opaque ticket exposes only its Connection ID and
    /// transport so an application can durably bind that ID. The adapter must
    /// advertise staged outbound activation. The route is aborted on ticket
    /// drop, supervisor loss, or [`Config::outbound_preparation_timeout`].
    #[instrument(
        skip(self, request),
        fields(
            transport = ?request.transport,
            direction = ?request.direction,
            context_present = !request.context.is_empty(),
            connection_id
        )
    )]
    pub async fn prepare_outbound_connection(
        &self,
        request: OriginateRequest,
    ) -> Result<PreparedOutboundConnection> {
        self.ensure_operational_event_stream_healthy()?;
        if self.prepared_outbound_draining.load(Ordering::Acquire) {
            return Err(RvoipError::AdmissionRejected(
                "outbound preparation supervisor is draining",
            ));
        }
        let session_id = request.session_id.clone();
        let participant_id = request.participant_id.clone();
        self.bind_connection_to_session_probe(&session_id)?;
        if self.config.outbound_preparation_timeout.is_zero() {
            return Err(RvoipError::InvalidState(
                "outbound preparation timeout must be non-zero",
            ));
        }
        let transport = self.outbound_transport_for(&request)?;
        let adapter = self.adapter(transport)?;
        if !adapter.lifecycle_capabilities().staged_outbound_activation {
            return Err(RvoipError::InvalidState(
                "adapter does not support staged outbound activation",
            ));
        }
        let permit = Arc::clone(&self.prepared_outbound_capacity)
            .try_acquire_owned()
            .map_err(|_| RvoipError::AdmissionRejected("outbound preparation capacity is full"))?;
        let mut handle = adapter.originate(request).await?;
        // Adapters return a provisional handle. Never retain or expose a
        // receipt populated before core invokes the activation hook.
        handle.clear_outbound_activation();
        let connection_id = handle.connection.id.clone();
        if handle.connection.transport != transport
            || handle.connection.direction != Direction::Outbound
        {
            self.retire_untracked_connection_id(&connection_id);
            self.cleanup_failed_adapter_route(
                Arc::clone(&adapter),
                transport,
                &connection_id,
                "originated connection transport or direction mismatch",
            )
            .await;
            return Err(RvoipError::AdmissionRejected(
                "originated connection transport or direction mismatch",
            ));
        }
        if !adapter.is_connection_live(&connection_id) {
            self.retire_untracked_connection_id(&connection_id);
            self.cleanup_failed_adapter_route(
                Arc::clone(&adapter),
                transport,
                &connection_id,
                "outbound route ended before lifecycle claim",
            )
            .await;
            return Err(RvoipError::ConnectionNotFound(connection_id));
        }
        let lifecycle = match self.claim_outbound_connection(&connection_id, transport) {
            Ok(lifecycle) => lifecycle,
            Err(error) => {
                self.cleanup_failed_adapter_route(
                    Arc::clone(&adapter),
                    transport,
                    &connection_id,
                    "outbound connection ID claim failed",
                )
                .await;
                return Err(error);
            }
        };
        if !adapter.is_connection_live(&connection_id) {
            self.rollback_ticketed_connection(&lifecycle).await;
            self.cleanup_failed_adapter_route(
                Arc::clone(&adapter),
                transport,
                &connection_id,
                "outbound route ended before lifecycle commit",
            )
            .await;
            return Err(RvoipError::ConnectionNotFound(connection_id));
        }
        let shared = Arc::new(PreparedOutboundShared::new(permit));
        let cleanup = PreparedOutboundCleanup {
            key: PreparedOutboundKey {
                connection_id: connection_id.clone(),
                lifecycle_generation: lifecycle.generation,
            },
            adapter,
            transport,
            lifecycle,
            shared,
        };
        let supervisor = self.prepared_outbound_supervisor_sender();
        let registration = PreparedOutboundRegistration {
            cleanup: cleanup.clone(),
            deadline: tokio::time::Instant::now() + self.config.outbound_preparation_timeout,
        };
        let (registered, registration_complete) = oneshot::channel();
        let register = PreparedOutboundSupervisorCommand::Register {
            registration,
            completion: registered,
        };
        // Registration is deliberately non-awaiting: cancellation cannot
        // strand an adapter route before the supervisor owns it. The channel
        // is sized from the same setup semaphore, so saturation is an
        // explicit fail-closed admission result with caller-owned cleanup.
        if supervisor.try_send(register).is_err() || registration_complete.await.is_err() {
            self.abort_unregistered_prepared_outbound(
                cleanup,
                "outbound preparation supervisor unavailable",
            )
            .await;
            return Err(RvoipError::InvalidState(
                "outbound preparation supervisor unavailable",
            ));
        }
        if self.prepared_outbound_draining.load(Ordering::Acquire) {
            cleanup.shared.claim_abort(
                PREPARED_OUTBOUND_PENDING,
                "outbound preparation supervisor is draining",
            );
            self.prepared_outbound_supervisor.state_changed.notify_one();
            cleanup.shared.wait_for_cleanup().await;
            return Err(RvoipError::AdmissionRejected(
                "outbound preparation supervisor is draining",
            ));
        }
        Ok(PreparedOutboundConnection {
            orchestrator: self
                .self_weak
                .get()
                .cloned()
                .expect("orchestrator self reference is initialized"),
            supervisor,
            supervisor_state_changed: Arc::clone(&self.prepared_outbound_supervisor.state_changed),
            cleanup,
            handle: Some(handle),
            session_id,
            participant_id,
        })
    }

    fn outbound_transport_for(&self, request: &OriginateRequest) -> Result<Transport> {
        // P6 — caller-selected transport takes precedence; fall back to the
        // v0 single-adapter behavior for source compatibility.
        match request.transport {
            Some(transport) => Ok(transport),
            None => self.adapters.iter().next().map(|entry| *entry.key()).ok_or(
                RvoipError::NotImplemented(
                    "no adapter registered — register one before originating",
                ),
            ),
        }
    }

    async fn originate_connection_legacy(
        &self,
        request: OriginateRequest,
        transport: Transport,
        adapter: Arc<dyn ConnectionAdapter>,
    ) -> Result<ConnectionHandle> {
        let session_id = request.session_id.clone();
        let participant_id = request.participant_id.clone();
        self.bind_connection_to_session_probe(&session_id)?;
        let mut handle = adapter.originate(request).await?;
        handle.clear_outbound_activation();
        let connection_id = handle.connection.id.clone();
        if handle.connection.transport != transport
            || handle.connection.direction != Direction::Outbound
        {
            self.retire_untracked_connection_id(&connection_id);
            self.cleanup_failed_adapter_route(
                Arc::clone(&adapter),
                transport,
                &connection_id,
                "originated connection transport or direction mismatch",
            )
            .await;
            return Err(RvoipError::AdmissionRejected(
                "originated connection transport or direction mismatch",
            ));
        }
        if !adapter.is_connection_live(&connection_id) {
            self.retire_untracked_connection_id(&connection_id);
            self.cleanup_failed_adapter_route(
                Arc::clone(&adapter),
                transport,
                &connection_id,
                "outbound route ended before lifecycle claim",
            )
            .await;
            return Err(RvoipError::ConnectionNotFound(connection_id));
        }
        let lifecycle = match self.claim_outbound_connection(&connection_id, transport) {
            Ok(lifecycle) => lifecycle,
            Err(error) => {
                self.cleanup_failed_adapter_route(
                    Arc::clone(&adapter),
                    transport,
                    &connection_id,
                    "outbound connection ID claim failed",
                )
                .await;
                return Err(error);
            }
        };
        if !adapter.is_connection_live(&connection_id) {
            self.rollback_ticketed_connection(&lifecycle).await;
            self.cleanup_failed_adapter_route(
                Arc::clone(&adapter),
                transport,
                &connection_id,
                "outbound route ended before lifecycle commit",
            )
            .await;
            return Err(RvoipError::ConnectionNotFound(connection_id));
        }
        let binding = match self.commit_outbound_connection(
            &lifecycle,
            transport,
            &session_id,
            participant_id,
        ) {
            Ok(binding) => binding,
            Err(error) => {
                self.rollback_ticketed_connection(&lifecycle).await;
                self.cleanup_failed_adapter_route(
                    Arc::clone(&adapter),
                    transport,
                    &connection_id,
                    "outbound lifecycle commit failed",
                )
                .await;
                return Err(error);
            }
        };
        self.report_grace_rejoined(&binding);
        if self.session_of(&connection_id).as_ref() != Some(&session_id) {
            self.rollback_connection_session_binding(&binding);
            let rolled_back = self.rollback_ticketed_connection(&lifecycle).await;
            self.cleanup_failed_adapter_route(
                Arc::clone(&adapter),
                transport,
                &connection_id,
                "outbound session ended during lifecycle commit",
            )
            .await;
            if rolled_back {
                self.emit_core_connection_failure(
                    connection_id.clone(),
                    transport,
                    "outbound session ended during lifecycle commit".into(),
                )
                .await;
            }
            return Err(RvoipError::InvalidState(
                "outbound session ended during lifecycle commit",
            ));
        }
        let activation = match adapter
            .activate_outbound_with_receipt(connection_id.clone())
            .await
        {
            Ok(activation) => activation,
            Err(error) => {
                self.rollback_connection_session_binding(&binding);
                let rolled_back = self.rollback_ticketed_connection(&lifecycle).await;
                self.cleanup_failed_adapter_route(
                    Arc::clone(&adapter),
                    transport,
                    &connection_id,
                    "outbound activation failed",
                )
                .await;
                if rolled_back {
                    self.emit_core_connection_failure(
                        connection_id.clone(),
                        transport,
                        "outbound activation failed".into(),
                    )
                    .await;
                }
                return Err(error);
            }
        };
        if !adapter.is_connection_live(&connection_id)
            || self
                .validate_connection_lifecycles(std::slice::from_ref(&lifecycle))
                .is_err()
            || self.session_of(&connection_id).as_ref() != Some(&session_id)
        {
            self.rollback_connection_session_binding(&binding);
            let rolled_back = self.rollback_ticketed_connection(&lifecycle).await;
            self.cleanup_failed_adapter_route(
                Arc::clone(&adapter),
                transport,
                &connection_id,
                "outbound route ended during activation",
            )
            .await;
            if rolled_back {
                self.emit_core_connection_failure(
                    connection_id.clone(),
                    transport,
                    "outbound route ended during activation".into(),
                )
                .await;
            }
            return Err(RvoipError::ConnectionNotFound(connection_id));
        }

        // Legacy activation can await external I/O just like prepared
        // activation. If the authoritative receiver disappears during that
        // await, no activation receipt or operational handle may escape.
        if let Err(error) = self.ensure_operational_event_stream_healthy() {
            self.rollback_connection_session_binding(&binding);
            let rolled_back = self.rollback_ticketed_connection(&lifecycle).await;
            self.cleanup_failed_adapter_route(
                Arc::clone(&adapter),
                transport,
                &connection_id,
                "operational event stream lost during outbound activation",
            )
            .await;
            if rolled_back {
                self.emit_core_connection_failure(
                    connection_id,
                    transport,
                    "operational event stream lost during outbound activation".into(),
                )
                .await;
            }
            return Err(error);
        }
        handle.attach_outbound_activation(activation);
        Ok(handle)
    }

    /// P6 — ergonomic wrapper that sets `request.transport = Some(transport)`
    /// before dispatch. Equivalent to mutating the field directly.
    pub async fn originate_connection_via(
        &self,
        transport: Transport,
        mut request: OriginateRequest,
    ) -> Result<ConnectionHandle> {
        request.transport = Some(transport);
        self.originate_connection(request).await
    }

    pub async fn end_connection(
        &self,
        connection_id: ConnectionId,
        reason: EndReason,
    ) -> Result<()> {
        let adapter = self.adapter_for_cleanup(&connection_id)?;
        let request = ConnectionEndRequestGuard::begin(self, connection_id.clone());
        let result = adapter.end(connection_id, reason).await;
        request.answered(result.is_ok());
        result
    }

    /// Record how far an `end_connection` got. An accepted end stays
    /// accepted; a Connection that is already gone needs no record.
    fn note_end_request(&self, connection_id: &ConnectionId, request: ConnectionEndRequest) {
        if let Some(mut entry) = self.connections.get_mut(connection_id) {
            if entry.end_request != ConnectionEndRequest::Accepted {
                entry.end_request = request;
            }
        }
    }

    pub async fn hold(&self, connection_id: ConnectionId) -> Result<()> {
        let adapter = self.adapter_for(&connection_id)?;
        adapter.hold(connection_id).await
    }

    pub async fn resume(&self, connection_id: ConnectionId) -> Result<()> {
        let adapter = self.adapter_for(&connection_id)?;
        adapter.resume(connection_id).await
    }

    /// Await one matching stream on the exact currently registered Connection
    /// lifecycle generation.
    ///
    /// Signaling can be connected before a stream is registered; registration
    /// can precede `MediaStream::source_ready`; and bidirectional readiness
    /// additionally requires a live outbound sender. This method makes those
    /// states explicit, delegates efficient waiting to the adapter when
    /// available, and revalidates the captured lifecycle before returning.
    /// It spawns no detached task and remains safe while the runtime drains.
    pub async fn wait_for_stream(
        &self,
        connection_id: ConnectionId,
        selector: StreamSelector,
        deadline: tokio::time::Instant,
        cancellation: CancellationToken,
    ) -> std::result::Result<Arc<dyn crate::stream::MediaStream>, StreamWaitError> {
        let (lifecycle, transport) = self.capture_stream_wait_context(&connection_id)?;
        let adapter = self
            .adapter(transport)
            .map_err(|_| StreamWaitError::AdapterUnavailable)?;
        if !adapter.is_connection_live(&connection_id) {
            self.validate_stream_wait_lifecycle(&lifecycle)?;
            return Err(StreamWaitError::AdapterUnavailable);
        }

        let result = adapter
            .wait_for_stream(connection_id.clone(), selector, deadline, cancellation)
            .await;

        self.validate_stream_wait_lifecycle(&lifecycle)?;

        if !adapter.is_connection_live(&connection_id) {
            return Err(StreamWaitError::AdapterUnavailable);
        }
        result
    }

    /// Submit a transfer command to the owning adapter.
    ///
    /// `Ok(())` confirms command submission, not target completion. Subscribe
    /// to [`Event::ConnectionTransferStatus`] (or the authoritative operational
    /// stream) for asynchronous protocol progress and final outcomes.
    #[instrument(skip(self), fields(connection_id = %connection_id, target = ?target))]
    pub async fn transfer_connection(
        &self,
        connection_id: ConnectionId,
        target: TransferTarget,
    ) -> Result<()> {
        self.transfer_connection_inner(connection_id, None, target)
            .await
    }

    /// Submit a transfer command with an exact application-owned attempt ID.
    ///
    /// Adapters that support correlated protocol status echo `attempt_id` in
    /// their asynchronous transfer updates. The authoritative operational
    /// stream carries it on both submission and status events.
    #[instrument(
        skip(self, attempt_id),
        fields(connection_id = %connection_id, attempt_id_present = true, target = ?target)
    )]
    pub async fn transfer_connection_with_attempt(
        &self,
        connection_id: ConnectionId,
        attempt_id: TransferAttemptId,
        target: TransferTarget,
    ) -> Result<()> {
        self.transfer_connection_inner(connection_id, Some(attempt_id), target)
            .await
    }

    async fn transfer_connection_inner(
        &self,
        connection_id: ConnectionId,
        attempt_id: Option<TransferAttemptId>,
        target: TransferTarget,
    ) -> Result<()> {
        let adapter = self.adapter_for(&connection_id)?;
        let transport = self.connection_transport(&connection_id)?;
        let has_authoritative_stream = self.operational_event_stream.get().is_some();
        let result = if let Some(attempt_id) = attempt_id.as_ref() {
            adapter
                .transfer_with_attempt(connection_id.clone(), attempt_id.clone(), target.clone())
                .await
        } else {
            adapter
                .transfer(connection_id.clone(), target.clone())
                .await
        };
        if has_authoritative_stream {
            // Never hold the ordering lock across an adapter await: an
            // adapter may need its terminal event loop to make progress
            // before the command future resolves.
            let _operational_order = self.operational_event_order.lock().await;
            let at = Utc::now();
            let outcome = if result.is_ok() {
                OperationalTransferOutcome::Submitted
            } else {
                OperationalTransferOutcome::Failed
            };
            let emitted = self
                .emit_operational(
                    connection_id.clone(),
                    transport,
                    at,
                    OperationalEventKind::Transfer {
                        attempt_id,
                        target: OperationalTransferTarget::from(&target),
                        outcome,
                    },
                )
                .await;
            if !emitted {
                return Err(RvoipError::InvalidState(
                    "authoritative operational event stream is degraded",
                ));
            }
            if result.is_ok() {
                self.emit(Event::ConnectionTransferred {
                    connection_id,
                    target,
                    at,
                });
            }
        }
        result
    }

    pub async fn send_dtmf(
        &self,
        connection_id: ConnectionId,
        digits: &str,
        duration_ms: u32,
    ) -> Result<()> {
        let adapter = self.adapter_for(&connection_id)?;
        adapter.send_dtmf(connection_id, digits, duration_ms).await
    }

    /// Legacy name retained for compatibility — alias of
    /// [`Self::send_message_to_connection`].
    pub async fn send_message(&self, connection_id: ConnectionId, message: Message) -> Result<()> {
        self.send_message_to_connection(connection_id, message)
            .await
    }

    /// P4 — send a Message to a single Connection (single-substrate hop).
    /// Persists the Message in the configured `MessageStore`, dispatches
    /// to the adapter, emits `MessageSent` then `MessageDelivered`.
    pub async fn send_message_to_connection(
        &self,
        connection_id: ConnectionId,
        message: Message,
    ) -> Result<()> {
        Self::validate_inline_body(&message)?;
        let adapter = self.adapter_for(&connection_id)?;
        let msg_id = message.id.clone();
        let cid = message.conversation_id.clone();
        self.config.message_store.put(message.clone()).await?;
        // Only releasing the Conversation retires its id. See
        // `delete_conversation_messages` for why this follows the write.
        if cid.lifecycle_retired() {
            self.discard_late_message(&cid, &msg_id).await;
            return Err(RvoipError::ConversationNotFound(cid));
        }
        adapter.send_message(connection_id, message).await?;
        self.emit(Event::MessageSent {
            message_id: msg_id.clone(),
            conversation_id: cid,
            at: Utc::now(),
        });
        self.emit(Event::MessageDelivered {
            message_id: msg_id,
            at: Utc::now(),
        });
        Ok(())
    }

    pub async fn send_data_message(
        &self,
        connection_id: ConnectionId,
        message: DataMessage,
    ) -> Result<()> {
        self.send_data_message_to_connection(connection_id, message)
            .await
    }

    pub async fn send_data_message_to_connection(
        &self,
        connection_id: ConnectionId,
        message: DataMessage,
    ) -> Result<()> {
        message
            .validate()
            .map_err(|error| RvoipError::Adapter(format!("invalid data message: {error}")))?;
        let adapter = self.adapter_for(&connection_id)?;
        adapter.send_data_message(connection_id, message).await
    }

    /// P4 — fan-out a Message to every active Connection across every
    /// active Session within a Conversation. Persists once; emits
    /// `MessageSent` once + `MessageDelivered` per successful per-leg
    /// dispatch. Per-leg adapter errors are logged at `warn` and do
    /// not abort the fan-out.
    pub async fn send_message_to_conversation(
        &self,
        conversation_id: ConversationId,
        message: Message,
    ) -> Result<MessageId> {
        Self::validate_inline_body(&message)?;
        let conv_arc = self
            .conversations
            .get(&conversation_id)
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| RvoipError::ConversationNotFound(conversation_id.clone()))?;

        let session_ids: Vec<SessionId> = {
            let conv = conv_arc.read().expect("conv lock poisoned");
            if conv.state != ConversationState::Open {
                return Err(RvoipError::InvalidState(
                    "send_message_to_conversation: conversation not Open",
                ));
            }
            conv.sessions.clone()
        };

        // Collect (connection_id, transport) snapshots for active Sessions.
        let mut legs: Vec<ConnectionId> = Vec::new();
        for sid in &session_ids {
            if let Some(sess_arc) = self.sessions.get(sid).map(|e| Arc::clone(e.value())) {
                let sess = sess_arc.read().expect("sess lock poisoned");
                if sess.state == SessionState::Active {
                    for cref in sess.connections.keys() {
                        legs.push(cref.clone());
                    }
                }
            }
        }

        let msg_id = message.id.clone();
        self.config.message_store.put(message.clone()).await?;
        self.emit(Event::MessageSent {
            message_id: msg_id.clone(),
            conversation_id,
            at: Utc::now(),
        });

        for connection_id in legs {
            match self.adapter_for(&connection_id) {
                Ok(adapter) => {
                    if let Err(e) = adapter
                        .send_message(connection_id.clone(), message.clone())
                        .await
                    {
                        warn!(?connection_id, error=%e, "per-leg send_message failed");
                        continue;
                    }
                    self.emit(Event::MessageDelivered {
                        message_id: msg_id.clone(),
                        at: Utc::now(),
                    });
                }
                Err(e) => warn!(?connection_id, error=%e, "no adapter for leg"),
            }
        }
        Ok(msg_id)
    }

    /// P4 — paginated history.
    pub async fn list_messages(
        &self,
        conversation_id: ConversationId,
        filter: crate::store::MessageFilter,
        page: Option<crate::store::PageCursor>,
    ) -> Result<crate::store::MessagePage> {
        self.config
            .message_store
            .list(&conversation_id, filter, page)
            .await
    }

    /// Delete a released Conversation's messages from the message store.
    ///
    /// Call this after [`Self::release_closed_conversation`]. It is refused
    /// with `InvalidState` while the Orchestrator still holds the
    /// Conversation. A message that is still being stored when the
    /// Conversation is released cannot come back after this: each writer
    /// looks for the Conversation again once its write is done, and deletes
    /// the one message it wrote when the Conversation is gone.
    ///
    /// Releasing a Conversation never deletes its messages, so leave this out
    /// to keep the history. A store that does not implement
    /// [`MessageStore::delete_conversation`](crate::store::MessageStore::delete_conversation)
    /// and [`MessageStore::delete_message`](crate::store::MessageStore::delete_message)
    /// keeps it in any case.
    pub async fn delete_conversation_messages(&self, id: &ConversationId) -> Result<()> {
        if self.conversations.contains_key(id) {
            return Err(RvoipError::InvalidState(
                "conversation messages can be deleted only after the conversation is released",
            ));
        }
        self.config.message_store.delete_conversation(id).await
    }

    /// Undo one message write that finished after its Conversation was
    /// released. Earlier messages stay: deleting them is the application's
    /// decision.
    async fn discard_late_message(&self, id: &ConversationId, message_id: &MessageId) {
        debug!(conversation_id = %id, "message stored after its conversation was released; discarding");
        if let Err(error) = self
            .config
            .message_store
            .delete_message(id, message_id)
            .await
        {
            warn!(conversation_id = %id, %error, "failed to discard a late conversation message");
        }
    }

    /// P4 — record a read receipt + emit `MessageRead`.
    pub async fn mark_message_read(
        &self,
        message_id: crate::ids::MessageId,
        by_participant: ParticipantId,
    ) -> Result<()> {
        self.config
            .message_store
            .mark_read(&message_id, &by_participant)
            .await?;
        self.emit(Event::MessageRead {
            message_id,
            at: Utc::now(),
        });
        Ok(())
    }

    /// P9 — record a per-tenant usage unit. Emits `UsageRecord` on
    /// the bus so downstream billing pipelines can aggregate.
    pub fn record_usage(&self, tenant_id: TenantId, kind: crate::events::UsageKind, units: u64) {
        self.emit(Event::UsageRecord {
            tenant_id,
            kind,
            units,
            at: Utc::now(),
        });
    }

    /// P9 — registrar adapters call this once they observe a
    /// registration refresh.
    pub fn notify_registration_heartbeat(&self, aor: impl Into<String>) {
        self.emit(Event::RegistrationHeartbeat {
            aor: aor.into(),
            at: Utc::now(),
        });
    }

    /// P9 — registrar adapters call this when registration state
    /// changes (registered / expired / unregistered / contact-changed).
    pub fn notify_registration_changed(&self, aor: impl Into<String>) {
        self.emit(Event::RegistrationChanged {
            aor: aor.into(),
            at: Utc::now(),
        });
    }

    /// P8 — emit an `ActiveSpeakerChanged` advisory. Called by the
    /// UCTP adapter when audio-level extension data shows a new
    /// dominant speaker. The Orchestrator just forwards on the bus;
    /// there's no routing-side change because the multi-party fanout
    /// is publisher-driven (subscribers always receive their
    /// subscribed publishers regardless of who's loudest).
    pub fn notify_active_speaker(
        &self,
        session_id: SessionId,
        connection_id: ConnectionId,
        audio_level_dbov: i8,
    ) {
        self.emit(Event::ActiveSpeakerChanged {
            session_id,
            connection_id,
            audio_level_dbov,
            at: Utc::now(),
        });
    }

    // --- P7 step-up auth ------------------------------------------------

    /// Request a step-up to a higher IdentityAssurance level on an
    /// existing Connection. P12.6 wires the full round-trip:
    ///
    /// 1. Dispatches an `identity.step-up-request` envelope through the
    ///    Connection's adapter (`ConnectionAdapter::send_step_up_request`).
    ///    UCTP-family adapters serialize the envelope per
    ///    CONVERSATION_PROTOCOL.md §5.8; non-UCTP adapters
    ///    (SIP / WebRTC) return `NotImplemented`.
    /// 2. Emits [`Event::IdentityStepUpRequested`] so the consumer
    ///    sees the request reached the wire.
    /// 3. When the peer's `identity.step-up-response` arrives, the
    ///    adapter forwards it as `AdapterEvent::StepUpResponse`; the
    ///    orchestrator re-emits it as
    ///    [`Event::IdentityStepUpResponseReceived`]. The consumer
    ///    resolves the `(method, credential)` pair to a
    ///    [`crate::identity::Credential`] and calls
    ///    [`Self::complete_step_up`] to finalize the assurance change.
    pub async fn request_step_up(
        &self,
        connection_id: ConnectionId,
        required: crate::capability::IdentityAssuranceRequirement,
    ) -> Result<()> {
        let adapter = self.adapter_for(&connection_id)?;
        adapter
            .send_step_up_request(connection_id.clone(), required.clone(), Vec::new(), None)
            .await?;
        self.emit(Event::IdentityStepUpRequested {
            connection_id,
            required,
            at: Utc::now(),
        });
        Ok(())
    }

    /// P7 — accept a step-up credential and emit
    /// `IdentityAssuranceChanged`.
    pub async fn complete_step_up(
        &self,
        connection_id: ConnectionId,
        credential: crate::identity::Credential,
        provider: Arc<dyn crate::identity::IdentityProvider>,
    ) -> Result<crate::identity::IdentityAssurance> {
        let mut stepped_up = provider.authenticate_principal(credential).await?;
        if !principal_has_complete_owner(&stepped_up)
            || stepped_up.expires_at.is_none()
            || stepped_up.is_expired()
            || !principal_scopes_match_assurance(&stepped_up)
        {
            return Err(RvoipError::AdmissionRejected(
                "step-up credential did not produce a complete bounded principal",
            ));
        }
        let assurance = {
            let _registry = self
                .connection_registry_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut entry = self
                .connections
                .get_mut(&connection_id)
                .ok_or_else(|| RvoipError::ConnectionNotFound(connection_id.clone()))?;
            let current = entry
                .principal
                .as_ref()
                .ok_or(RvoipError::AdmissionRejected(
                    "step-up requires an authenticated connection owner",
                ))?;
            if current.is_expired()
                || !principal_has_complete_owner(current)
                || !current.has_same_owner(&stepped_up)
            {
                return Err(RvoipError::AdmissionRejected(
                    "step-up credential does not belong to the connection owner",
                ));
            }
            let credential_expiry = stepped_up
                .expires_at
                .expect("complete step-up principals have a finite expiry");
            stepped_up.expires_at = Some(
                current
                    .expires_at
                    .map_or(credential_expiry, |current| current.min(credential_expiry)),
            );
            let assurance = stepped_up.assurance.clone();
            let identity_id = crate::ids::IdentityId::from_string(stepped_up.subject.clone());
            entry.principal = Some(stepped_up);
            drop(entry);
            self.emit(Event::IdentityAssuranceChanged {
                connection_id,
                identity_id: Some(identity_id),
                at: Utc::now(),
            });
            assurance
        };
        Ok(assurance)
    }

    // --- P5 provider registration ---------------------------------------

    pub fn register_asr_provider(
        &self,
        name: impl Into<String>,
        provider: Arc<dyn crate::harness::AsrProvider>,
    ) {
        self.asr_providers.insert(name.into(), provider);
    }
    pub fn register_tts_provider(
        &self,
        name: impl Into<String>,
        provider: Arc<dyn crate::harness::TtsProvider>,
    ) {
        self.tts_providers.insert(name.into(), provider);
    }
    pub fn register_dialog_provider(
        &self,
        name: impl Into<String>,
        provider: Arc<dyn crate::harness::DialogProvider>,
    ) {
        self.dialog_providers.insert(name.into(), provider);
    }
    pub fn register_recording_sink(
        &self,
        name: impl Into<String>,
        sink: Arc<dyn crate::harness::RecordingSink>,
    ) {
        self.recording_sinks.insert(name.into(), sink);
    }

    // --- conferencing ----------------------------------------------------

    /// Open a conference mixing at `mix_rate_hz`.
    ///
    /// The rate is the conference's own; members on other clock rates are
    /// converted at join. 8 kHz suits an all-telephony conference and costs
    /// nothing to convert; pick the highest rate a member will use when
    /// wideband participants are expected, since upsampling after the mix
    /// cannot restore what downsampling before it discarded.
    #[must_use]
    pub fn conference_create(&self, mix_rate_hz: u32) -> crate::conference::ConferenceId {
        let id = crate::conference::ConferenceId::new();
        self.conferences.insert(
            id.clone(),
            Arc::new(crate::conference::Conference::start(mix_rate_hz)),
        );
        id
    }

    /// Add a live connection to a conference.
    ///
    /// The connection's own negotiated codec is used in both directions, so
    /// a member never has to renegotiate to join. Joining twice is refused
    /// rather than silently doubling that member's voice in the mix.
    ///
    /// # Errors
    ///
    /// Returns an error when the conference or connection is unknown, when
    /// the connection has no audio stream yet, when the member is already
    /// present, or when its codec cannot be constructed.
    pub async fn conference_join(
        &self,
        conference_id: &crate::conference::ConferenceId,
        connection_id: ConnectionId,
    ) -> Result<()> {
        let conference = self
            .conferences
            .get(conference_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or(RvoipError::AdmissionRejected("conference not found"))?;
        if conference.members.lock().await.contains_key(&connection_id) {
            return Err(RvoipError::AdmissionRejected(
                "connection is already a conference member",
            ));
        }

        // Outbound first: a member we cannot speak to is not a member, and
        // discovering that after installing the inbound tap would leave the
        // tap to clean up.
        let adapter = self.adapter_for(&connection_id)?;
        let streams = adapter.streams(connection_id.clone()).await?;
        let audio = streams
            .into_iter()
            .find(|stream| stream.kind() == crate::stream::StreamKind::Audio)
            .ok_or(RvoipError::AdmissionRejected(
                "conference member has no audio stream",
            ))?;
        let codec = audio.codec();
        let outbound = audio.try_frames_out()?;

        let (route, inbound) = self
            .media_tap_for_connection(
                connection_id.clone(),
                crate::conference::MEMBER_TAP_CAPACITY,
            )
            .await?;
        // The member owns its tap, so leaving the conference tears the route
        // down rather than leaving it feeding a receiver nobody reads.
        let member = crate::conference::build_member(
            connection_id.clone(),
            inbound,
            outbound,
            codec,
            conference.mix_rate_hz,
            Some(Box::new(route)),
        )?;
        conference
            .members
            .lock()
            .await
            .insert(connection_id, member);
        Ok(())
    }

    /// Remove a connection from a conference.
    ///
    /// # Errors
    ///
    /// Returns an error when the conference is unknown. Removing a
    /// connection that is not a member succeeds: absence is the requested
    /// end state either way.
    pub async fn conference_leave(
        &self,
        conference_id: &crate::conference::ConferenceId,
        connection_id: &ConnectionId,
    ) -> Result<()> {
        let conference = self
            .conferences
            .get(conference_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or(RvoipError::AdmissionRejected("conference not found"))?;
        conference.members.lock().await.remove(connection_id);
        Ok(())
    }

    /// End a conference and release every member.
    ///
    /// Members' own connections are left alone: leaving a conference is not
    /// hanging up, and a caller may well be transferred elsewhere next.
    ///
    /// # Errors
    ///
    /// Returns an error when the conference is unknown.
    pub async fn conference_end(
        &self,
        conference_id: &crate::conference::ConferenceId,
    ) -> Result<()> {
        let (_, conference) = self
            .conferences
            .remove(conference_id)
            .ok_or(RvoipError::AdmissionRejected("conference not found"))?;
        conference.members.lock().await.clear();
        Ok(())
    }

    /// Set whether a member's voice enters the conference mix.
    ///
    /// A member who hears without contributing is a supervisor monitoring
    /// the call. Silencing at the mixer keeps that invisible to the rest of
    /// the conference, which is what monitoring means.
    ///
    /// # Errors
    ///
    /// Returns an error when the conference or the member is unknown.
    pub async fn conference_set_contribution(
        &self,
        conference_id: &crate::conference::ConferenceId,
        connection_id: &ConnectionId,
        contributes: bool,
    ) -> Result<()> {
        let conference = self
            .conferences
            .get(conference_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or(RvoipError::AdmissionRejected("conference not found"))?;
        let mut members = conference.members.lock().await;
        let member = members
            .get_mut(connection_id)
            .ok_or(RvoipError::AdmissionRejected("connection is not a member"))?;
        member.contributes = contributes;
        Ok(())
    }

    /// The connections currently mixed into a conference.
    ///
    /// # Errors
    ///
    /// Returns an error when the conference is unknown.
    pub async fn conference_members(
        &self,
        conference_id: &crate::conference::ConferenceId,
    ) -> Result<Vec<ConnectionId>> {
        let conference = self
            .conferences
            .get(conference_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or(RvoipError::AdmissionRejected("conference not found"))?;
        let members = conference.members.lock().await;
        Ok(members
            .iter()
            .filter(|(_, member)| !member.broadcast_tap)
            .map(|(id, _)| id.clone())
            .collect())
    }

    /// Feed a broadcast publisher from a conference's mix.
    ///
    /// The composition of a mixed broadcast: the conference mixer is the one
    /// source, and the publisher receives the full mix (every contributing
    /// member) encoded in [`BroadcastPublisher::codec`], resampled from the
    /// conference rate when they differ. The tap contributes nothing and is
    /// not listed by [`Self::conference_members`], so members cannot tell it
    /// is there. For a single Connection's audio, attach the
    /// publisher to that Connection's media graph instead.
    ///
    /// # Errors
    ///
    /// Returns an error when the conference is unknown, the publisher's frame
    /// input is already closed, or its codec cannot be built.
    ///
    /// [`BroadcastPublisher::codec`]: crate::broadcast::BroadcastPublisher::codec
    pub async fn conference_attach_broadcast_publisher(
        &self,
        conference_id: &crate::conference::ConferenceId,
        publisher: Arc<dyn crate::broadcast::BroadcastPublisher>,
    ) -> Result<crate::conference::ConferenceBroadcast> {
        let conference = self
            .conferences
            .get(conference_id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or(RvoipError::AdmissionRejected("conference not found"))?;
        let outbound = publisher.frames_out();
        if outbound.is_closed() {
            return Err(RvoipError::InvalidState(
                "broadcast publisher frame input is closed",
            ));
        }
        // The tap never speaks. Its inbound sender lives in the member's tap
        // slot so the receiver stays open (and empty) for the member's life.
        let (silence, inbound) = tokio::sync::mpsc::channel(1);
        let tap_id = ConnectionId::new();
        let mut member = crate::conference::build_member(
            tap_id.clone(),
            inbound,
            outbound,
            publisher.codec(),
            conference.mix_rate_hz,
            Some(Box::new(silence)),
        )?;
        member.contributes = false;
        member.broadcast_tap = true;
        conference
            .members
            .lock()
            .await
            .insert(tap_id.clone(), member);
        Ok(crate::conference::ConferenceBroadcast::new(
            conference_id.clone(),
            tap_id,
            publisher,
            &conference.members,
        ))
    }

    /// Register a factory that opens one sink per recording.
    ///
    /// Prefer this over [`Self::register_recording_sink`] whenever more than
    /// one recording can be in flight at a time: a shared sink receives
    /// every concurrent recording's frames and is closed by whichever one
    /// stops first. A factory registered under a name takes precedence over
    /// a plain sink registered under the same name.
    pub fn register_recording_sink_factory(
        &self,
        name: impl Into<String>,
        factory: Arc<dyn crate::harness::RecordingSinkFactory>,
    ) {
        self.recording_sink_factories.insert(name.into(), factory);
    }

    // --- P5 recording / transcription -----------------------------------

    /// P5 — start recording the audio MediaStream of a Connection (or
    /// of every Connection in a Session) into a registered
    /// RecordingSink. Returns the `RecordingId` for stop/pause/resume.
    pub async fn start_recording(
        self: &Arc<Self>,
        target: crate::commands::RecordingTarget,
        sink_name: impl Into<String>,
    ) -> Result<crate::ids::RecordingId> {
        use crate::commands::RecordingTarget;
        let sink_name = sink_name.into();
        // Resolve which source is registered now, so an unregistered name
        // still fails before any tap or quota work. The sink itself is
        // opened once this recording has an identity to name it by.
        let sink_factory = self
            .recording_sink_factories
            .get(&sink_name)
            .map(|e| Arc::clone(e.value()));
        let shared_sink = self
            .recording_sinks
            .get(&sink_name)
            .map(|e| Arc::clone(e.value()));
        if sink_factory.is_none() && shared_sink.is_none() {
            return Err(RvoipError::AdmissionRejected(
                "recording sink not registered",
            ));
        }

        // The Session this recording belongs to, for vCon linkage.
        let recording_session = match &target {
            RecordingTarget::Connection(c) => self.session_of(c),
            RecordingTarget::Session(sid) => Some(sid.clone()),
        };
        // A Session recording also covers Connections that join later.
        let covered_session = match &target {
            RecordingTarget::Connection(_) => None,
            RecordingTarget::Session(sid) => Some(sid.clone()),
        };
        // Resolve target → list of Connections to tap. The Session is let go
        // before the Conversation is asked for its tenant: closing a
        // Conversation takes the two in the other order.
        let (conns, tenant_id) = match target {
            RecordingTarget::Connection(c) => {
                let tid = self.tenant_of_connection(&c);
                (vec![c], tid)
            }
            RecordingTarget::Session(sid) => {
                let (cs, conversation_id) = self
                    .sessions
                    .get(&sid)
                    .map(|e| {
                        let s = e.value().read().expect("sess lock poisoned");
                        (
                            s.connections.keys().cloned().collect::<Vec<_>>(),
                            s.conversation_id.clone(),
                        )
                    })
                    .ok_or_else(|| RvoipError::SessionNotFound(sid))?;
                (cs, self.tenant_of_conversation(&conversation_id))
            }
        };
        if conns.is_empty() {
            return Err(RvoipError::AdmissionRejected(
                "recording target has no Connections",
            ));
        }
        for connection_id in &conns {
            let _ = self.adapter_for(connection_id)?;
        }
        let lifecycle_tickets = self.capture_connection_lifecycles(&conns)?;

        // V2.B — per-tenant Semaphore admission. When the tenant has
        // a `max_concurrent_recordings` quota, the semaphore was
        // provisioned in `set_tenant_quotas`. `try_acquire_owned`
        // returns the permit directly (no shard contention); the
        // permit is stored in `RecordingHandle._permit` and released
        // by Drop when the handle is removed.
        let permit = if let Some(ref tid) = tenant_id {
            // Serialize reservation with quota validation and replacement.
            let _update = self
                .tenant_quota_update_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.recording_sems
                .get(tid)
                .map(|s| Arc::clone(s.value()))
                .and_then(|sem| match sem.try_acquire_owned() {
                    Ok(p) => Some(Ok(p)),
                    Err(_) => Some(Err(RvoipError::AdmissionRejected(
                        "tenant max_concurrent_recordings exceeded",
                    ))),
                })
                .transpose()?
        } else {
            None
        };

        let rid = crate::ids::RecordingId::new();
        // A factory yields a sink owned by this recording alone; a plain
        // registered sink is shared with every other recording using the
        // same name, which is why the factory takes precedence.
        let sink = match sink_factory {
            Some(factory) => factory.open(&rid).await?,
            None => shared_sink.expect("a sink or factory was resolved above"),
        };
        let pause = RecordingPause::new();
        // One RecordingFailed per recording for write loss, however many
        // per-Connection pumps share the sink.
        let write_failed = Arc::new(AtomicBool::new(false));
        let connection_ids = conns.clone();
        let mut covered = HashSet::new();
        let mut media = MediaTapHandle::default();
        for connection_id in conns {
            let (route, receiver) = match self
                .recording_tap_for_connection(connection_id.clone(), 64)
                .await
            {
                Ok(tap) => tap,
                // Preserve the pre-graph API contract: recording admission
                // can reserve a quota slot before a transport publishes its
                // first audio stream. A Session recording retries the
                // Connection when it is next bound to the Session or reports
                // Connected; a stream published later than that (for
                // example by a re-INVITE) is not attached. Stop and restart
                // the recording to attach it.
                Err(RvoipError::AdmissionRejected("no audio stream")) => continue,
                Err(error) => return Err(error),
            };
            let task = self.spawn_recording_pump(
                rid.clone(),
                receiver,
                Arc::clone(&sink),
                Arc::clone(&pause),
                Arc::clone(&write_failed),
            );
            covered.insert(connection_id.clone());
            media.push_for(connection_id, route, task);
        }

        let statuses = media.statuses();
        if let Err(error) = self.validate_connection_lifecycles(&lifecycle_tickets) {
            media.stop_and_wait().await;
            let _ = sink.close().await;
            return Err(error);
        }
        let lifecycle_guards = self.lock_connection_lifecycles(&lifecycle_tickets)?;
        let tapped = covered.iter().cloned().collect::<Vec<_>>();
        let vcon_ref = self.session_vcon_ref(recording_session.as_ref());
        // V2.B — the permit (if any) is stored in the handle and drops
        // alongside it on stop_recording or terminal route cleanup.
        let _ = tenant_id;
        self.recordings.insert(
            rid.clone(),
            RecordingHandle {
                sink: Arc::clone(&sink),
                media,
                connection_ids: connection_ids.clone(),
                pause,
                write_failed,
                session_id: covered_session.clone(),
                covered: Arc::new(Mutex::new(covered)),
                _permit: permit,
                _observer: ObserverCount::new(if covered_session.is_some() {
                    &self.session_observers
                } else {
                    &self.connection_observers
                }),
                vcon_ref,
            },
        );
        if let Some(session_id) = recording_session {
            self.session_recordings
                .entry(session_id)
                .or_default()
                .push((rid.clone(), connection_ids.clone()));
            // Only Session-linked recordings keep provenance spans.
            self.recording_spans.entry(rid.clone()).or_default();
            for connection_id in &tapped {
                self.open_recording_span(&rid, connection_id);
            }
        }
        self.emit(Event::RecordingStarted {
            recording_id: rid.clone(),
            at: Utc::now(),
        });
        drop(lifecycle_guards);
        self.supervise_recording_routes(rid.clone(), statuses);
        if let Some(session_id) = covered_session {
            // A Connection bound while the taps above were being set up saw
            // no Session recording yet; cover it now.
            self.schedule_session_coverage(session_id, None);
        }
        Ok(rid)
    }

    /// Start a provenance span for a Session recording tapping
    /// `connection_id`, attributed to the Connection's current participant.
    /// A recording that is not Session-linked has no span list and gets no
    /// span.
    fn open_recording_span(
        &self,
        recording_id: &crate::ids::RecordingId,
        connection_id: &ConnectionId,
    ) {
        let Some(participant_id) = self.session_of(connection_id).and_then(|session_id| {
            self.sessions.get(&session_id).and_then(|entry| {
                entry
                    .value()
                    .read()
                    .expect("sess lock poisoned")
                    .connections
                    .get(connection_id)
                    .map(|connection| connection.participant_id.clone())
            })
        }) else {
            return;
        };
        let Some(mut spans) = self.recording_spans.get_mut(recording_id) else {
            return;
        };
        spans.push(RecordingTapSpan {
            connection_id: connection_id.clone(),
            participant_id,
            started_at: Utc::now(),
            ended_at: None,
        });
    }

    /// End the open provenance spans of a recording: those of
    /// `connection_id` only, or all of them.
    fn close_recording_spans(
        &self,
        recording_id: &crate::ids::RecordingId,
        connection_id: Option<&ConnectionId>,
    ) {
        Self::close_spans_in(&self.recording_spans, recording_id, connection_id);
    }

    fn close_spans_in(
        recording_spans: &DashMap<crate::ids::RecordingId, Vec<RecordingTapSpan>>,
        recording_id: &crate::ids::RecordingId,
        connection_id: Option<&ConnectionId>,
    ) {
        if let Some(mut spans) = recording_spans.get_mut(recording_id) {
            let now = Utc::now();
            for span in spans.iter_mut() {
                if span.ended_at.is_none()
                    && connection_id.is_none_or(|id| &span.connection_id == id)
                {
                    span.ended_at = Some(now);
                }
            }
        }
    }

    /// Spawn the task that writes one Connection's tapped frames into a
    /// recording's sink, honouring the strict pause fence.
    fn spawn_recording_pump(
        &self,
        recording_id: crate::ids::RecordingId,
        mut receiver: tokio::sync::mpsc::Receiver<crate::stream::MediaFrame>,
        sink: Arc<dyn crate::harness::RecordingSink>,
        pause: Arc<RecordingPause>,
        write_failed: Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<()> {
        let events = self.events.clone();
        let cross_crate_publisher = self.cross_crate_publisher.clone();
        let slot = pause.register_pump();
        tokio::spawn(async move {
            while let Some(frame) = receiver.recv().await {
                let Some(busy) = slot.enter() else {
                    // Paused: queued frames are dropped, not written later.
                    continue;
                };
                // The fast path first; a pending frame is awaited before the
                // next one is offered, so frames stay in order. Both run
                // inside the busy guard, so neither lands after a pause.
                let written = match sink.try_write_now(frame).into_result() {
                    Ok(result) => result,
                    Err(frame) => sink.write(frame).await,
                };
                drop(busy);
                if written.is_err() {
                    if !write_failed.swap(true, Ordering::AcqRel) {
                        let _ = Self::emit_to_channels(
                            &events,
                            cross_crate_publisher.as_deref(),
                            Event::RecordingFailed {
                                recording_id,
                                reason: RecordingFailure::SinkWriteFailed,
                                at: Utc::now(),
                            },
                        );
                    }
                    break;
                }
            }
        })
    }

    pub async fn stop_recording(
        &self,
        recording_id: crate::ids::RecordingId,
    ) -> Result<crate::harness::RecordingArtifact> {
        let (_, mut handle) = self
            .recordings
            .remove(&recording_id)
            .ok_or_else(|| RvoipError::AdmissionRejected("recording not found"))?;
        self.close_recording_spans(&recording_id, None);
        drop(handle._permit.take());
        let _ = handle.media.drain_and_wait().await;
        // V2.B — permit drops with the handle struct, releasing the
        // tenant's admission slot.
        let artifact = match handle.sink.close().await {
            Ok(artifact) => artifact,
            Err(error) => {
                self.emit(Event::RecordingFailed {
                    recording_id,
                    reason: RecordingFailure::SinkCloseFailed,
                    at: Utc::now(),
                });
                return Err(error);
            }
        };
        self.emit(Event::RecordingStopped {
            recording_id: recording_id.clone(),
            at: Utc::now(),
        });
        self.emit(Event::RecordingComplete {
            recording_id,
            sink: artifact.url.clone(),
            vcon_ref: handle.vcon_ref.take(),
            at: Utc::now(),
        });
        Ok(artifact)
    }

    /// P5 — pause a recording. No frame is written to the sink after this
    /// returns until [`Self::resume_recording`]: frames that arrive while
    /// paused, including any already queued for the recording, are dropped.
    ///
    /// The call waits (bounded) until every per-Connection pump has
    /// acknowledged the pause. A sink write that had already started when
    /// the pause was requested is allowed to finish first; if one does not
    /// finish within a few seconds the call returns anyway, and no later
    /// frame is written.
    pub async fn pause_recording(&self, id: crate::ids::RecordingId) -> Result<()> {
        let pause = self
            .recordings
            .get(&id)
            .map(|entry| Arc::clone(&entry.value().pause))
            .ok_or_else(|| RvoipError::AdmissionRejected("recording not found"))?;
        if !pause.pause().await {
            warn!(recording_id = %id, "recording pause acknowledgement timed out");
        }
        Ok(())
    }
    pub async fn resume_recording(&self, id: crate::ids::RecordingId) -> Result<()> {
        let entry = self
            .recordings
            .get(&id)
            .ok_or_else(|| RvoipError::AdmissionRejected("recording not found"))?;
        entry.value().pause.resume();
        Ok(())
    }

    /// P5 — start transcription. Pulls audio frames into the named
    /// AsrProvider; emits `TranscriptTurn` for each final result.
    ///
    /// Opens one ASR stream. For a
    /// [`RecordingTarget::Session`](crate::commands::RecordingTarget) that
    /// stream transcribes one Connection of the Session, and it ends when
    /// that Connection ends. To transcribe every member of a Session,
    /// including members that join later, use
    /// [`Self::start_session_transcription_per_member`].
    pub async fn start_transcription(
        self: &Arc<Self>,
        target: crate::commands::RecordingTarget,
        provider_ref: impl Into<String>,
    ) -> Result<crate::ids::TranscriptionId> {
        self.start_transcription_inner(target, provider_ref.into(), false, None)
            .await
    }

    /// Start a transcription that opens one ASR stream per Connection in the
    /// Session, including Connections that join it later. A member hanging
    /// up ends only its own stream; the transcription runs until it is
    /// stopped or the Session ends.
    ///
    /// Each stream is a separate provider stream, so provider usage grows
    /// with the number of members.
    pub async fn start_session_transcription_per_member(
        self: &Arc<Self>,
        session_id: SessionId,
        provider_ref: impl Into<String>,
    ) -> Result<crate::ids::TranscriptionId> {
        self.start_transcription_inner(
            crate::commands::RecordingTarget::Session(session_id),
            provider_ref.into(),
            true,
            None,
        )
        .await
    }

    /// Start a transcription that emits one
    /// [`Event::TranscriptSegment`](crate::events::Event::TranscriptSegment)
    /// per result, instead of `TranscriptTurn`, and that announces itself and
    /// ends with [`Event::TranscriptionStarted`](crate::events::Event::TranscriptionStarted),
    /// [`Event::TranscriptionLegEnded`](crate::events::Event::TranscriptionLegEnded)
    /// and [`Event::TranscriptionEnded`](crate::events::Event::TranscriptionEnded).
    /// Nothing is emitted for a start that returns an error.
    ///
    /// A `Connection` target is one leg, and the run ends when that leg
    /// ends: when its audio ends, or, if the leg fails, with that failure. A
    /// `Session` target has a leg for every member, including members that
    /// join later. A member hanging up ends only its own leg, and a leg that
    /// fails is reported on its own, so the run goes on. A Session run does
    /// not end when its last leg ends: it keeps running with no leg, and
    /// members who join later are covered, until it is stopped or drained.
    /// Every leg must belong to a Session, so a Connection outside one is
    /// refused.
    ///
    /// Each run has one kind of text event: a run started by the older
    /// starts emits only `TranscriptTurn`, and this method emits only
    /// `TranscriptSegment`.
    pub async fn start_transcription_with(
        self: &Arc<Self>,
        target: crate::commands::RecordingTarget,
        provider_ref: impl Into<String>,
        options: TranscriptionOptions,
    ) -> Result<crate::ids::TranscriptionId> {
        let per_member = matches!(target, crate::commands::RecordingTarget::Session(_));
        self.start_transcription_inner(target, provider_ref.into(), per_member, Some(options))
            .await
    }

    async fn start_transcription_inner(
        self: &Arc<Self>,
        target: crate::commands::RecordingTarget,
        provider_name: String,
        per_member: bool,
        segments: Option<TranscriptionOptions>,
    ) -> Result<crate::ids::TranscriptionId> {
        use crate::commands::RecordingTarget;
        let _admission = self.transcription_teardown_tasks.admit();
        if self.transcriptions_draining.load(Ordering::SeqCst) {
            return Err(RvoipError::InvalidState("transcriptions are draining"));
        }
        let provider = self
            .asr_providers
            .get(&provider_name)
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| RvoipError::AdmissionRejected("ASR provider not registered"))?;
        let (conns, covered_session) = match target {
            RecordingTarget::Connection(c) => (vec![c], None),
            // One stream on one member, as before per-member coverage.
            RecordingTarget::Session(sid) if !per_member => {
                let first = self
                    .sessions
                    .get(&sid)
                    .and_then(|e| {
                        e.value()
                            .read()
                            .expect("sess lock poisoned")
                            .connections
                            .keys()
                            .next()
                            .cloned()
                    })
                    .ok_or_else(|| RvoipError::SessionNotFound(sid))?;
                (vec![first], None)
            }
            RecordingTarget::Session(sid) => {
                let conns = self
                    .sessions
                    .get(&sid)
                    .map(|e| {
                        e.value()
                            .read()
                            .expect("sess lock poisoned")
                            .connections
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if conns.is_empty() {
                    return Err(RvoipError::SessionNotFound(sid));
                }
                (conns, Some(sid))
            }
        };
        for connection_id in &conns {
            let _ = self.adapter_for(connection_id)?;
        }
        // Every leg of a per-segment run needs its participant, so a refused
        // start opens nothing.
        let contexts = match segments.is_some() {
            true => Some(
                conns
                    .iter()
                    .map(|connection_id| {
                        self.leg_context(connection_id)
                            .ok_or(RvoipError::InvalidState("connection is not in a session"))
                    })
                    .collect::<Result<Vec<_>>>()?,
            ),
            false => None,
        };
        let lifecycle_tickets = self.capture_connection_lifecycles(&conns)?;

        let tid = crate::ids::TranscriptionId::new();
        let segment_run = segments.map(|options| {
            Arc::new(SegmentRun::new(
                tid.clone(),
                provider_name.clone(),
                options,
                covered_session.is_some(),
            ))
        });
        // Legs of a per-segment run wait on this gate; it opens once the
        // start has succeeded, and a failed start drops the sender.
        let (go, gate) = tokio::sync::watch::channel(false);
        let mut media = MediaTapHandle::default();
        let stop = media.shutdown_token();
        let mut covered = HashSet::new();
        let mut leg_stops = HashMap::new();
        let mut unattached = None;
        for (index, connection_id) in conns.iter().enumerate() {
            let leg_stop = stop.child_token();
            let segment = segment_run
                .as_ref()
                .zip(contexts.as_ref())
                .map(|(run, contexts)| SegmentLeg {
                    run: Arc::clone(run),
                    context: contexts[index].clone(),
                    gate: Some(gate.clone()),
                });
            match self
                .open_transcription_leg(
                    &tid,
                    connection_id.clone(),
                    &provider,
                    &provider_name,
                    leg_stop.clone(),
                    segment,
                )
                .await
            {
                Ok((route, task)) => {
                    media.push_for(connection_id.clone(), route, task);
                    covered.insert(connection_id.clone());
                    leg_stops.insert(connection_id.clone(), leg_stop);
                }
                // A Session member without media yet is retried when it is
                // next bound to the Session or reports Connected; a stream
                // published later than that is not attached.
                Err(error @ RvoipError::AdmissionRejected("no audio stream"))
                    if covered_session.is_some() =>
                {
                    unattached = Some(error);
                }
                Err(error) => {
                    // Legs waiting on the gate exit once it is dropped.
                    drop(go);
                    let _ = media
                        .begin_cooperative_stop()
                        .finish(self.provider_teardown_timeout())
                        .await;
                    return Err(error);
                }
            }
        }
        if covered.is_empty() {
            if let Some(error) = unattached {
                return Err(error);
            }
        }
        let statuses = media.leg_statuses();
        if let Err(error) = self.validate_connection_lifecycles(&lifecycle_tickets) {
            drop(go);
            let _ = media
                .begin_cooperative_stop()
                .finish(self.provider_teardown_timeout())
                .await;
            return Err(error);
        }
        let lifecycle_guards = match self.lock_connection_lifecycles(&lifecycle_tickets) {
            Ok(guards) => guards,
            Err(error) => {
                // Lifecycle guards are not Send, so finish teardown off-task.
                // Tracked, so a drain waits for this teardown as well.
                let stop = media.begin_cooperative_stop();
                let timeout = self.provider_teardown_timeout();
                self.transcription_teardown_tasks.spawn(async move {
                    let _ = stop.finish(timeout).await;
                });
                return Err(error);
            }
        };
        self.transcriptions.insert(
            tid.clone(),
            TranscriptionHandle {
                media,
                connection_ids: conns,
                session_id: covered_session.clone(),
                provider,
                provider_name,
                segments: segment_run.clone(),
                covered: Arc::new(Mutex::new(covered)),
                leg_stops,
                _observer: ObserverCount::new(if covered_session.is_some() {
                    &self.session_observers
                } else {
                    &self.connection_observers
                }),
            },
        );
        if let Some(session_id) = &covered_session {
            self.session_transcriptions
                .entry(session_id.clone())
                .or_default()
                .push(tid.clone());
        }
        drop(lifecycle_guards);
        // A drain that began while this start was in flight either saw the
        // insert above or is seen here; either way the stream is torn down.
        if self.transcriptions_draining.load(Ordering::SeqCst) {
            self.remove_transcription_owner(&tid, TranscriptionEndReason::Drained);
            return Err(RvoipError::InvalidState("transcriptions are draining"));
        }
        self.supervise_transcription_routes(tid.clone(), statuses);
        if let Some(run) = &segment_run {
            if !run.announce(|event| self.emit(event)) {
                // The run was asked to stop while it started. Its legs are
                // closed by that stop, and no start is announced for it.
                return Err(RvoipError::InvalidState(
                    "transcription ended while starting",
                ));
            }
        }
        go.send_replace(true);
        if let Some(session_id) = covered_session {
            // Cover a Connection bound while the streams above were opening.
            self.schedule_session_coverage(session_id, None);
        }
        Ok(tid)
    }

    /// The participant and Session of `connection_id`, for a leg of a
    /// per-segment run. `None` when the Connection is not in a Session.
    fn leg_context(&self, connection_id: &ConnectionId) -> Option<LegContext> {
        let session_id = self.session_of(connection_id)?;
        let participant_id = self.sessions.get(&session_id).and_then(|entry| {
            entry
                .value()
                .read()
                .expect("sess lock poisoned")
                .connections
                .get(connection_id)
                .map(|connection| connection.participant_id.clone())
        })?;
        Some(LegContext {
            connection_id: connection_id.clone(),
            participant_id,
            session_id: Some(session_id),
        })
    }

    /// Open one Connection's ASR stream and tap, and spawn the task that
    /// feeds it. The task stops when `stop` is cancelled and then closes the
    /// stream itself.
    ///
    /// `segment` is set for a leg of a per-segment run: its results are
    /// numbered and emitted as segments, and its end is emitted once. A leg
    /// opened by a start waits for the start's gate, so a start that fails
    /// emits nothing and only closes the stream.
    async fn open_transcription_leg(
        self: &Arc<Self>,
        transcription_id: &crate::ids::TranscriptionId,
        connection_id: ConnectionId,
        provider: &Arc<dyn crate::harness::AsrProvider>,
        provider_name: &str,
        stop: CancellationToken,
        segment: Option<SegmentLeg>,
    ) -> Result<(MediaTapRoute, tokio::task::JoinHandle<()>)> {
        let config = match &segment {
            Some(leg) => crate::harness::AsrConfig {
                language: leg.run.options.language().map(str::to_string),
                model: leg.run.options.model().map(str::to_string),
                partial_results: leg.run.options.partial_results(),
            },
            None => crate::harness::AsrConfig::default(),
        };
        let stream = self
            .open_asr_stream(provider, connection_id.clone(), &stop, config)
            .await?;
        // A leg is admitted as soon as its stream is open. A run that has
        // begun to end refuses it: the stream is closed and nothing is emitted.
        let key = match &segment {
            Some(leg) => match leg.run.admit_leg(&leg.context) {
                Some(key) => Some(key),
                None => {
                    self.close_asr_stream_bounded(stream);
                    return Err(RvoipError::InvalidState("transcription ended"));
                }
            },
            None => None,
        };
        let (route, mut receiver) = match self.media_tap_for_connection(connection_id, 64).await {
            Ok(tap) => tap,
            Err(error) => {
                if let (Some(leg), Some(key)) = (&segment, key) {
                    leg.run.release_leg(key);
                }
                self.close_asr_stream_bounded(stream);
                return Err(error);
            }
        };
        // The admitted leg's count is owned by this guard from here on, so it
        // is taken back even if the task is dropped before it ever runs.
        let mut end = match (&segment, key) {
            (Some(leg), Some(key)) => Some(LegEndGuard::new(
                Arc::clone(self),
                Arc::clone(&leg.run),
                key,
                &leg.context,
            )),
            _ => None,
        };
        let me = Arc::clone(self);
        let transcription_id = transcription_id.clone();
        let provider_name = provider_name.to_string();
        let limit = self.provider_teardown_timeout();
        let mut segment = segment;
        let gate = segment.as_mut().and_then(|leg| leg.gate.take());
        let run_id = transcription_id.clone();
        let task = tokio::spawn(async move {
            // The gate alone decides: it opens once the run has been
            // announced, and is dropped if the start fails. So a leg runs
            // exactly when its run was announced, whatever a stop does
            // in the meantime; a stop only ends a leg that is running.
            let running = match gate {
                Some(mut gate) => gate.wait_for(|go| *go).await.is_ok(),
                None => true,
            };
            if !running {
                if let Some(guard) = end.as_mut() {
                    guard.release_unrun();
                }
            }
            let segment_mode = segment.is_some();
            let mut segmenter = LegSegmenter::default();
            let mut turn = |item: crate::harness::AsrSegment| match &segment {
                Some(leg) => leg
                    .run
                    .record(&mut segmenter, &leg.context, item, |event| me.emit(event)),
                None => {
                    let result = item.result;
                    me.emit(Event::TranscriptTurn {
                        stream_id: result.stream_id,
                        speaker: result.speaker,
                        text: result.text,
                        confidence: result.confidence,
                        is_final: result.is_final,
                        assigned_provider: Some(provider_name.clone()),
                        at: Utc::now(),
                    });
                }
            };
            // Results keep being read while a push is in flight, and a failed
            // push or the end of the audio leaves the loop for the teardown,
            // which still reads what the provider has left.
            'pump: loop {
                if !running {
                    break;
                }
                tokio::select! {
                    _ = stop.cancelled() => break,
                    frame = receiver.recv() => {
                        let Some(frame) = frame else { break; };
                        // An empty payload carries no audio; the provider never sees it.
                        if frame.payload.is_empty() {
                            continue;
                        }
                        let pushing = stream.push(frame);
                        tokio::pin!(pushing);
                        loop {
                            tokio::select! {
                                _ = stop.cancelled() => break 'pump,
                                pushed = &mut pushing => {
                                    if pushed.is_err() {
                                        match &segment {
                                            Some(leg) => leg.run.note_leg_reason(
                                                &leg.context.connection_id,
                                                TranscriptionEndReason::Failed(
                                                    TranscriptionFailure::PushFailed,
                                                ),
                                            ),
                                            None => me.emit(Event::TranscriptionFailed {
                                                transcription_id: transcription_id.clone(),
                                                reason: TranscriptionFailure::PushFailed,
                                                at: Utc::now(),
                                            }),
                                        }
                                        break 'pump;
                                    }
                                    break;
                                }
                                item = next_item(&*stream, segment_mode) => {
                                    let Some(item) = item else { break 'pump; };
                                    turn(item);
                                }
                            }
                        }
                    }
                    item = next_item(&*stream, segment_mode) => {
                        let Some(item) = item else { break; };
                        turn(item);
                    }
                }
            }
            // Teardown signals `stop` and waits for this close under a
            // deadline; aborting the task is only the timeout fallback. Results
            // the provider produces while it closes are read as they come, so
            // a provider that finalizes on close still delivers its last words.
            // The teardown does not wait for a `next` that is still pending
            // once the close has returned: it takes only what is already there.
            let deadline = tokio::time::Instant::now() + limit;
            let closing = stream.close();
            tokio::pin!(closing);
            let mut ended = false;
            let closed = loop {
                tokio::select! {
                    closed = &mut closing => break closed,
                    item = next_item(&*stream, segment_mode), if !ended => match item {
                        Some(item) => turn(item),
                        None => ended = true,
                    },
                }
            };
            if !ended {
                while tokio::time::Instant::now() < deadline {
                    match tokio::time::timeout(Duration::ZERO, next_item(&*stream, segment_mode))
                        .await
                    {
                        Ok(Some(item)) => turn(item),
                        _ => break,
                    }
                }
            }
            if closed.is_err() {
                match &segment {
                    Some(leg) => leg.run.note_leg_reason(
                        &leg.context.connection_id,
                        TranscriptionEndReason::Failed(TranscriptionFailure::CloseFailed),
                    ),
                    None => me.emit(Event::TranscriptionFailed {
                        transcription_id,
                        reason: TranscriptionFailure::CloseFailed,
                        at: Utc::now(),
                    }),
                }
            }
            if let (Some(end), Some(leg)) = (end.as_mut(), segment.as_ref()) {
                let reason = leg.run.leg_end_reason(&leg.context.connection_id);
                // A failure that ends a Connection run is reported with it.
                if end.finish(reason) {
                    me.remove_transcription_owner(&run_id, reason);
                }
            }
        });
        Ok((route, task))
    }

    /// Open one ASR stream, waiting at most the provider teardown timeout. A
    /// stop of the leg, or a transcription drain, ends the wait early. When
    /// the wait ends without a stream, a tracked task still closes the stream
    /// if the provider opens it later, so every stream opened is closed once.
    async fn open_asr_stream(
        &self,
        provider: &Arc<dyn crate::harness::AsrProvider>,
        connection_id: ConnectionId,
        stop: &CancellationToken,
        config: crate::harness::AsrConfig,
    ) -> Result<Arc<dyn crate::harness::AsrStream>> {
        let limit = self.provider_teardown_timeout();
        let mut open = tokio::spawn({
            let provider = Arc::clone(provider);
            async move { provider.open_stream(connection_id, config).await }
        });
        let abort = open.abort_handle();
        let outcome = tokio::select! {
            _ = stop.cancelled() => {
                Err(RvoipError::InvalidState("transcription stopped while opening"))
            }
            _ = self.transcription_drain.cancelled() => {
                Err(RvoipError::InvalidState("transcriptions are draining"))
            }
            joined = tokio::time::timeout(limit, &mut open) => match joined {
                // The open finished. Its result is taken here, and the handle
                // is never polled again.
                Ok(Ok(opened)) => {
                    return opened.map(|stream| -> Arc<dyn crate::harness::AsrStream> {
                        Arc::from(stream)
                    });
                }
                Ok(Err(_)) => {
                    return Err(RvoipError::AdmissionRejected("ASR stream did not open"));
                }
                Err(_) => Err(RvoipError::AdmissionRejected("ASR stream did not open in time")),
            },
        };
        // The wait ended while the open was still pending, or had finished
        // without being taken. Close whatever it yields, once, within the bound.
        self.transcription_teardown_tasks.spawn(async move {
            let mut open = open;
            match tokio::time::timeout(limit, &mut open).await {
                Ok(Ok(Ok(stream))) => {
                    let _ = tokio::time::timeout(limit, stream.close()).await;
                }
                Ok(_) => {}
                Err(_) => {
                    // Give up on the open. If it finished just before the
                    // abort, its stream is still closed; the abort does not
                    // drop a stream that was already produced.
                    abort.abort();
                    if let Ok(Ok(stream)) = (&mut open).await {
                        let _ = tokio::time::timeout(limit, stream.close()).await;
                    }
                }
            }
        });
        outcome
    }

    /// Close `stream` under the provider teardown timeout, in a tracked task
    /// so a drain waits for the close as well.
    fn close_asr_stream_bounded(&self, stream: Arc<dyn crate::harness::AsrStream>) {
        let limit = self.provider_teardown_timeout();
        self.transcription_teardown_tasks.spawn(async move {
            let _ = tokio::time::timeout(limit, stream.close()).await;
        });
    }

    /// Cover Connections of `session_id` that a live Session recording or
    /// transcription does not tap yet: `connection_id` alone, or every
    /// Connection in the Session when `None`. Runs in the background; a
    /// Connection without an audio stream yet is retried when it reports
    /// `Connected`.
    /// Whether any Session-scoped recording or transcription is live.
    #[inline]
    fn session_observers_active(&self) -> bool {
        self.session_observers.load(Ordering::SeqCst) > 0
    }

    fn schedule_session_coverage(
        &self,
        session_id: SessionId,
        connection_id: Option<ConnectionId>,
    ) {
        let recorded = self
            .session_recordings
            .get(&session_id)
            .is_some_and(|recordings| !recordings.is_empty());
        let transcribed = self
            .session_transcriptions
            .get(&session_id)
            .is_some_and(|transcriptions| !transcriptions.is_empty());
        if !recorded && !transcribed {
            return;
        }
        let Some(orchestrator) = self.self_weak.get().and_then(Weak::upgrade) else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            orchestrator
                .extend_session_coverage(session_id, connection_id)
                .await;
        });
    }

    async fn extend_session_coverage(
        self: &Arc<Self>,
        session_id: SessionId,
        connection_id: Option<ConnectionId>,
    ) {
        let members = match connection_id {
            Some(connection_id) => vec![connection_id],
            None => self
                .sessions
                .get(&session_id)
                .map(|entry| {
                    entry
                        .value()
                        .read()
                        .expect("sess lock poisoned")
                        .connections
                        .keys()
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
        };
        let recordings = self
            .session_recordings
            .get(&session_id)
            .map(|entry| entry.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>())
            .unwrap_or_default();
        let transcriptions = self
            .session_transcriptions
            .get(&session_id)
            .map(|entry| entry.clone())
            .unwrap_or_default();
        for member in &members {
            for recording_id in &recordings {
                self.cover_recording_connection(recording_id, &session_id, member)
                    .await;
            }
            for transcription_id in &transcriptions {
                self.cover_transcription_connection(transcription_id, &session_id, member)
                    .await;
            }
        }
    }

    /// Add `connection_id` to a live Session recording if it is not tapped
    /// yet. Frames join the same sink under the same pause fence.
    async fn cover_recording_connection(
        self: &Arc<Self>,
        recording_id: &crate::ids::RecordingId,
        session_id: &SessionId,
        connection_id: &ConnectionId,
    ) {
        let Some((sink, pause, write_failed, covered)) =
            self.recordings.get(recording_id).and_then(|entry| {
                let handle = entry.value();
                (handle.session_id.as_ref() == Some(session_id)).then(|| {
                    (
                        Arc::clone(&handle.sink),
                        Arc::clone(&handle.pause),
                        Arc::clone(&handle.write_failed),
                        Arc::clone(&handle.covered),
                    )
                })
            })
        else {
            return;
        };
        if !Self::claim_coverage(&covered, connection_id) {
            return;
        }
        let tapped = async {
            let tickets = self
                .capture_connection_lifecycles(std::slice::from_ref(connection_id))
                .ok()?;
            let (route, receiver) = self
                .recording_tap_for_connection(connection_id.clone(), 64)
                .await
                .ok()?;
            Some((tickets, route, receiver))
        }
        .await;
        let Some((tickets, route, receiver)) = tapped else {
            Self::release_coverage(&covered, connection_id);
            return;
        };
        // Hold the Connection's lifecycle lock from the check until the leg
        // is in the handle, so a teardown either fails the check or finds
        // the leg and retires it.
        let statuses = {
            let Ok(lifecycle_guards) = self.lock_connection_lifecycles(&tickets) else {
                Self::release_coverage(&covered, connection_id);
                return;
            };
            if self.session_of(connection_id).as_ref() != Some(session_id) {
                drop(lifecycle_guards);
                Self::release_coverage(&covered, connection_id);
                return;
            }
            let Some(mut entry) = self.recordings.get_mut(recording_id) else {
                // Stopped meanwhile; dropping the route removes the tap.
                return;
            };
            let task = self.spawn_recording_pump(
                recording_id.clone(),
                receiver,
                sink,
                pause,
                write_failed,
            );
            let statuses = route.status().into_iter().collect::<Vec<_>>();
            let handle = entry.value_mut();
            handle.media.push_for(connection_id.clone(), route, task);
            if !handle.connection_ids.contains(connection_id) {
                handle.connection_ids.push(connection_id.clone());
            }
            drop(entry);
            drop(lifecycle_guards);
            statuses
        };
        // Same policy as the Connections tapped at start: a route that ends
        // while its Connection is still in the Session stops the recording.
        self.supervise_recording_routes(recording_id.clone(), statuses);
        self.open_recording_span(recording_id, connection_id);
        if let Some(mut recordings) = self.session_recordings.get_mut(session_id) {
            if let Some((_, connection_ids)) =
                recordings.iter_mut().find(|(id, _)| id == recording_id)
            {
                if !connection_ids.contains(connection_id) {
                    connection_ids.push(connection_id.clone());
                }
            }
        }
    }

    /// Give `connection_id` its own ASR stream in a live Session
    /// transcription if it has none yet.
    async fn cover_transcription_connection(
        self: &Arc<Self>,
        transcription_id: &crate::ids::TranscriptionId,
        session_id: &SessionId,
        connection_id: &ConnectionId,
    ) {
        let Some((provider, provider_name, covered, stop, segments)) =
            self.transcriptions.get(transcription_id).and_then(|entry| {
                let handle = entry.value();
                (handle.session_id.as_ref() == Some(session_id)).then(|| {
                    (
                        Arc::clone(&handle.provider),
                        handle.provider_name.clone(),
                        Arc::clone(&handle.covered),
                        handle.media.shutdown_token(),
                        handle.segments.clone(),
                    )
                })
            })
        else {
            return;
        };
        // Counted like a `start_transcription` in flight, so a shutdown
        // drain waits for this leg or sees it refused.
        let _admission = self.transcription_teardown_tasks.admit();
        if self.transcriptions_draining.load(Ordering::SeqCst) {
            return;
        }
        if stop.is_cancelled() || !Self::claim_coverage(&covered, connection_id) {
            return;
        }
        let Ok(tickets) = self.capture_connection_lifecycles(std::slice::from_ref(connection_id))
        else {
            Self::release_coverage(&covered, connection_id);
            return;
        };
        // A child token stops this leg alone, and still follows the
        // transcription's own stop.
        let leg_stop = stop.child_token();
        let segment = match &segments {
            Some(run) => match self.leg_context(connection_id) {
                Some(context) if context.session_id.as_ref() == Some(session_id) => {
                    Some(SegmentLeg {
                        run: Arc::clone(run),
                        context,
                        gate: None,
                    })
                }
                _ => {
                    Self::release_coverage(&covered, connection_id);
                    return;
                }
            },
            None => None,
        };
        let report = segment
            .as_ref()
            .map(|leg| (Arc::clone(&leg.run), leg.context.clone()));
        let (route, task) = match self
            .open_transcription_leg(
                transcription_id,
                connection_id.clone(),
                &provider,
                &provider_name,
                leg_stop.clone(),
                segment,
            )
            .await
        {
            Ok(opened) => opened,
            Err(error) => {
                if let Some((run, context)) = report {
                    // A member without audio yet is retried, not failed; a
                    // run that is ending refuses the leg silently; a failed
                    // open is reported once per Connection.
                    let retry = matches!(error, RvoipError::AdmissionRejected("no audio stream"));
                    if !retry && !run.is_ending() && run.note_open_failure(connection_id) {
                        run.report_unopened(
                            &context,
                            TranscriptionEndReason::Failed(TranscriptionFailure::OpenFailed),
                            |event| self.emit(event),
                        );
                    }
                }
                Self::release_coverage(&covered, connection_id);
                return;
            }
        };
        // Hold the Connection's lifecycle lock from the check until the leg
        // is in the handle, so a teardown either fails the check or finds
        // the leg and retires it.
        let statuses = {
            let lifecycle_guards = self.lock_connection_lifecycles(&tickets).ok();
            let entry = if lifecycle_guards.is_some()
                && self.session_of(connection_id).as_ref() == Some(session_id)
            {
                self.transcriptions.get_mut(transcription_id)
            } else {
                None
            };
            let Some(mut entry) = entry else {
                drop(lifecycle_guards);
                // Stopped meanwhile, or the Connection left: stop this leg
                // alone. The task closes its own ASR stream once signalled.
                Self::release_coverage(&covered, connection_id);
                leg_stop.cancel();
                drop(route);
                // Tracked, so a shutdown drain waits for this close too.
                let timeout = self.provider_teardown_timeout();
                let mut task = task;
                self.transcription_teardown_tasks.spawn(async move {
                    if tokio::time::timeout(timeout, &mut task).await.is_err() {
                        task.abort();
                    }
                });
                return;
            };
            let statuses = route
                .status()
                .map(|status| (Some(connection_id.clone()), status))
                .into_iter()
                .collect::<Vec<_>>();
            let handle = entry.value_mut();
            handle.media.push_for(connection_id.clone(), route, task);
            handle.leg_stops.insert(connection_id.clone(), leg_stop);
            if !handle.connection_ids.contains(connection_id) {
                handle.connection_ids.push(connection_id.clone());
            }
            drop(entry);
            drop(lifecycle_guards);
            statuses
        };
        self.supervise_transcription_routes(transcription_id.clone(), statuses);
    }

    fn claim_coverage(
        covered: &Mutex<HashSet<ConnectionId>>,
        connection_id: &ConnectionId,
    ) -> bool {
        covered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(connection_id.clone())
    }

    fn release_coverage(covered: &Mutex<HashSet<ConnectionId>>, connection_id: &ConnectionId) {
        covered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(connection_id);
    }

    fn forget_session_transcription(
        &self,
        session_id: Option<&SessionId>,
        transcription_id: &crate::ids::TranscriptionId,
    ) {
        let Some(session_id) = session_id else {
            return;
        };
        if let Some(mut transcriptions) = self.session_transcriptions.get_mut(session_id) {
            transcriptions.retain(|id| id != transcription_id);
        }
        self.session_transcriptions
            .remove_if(session_id, |_, transcriptions| transcriptions.is_empty());
    }

    pub async fn stop_transcription(&self, id: crate::ids::TranscriptionId) -> Result<()> {
        if let Some((_, mut handle)) = self.transcriptions.remove(&id) {
            self.forget_session_transcription(handle.session_id.as_ref(), &id);
            let segments = handle.segments.take();
            if let Some(run) = &segments {
                run.note_cancel(TranscriptionEndReason::Stopped);
            }
            let stop = handle.media.begin_cooperative_stop();
            drop(handle);
            // Tracked, so a drain that begins while this stop is closing the
            // streams waits for them too.
            let timeout = self.provider_teardown_timeout();
            let events = self.events.clone();
            let cross_crate_publisher = self.cross_crate_publisher.clone();
            let (done, finished) = tokio::sync::oneshot::channel();
            self.transcription_teardown_tasks.spawn(async move {
                Self::complete_teardown(
                    &events,
                    cross_crate_publisher.as_deref(),
                    id,
                    segments,
                    stop,
                    timeout,
                )
                .await;
                let _ = done.send(());
            });
            let _ = finished.await;
            Ok(())
        } else {
            Err(RvoipError::AdmissionRejected("transcription not found"))
        }
    }

    // --- P5 AI harness --------------------------------------------------

    /// P5 — attach an AI agent to a Connection, using the ASR, TTS and dialog
    /// providers registered under the names in `options`. Returns the
    /// AiAttachmentId for detach.
    ///
    /// The [`DialogProvider`](crate::harness::DialogProvider) opens one
    /// [`DialogSession`](crate::harness::DialogSession) for this attachment
    /// before the attachment is announced. If that fails, this returns the
    /// error and leaves nothing behind. Once the attachment is announced the
    /// session's `start` runs, and can greet the caller. The session's `close`
    /// runs once, however the attachment ends, within the provider teardown
    /// timeout (see [`Self::set_provider_teardown_timeout`]).
    ///
    /// A call to the dialog session that takes longer than
    /// [`AiAttachOptions::with_dialog_timeout`](crate::commands::AiAttachOptions::with_dialog_timeout)
    /// allows ends the attachment as [`AiTerminalOutcome::TimedOut`].
    ///
    /// P5 barge-in: when ASR yields a partial / final result while a
    /// TTS playback is in flight, the orchestrator cancels the
    /// playback and emits `Event::BargeInDetected` once before continuing
    /// the dialog loop, where a final result gets its `turn`. A result that
    /// arrives earlier, while the reply is being decided or synthesized,
    /// drops the reply without that event, because nothing was playing.
    /// An echo of the agent's own audio that the ASR provider transcribes
    /// counts as speech.
    ///
    /// When speech or a keypress cuts off a reply that had started playing,
    /// the session's
    /// [`reply_interrupted`](crate::harness::DialogSession::reply_interrupted)
    /// is told how much of it was sent. Partial results are requested from the
    /// ASR provider, and handed to the session, only with
    /// [`AiAttachOptions::with_partial_results`](crate::commands::AiAttachOptions::with_partial_results).
    ///
    /// Tools: the session can ask for tools, which run on the executor given
    /// with
    /// [`AiAttachOptions::with_tools`](crate::commands::AiAttachOptions::with_tools),
    /// and gets their results in
    /// [`on_tool_results`](crate::harness::DialogSession::on_tool_results).
    /// They keep running when the caller speaks, except calls that opted in to
    /// [`cancel_on_speech`](crate::harness::ToolCall::cancel_on_speech), and
    /// stop when the attachment ends. [`Event::AiToolIntent`] and
    /// [`Event::AiToolCompleted`] report each call.
    ///
    /// A result whose text is empty or only whitespace is not speech: it
    /// leaves the reply alone, and a final one gets its `turn` after the
    /// reply, in order. At most 64 such finals are held; a further one is
    /// dropped and counted in `rvoip_ai_input_dropped_total`
    /// (`kind="empty_transcript"`).
    ///
    /// DTMF: when the dialog provider's `supports_input` accepts it, each key
    /// the caller presses is delivered once to `on_input`, in order and never
    /// during a `turn`. A keypress cuts off the reply being prepared or
    /// played; `Event::BargeInDetected` reports speech only. See
    /// [`DialogSession::on_input`](crate::harness::DialogSession::on_input).
    #[instrument(skip(self, options), fields(connection_id = %connection_id))]
    pub async fn attach_ai(
        self: &Arc<Self>,
        connection_id: ConnectionId,
        options: crate::commands::AiAttachOptions,
    ) -> Result<crate::ids::AiAttachmentId> {
        let _admission = self.ai_teardown_tasks.admit();
        if self.ai_draining.load(Ordering::SeqCst) {
            return Err(RvoipError::InvalidState("AI attachments are draining"));
        }
        let _ = self.adapter_for(&connection_id)?;
        let lifecycle_tickets =
            self.capture_connection_lifecycles(std::slice::from_ref(&connection_id))?;
        let session_id = self.session_of(&connection_id);
        let (conversation_id, caller) = session_id
            .as_ref()
            .and_then(|id| self.sessions.get(id))
            .map(|entry| {
                let session = entry.value().read().expect("sess lock poisoned");
                let caller = session
                    .connections
                    .get(&connection_id)
                    .map(|connection| connection.participant_id.clone());
                (Some(session.conversation_id.clone()), caller)
            })
            .unwrap_or_default();
        // P6 — tenant attribution + AI quota enforcement.
        let tenant_id = conversation_id
            .as_ref()
            .and_then(|id| self.conversations.get(id))
            .map(|conversation| {
                conversation
                    .value()
                    .read()
                    .expect("conv lock poisoned")
                    .tenant_id
                    .clone()
            });
        // V2.B — per-tenant Semaphore admission. Permit stored in the
        // AiAttachmentHandle and released by Drop on detach.
        let ai_permit = if let Some(ref tid) = tenant_id {
            // Serialize reservation with quota validation and replacement.
            let _update = self
                .tenant_quota_update_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.ai_sems
                .get(tid)
                .map(|s| Arc::clone(s.value()))
                .and_then(|sem| match sem.try_acquire_owned() {
                    Ok(p) => Some(Ok(p)),
                    Err(_) => Some(Err(RvoipError::AdmissionRejected(
                        "tenant max_concurrent_ai_sessions exceeded",
                    ))),
                })
                .transpose()?
        } else {
            None
        };

        let asr = self
            .asr_providers
            .get(options.asr_name())
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| {
                RvoipError::AdmissionRejected("attach_ai: ASR provider not registered")
            })?;
        let tts = self
            .tts_providers
            .get(options.tts_name())
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| {
                RvoipError::AdmissionRejected("attach_ai: TTS provider not registered")
            })?;
        let dialog_provider = self
            .dialog_providers
            .get(options.dialog_name())
            .map(|e| Arc::clone(e.value()))
            .ok_or_else(|| {
                RvoipError::AdmissionRejected("attach_ai: dialog provider not registered")
            })?;

        let aid = crate::ids::AiAttachmentId::new();
        let dialog_timeout = options.dialog_timeout;
        let partial_results = options.partial_results;
        let agent_version = options.agent_version;
        let tools = options.tools;
        let tool_timeout = options.tool_timeout;
        let provider_ref = options.agent;

        // Opened before the ASR stream, so a slow open leaves no stream idle.
        let mut context = crate::harness::DialogContext::new(aid.clone(), connection_id.clone());
        context.session_id = session_id;
        context.conversation_id = conversation_id;
        context.caller = caller;
        context.metadata = options.metadata;
        let session = tokio::time::timeout(dialog_timeout, dialog_provider.open(context))
            .await
            .map_err(|_| {
                RvoipError::AdmissionRejected("attach_ai: dialog session did not open in time")
            })??;
        let status = Arc::new(AiProviderStatus::default());
        // From here on every way out of this attach closes the session.
        let mut dialog = OpenDialogSession {
            session: Some(session),
            orchestrator: Arc::clone(self),
            status: Arc::clone(&status),
        };

        let asr_config = crate::harness::AsrConfig {
            partial_results,
            ..Default::default()
        };
        let stream: Arc<dyn crate::harness::AsrStream> =
            match asr.open_stream(connection_id.clone(), asr_config).await {
                Ok(stream) => Arc::from(stream),
                Err(error) => {
                    status.end_with(AiTerminalOutcome::Failed(AiTerminalFailure::Provider));
                    return Err(error);
                }
            };
        let (route, mut receiver) = match self
            .media_tap_for_connection(connection_id.clone(), 64)
            .await
        {
            Ok(tap) => tap,
            Err(error) => {
                status.end_with(AiTerminalOutcome::Failed(AiTerminalFailure::Media));
                let _ = stream.close().await;
                return Err(error);
            }
        };
        let route_status = route.status();

        let (input_registration, mut input) = if dialog_provider
            .supports_input(crate::harness::DialogInputKind::Dtmf)
        {
            let (registration, queue) = self.ai_inputs.register(connection_id.clone(), aid.clone());
            (Some(registration), queue)
        } else {
            (None, crate::ai_input::AiInputQueue::default())
        };

        let me = Arc::clone(self);
        let connection_id_for_task = connection_id.clone();
        let aid_for_task = aid.clone();
        let mut media = MediaTapHandle::default();
        // `stop` fires on detach/Connection teardown (parent token) or when
        // either loop below ends on its own (local cancel).
        let stop = media.shutdown_token().child_token();
        let status_for_task = Arc::clone(&status);
        // Half of the teardown budget lets an in-flight TTS playback cancel;
        // the ASR stream and dialog session are always closed afterwards.
        let teardown_timeout = self.provider_teardown_timeout();
        let loop_grace = teardown_timeout / 2;
        // The agent says nothing before the attachment is announced.
        let (announced, wait_announced) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let connection_id = connection_id_for_task;
            let status = status_for_task;
            let stream_for_push = Arc::clone(&stream);
            let stop_for_push = stop.clone();
            let status_for_push = Arc::clone(&status);
            let push_loop = async move {
                loop {
                    let frame = tokio::select! {
                        _ = stop_for_push.cancelled() => break,
                        frame = receiver.recv() => frame,
                    };
                    let Some(frame) = frame else {
                        // The route ended first. Find out why before the
                        // dialog session is closed with that reason.
                        if let Some(route) = &route_status {
                            tokio::select! {
                                _ = stop_for_push.cancelled() => {}
                                reason = tokio::time::timeout(loop_grace, route.wait_terminal()) => {
                                    if let Ok(reason) = reason {
                                        status_for_push.end_with(Self::ai_route_outcome(reason));
                                    }
                                }
                            }
                        }
                        break;
                    };
                    let pushed = tokio::select! {
                        _ = stop_for_push.cancelled() => break,
                        pushed = stream_for_push.push(frame) => pushed,
                    };
                    if pushed.is_err() {
                        // A failure while tearing down is not the reason the
                        // attachment ended.
                        if !stop_for_push.is_cancelled() {
                            status_for_push
                                .end_with(AiTerminalOutcome::Failed(AiTerminalFailure::Provider));
                        }
                        break;
                    }
                }
            };
            // Returns whether the agent asked to hang up its call.
            let dialog_loop = async {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return false,
                    announced = wait_announced => if announced.is_err() { return false },
                }
                let mut speech = crate::ai_speech::AiSpeech::new(&*stream);
                let player = AiReplyPlayer {
                    orchestrator: &me,
                    connection_id: &connection_id,
                    attachment_id: &aid_for_task,
                    tts: &*tts,
                    stop: &stop,
                };
                let mut starting = true;
                let mut tool_results = None;
                // Since the caller's last input.
                let mut tool_rounds = 0;
                let mut hang_up = false;
                loop {
                    let next = if std::mem::take(&mut starting) {
                        AiDialogStep::Start
                    } else if let Some(results) = tool_results.take() {
                        AiDialogStep::ToolResults(results)
                    } else {
                        tool_rounds = 0;
                        tokio::select! {
                            biased;
                            _ = stop.cancelled() => break,
                            event = input.next(), if input.is_enabled() => AiDialogStep::Input(event),
                            next = speech.next() => match next {
                                Some(result) if result.is_final => AiDialogStep::Turn(result),
                                Some(result)
                                    if partial_results && crate::ai_speech::has_speech(&result) =>
                                {
                                    AiDialogStep::Partial(result)
                                }
                                Some(_) => continue,
                                None => break,
                            },
                        }
                    };
                    // The limit covers the session's own time only.
                    let replied = match next {
                        AiDialogStep::Start => tokio::select! {
                            _ = stop.cancelled() => break,
                            replied = tokio::time::timeout(
                                dialog_timeout,
                                dialog.session().start(),
                            ) => replied,
                        },
                        AiDialogStep::Input(event) => tokio::select! {
                            _ = stop.cancelled() => break,
                            replied = async {
                                let stream_id = me
                                    .ai_audio_stream(&connection_id)
                                    .await
                                    .map(|audio| audio.id());
                                let caller_input =
                                    crate::harness::DialogInput::new(connection_id.clone(), event)
                                        .with_stream_id(stream_id);
                                tokio::time::timeout(
                                    dialog_timeout,
                                    dialog.session().on_input(&caller_input),
                                )
                                .await
                            } => replied,
                        },
                        AiDialogStep::Turn(transcript) => tokio::select! {
                            _ = stop.cancelled() => break,
                            replied = tokio::time::timeout(
                                dialog_timeout,
                                dialog.session().turn(&transcript),
                            ) => replied,
                        },
                        AiDialogStep::ToolResults(results) => tokio::select! {
                            _ = stop.cancelled() => break,
                            replied = tokio::time::timeout(
                                dialog_timeout,
                                dialog.session().on_tool_results(results),
                            ) => replied,
                        },
                        AiDialogStep::Partial(partial) => {
                            let handled = tokio::time::timeout(
                                dialog_timeout,
                                dialog.session().on_partial(&partial),
                            );
                            tokio::select! {
                                biased;
                                _ = stop.cancelled() => break,
                                handled = handled => {
                                    handled.map(|()| Ok(crate::harness::DialogAction::Listen))
                                }
                                never = speech.keep_latest_partial() => match never {},
                            }
                        }
                    };
                    let action = match replied {
                        Ok(Ok(action)) => action,
                        failed => {
                            if !stop.is_cancelled() {
                                status.end_with(match failed {
                                    Err(_) => AiTerminalOutcome::TimedOut,
                                    Ok(_) => AiTerminalOutcome::Failed(AiTerminalFailure::Provider),
                                });
                            }
                            break;
                        }
                    };
                    match action {
                        crate::harness::DialogAction::Listen => continue,
                        crate::harness::DialogAction::End => break,
                        crate::harness::DialogAction::HangUp { say } => {
                            let ended = match say {
                                Some(say) => {
                                    player
                                        .play_goodbye(
                                            say.text,
                                            say.voice,
                                            dialog_timeout,
                                            &mut input,
                                            &mut speech,
                                            &mut dialog,
                                        )
                                        .await
                                }
                                None => GoodbyeEnd::Played,
                            };
                            // Stopped first: the call is ending already, or
                            // the application took the agent off it.
                            if ended != GoodbyeEnd::Stopped && !stop.is_cancelled() {
                                match ended {
                                    GoodbyeEnd::TimedOut => {
                                        status.end_with(AiTerminalOutcome::TimedOut);
                                    }
                                    GoodbyeEnd::Failed => {
                                        status.end_with(AiTerminalOutcome::Failed(
                                            AiTerminalFailure::Provider,
                                        ));
                                    }
                                    GoodbyeEnd::Played | GoodbyeEnd::Stopped => {}
                                }
                                hang_up = true;
                            }
                            break;
                        }
                        crate::harness::DialogAction::Say { text, voice } => {
                            player
                                .play(text, voice, &mut input, &mut speech, &mut dialog)
                                .await;
                        }
                        crate::harness::DialogAction::CallTools { calls, say } => {
                            tool_rounds += 1;
                            let too_many = tool_rounds > crate::harness::MAX_TOOL_ROUNDS;
                            if tool_rounds > crate::harness::MAX_TOOL_ROUNDS + 1 {
                                // It was told to stop, and would go on forever.
                                status.end_with(AiTerminalOutcome::Failed(
                                    AiTerminalFailure::Provider,
                                ));
                                break;
                            }
                            let mut batch = crate::ai_tools::ToolBatch::start(
                                Arc::downgrade(&me),
                                me.ai_tool_context(&connection_id, &aid_for_task),
                                calls,
                                &crate::ai_tools::ToolRules {
                                    executor: tools.as_ref(),
                                    limit: tool_timeout,
                                    too_many_rounds: too_many,
                                    spoken: speech.is_waiting(),
                                    ended: false,
                                    slots: None,
                                },
                            );
                            if let Some(say) = say {
                                let playing = player.play(
                                    say.text,
                                    say.voice,
                                    &mut input,
                                    &mut speech,
                                    &mut dialog,
                                );
                                tokio::pin!(playing);
                                loop {
                                    tokio::select! {
                                        biased;
                                        _ = &mut playing => break,
                                        _ = batch.progress(), if !batch.is_settled() => {}
                                    }
                                }
                            }
                            while !batch.is_settled() && !stop.is_cancelled() {
                                let listens = batch.listens_for_speech();
                                tokio::select! {
                                    biased;
                                    _ = stop.cancelled() => {}
                                    _ = speech.arrived(), if listens => batch.cancel_on_speech(),
                                    _ = batch.progress() => {}
                                }
                            }
                            if stop.is_cancelled() {
                                batch.shutdown().await;
                                break;
                            }
                            tool_results = Some(batch.into_results());
                        }
                        // `DialogAction` is `#[non_exhaustive]`. Every action
                        // this version defines is handled above.
                        _ => continue,
                    }
                }
                hang_up
            };
            // Boxed so that both loops can be dropped before the session is
            // closed: a call still in progress borrows it.
            let mut push_loop = Box::pin(push_loop);
            let mut dialog_loop = Box::pin(dialog_loop);
            let mut push_done = false;
            let mut dialog_done = false;
            let mut hang_up = false;
            tokio::select! {
                _ = &mut push_loop => push_done = true,
                hung_up = &mut dialog_loop => {
                    dialog_done = true;
                    hang_up = hung_up;
                }
            }
            let outcome = status.end_with(AiTerminalOutcome::Ended);
            if hang_up {
                me.hang_up_after_goodbye(connection_id.clone());
            }
            // Whichever way the first loop ended, stop the other one
            // cooperatively so an in-flight TTS playback is cancelled through
            // the provider rather than only by the drop guard.
            stop.cancel();
            let _ = tokio::time::timeout(loop_grace, async {
                if !push_done {
                    (&mut push_loop).await;
                }
                if !dialog_done {
                    (&mut dialog_loop).await;
                }
            })
            .await;
            drop(push_loop);
            drop(dialog_loop);
            // The media graph notices that nobody reads the route only at the
            // next frame, and a silent or held caller may send none. Whether
            // the attachment is gone already does not matter.
            me.remove_ai_owner_with(&aid_for_task, outcome);
            // Exactly one close attempt per opened stream and session, begun
            // together so that neither can use up the other's time. Teardown
            // awaits this under its deadline; abort is only the timeout
            // fallback.
            let (stream_closed, ()) =
                tokio::join!(stream.close(), dialog.close(outcome, teardown_timeout));
            if stream_closed.is_err() {
                let _ = status
                    .close_failure
                    .set(ProviderTeardownFailure::CloseFailed);
            }
        });
        media.push(route, task);

        // V2.B — permit (if any) stored in the handle; releases on
        // Drop when detach removes the entry.
        let _ = tenant_id;
        let statuses = media.statuses();
        // The attachment is not reported until it is inserted, so failures
        // below close the provider without emitting terminal events.
        if let Err(error) = self.validate_connection_lifecycles(&lifecycle_tickets) {
            let _ = media
                .begin_cooperative_stop()
                .finish(self.provider_teardown_timeout())
                .await;
            return Err(error);
        }
        let lifecycle_guards = match self.lock_connection_lifecycles(&lifecycle_tickets) {
            Ok(guards) => guards,
            Err(error) => {
                // Lifecycle guards are not Send, so finish teardown off-task.
                // Tracked, so a drain waits for this teardown as well.
                let stop = media.begin_cooperative_stop();
                let timeout = self.provider_teardown_timeout();
                self.ai_teardown_tasks.spawn(async move {
                    let _ = stop.finish(timeout).await;
                });
                return Err(error);
            }
        };
        // The AI joins the Connection's Session as its own Participant, so
        // the Session, its Conversation and its vCon see a distinct AI party.
        let participant = match self.session_of(&connection_id) {
            Some(session_id) => {
                let participant_id = ParticipantId::new();
                if let Err(error) = self.join_session_now(
                    session_id.clone(),
                    participant_id.clone(),
                    ParticipantKind::Ai,
                    ParticipantRole::Agent,
                ) {
                    drop(lifecycle_guards);
                    // Lifecycle guards are not Send, so finish teardown off-task.
                    // Tracked, so a drain waits for this teardown as well.
                    let stop = media.begin_cooperative_stop();
                    let timeout = self.provider_teardown_timeout();
                    self.ai_teardown_tasks.spawn(async move {
                        let _ = stop.finish(timeout).await;
                    });
                    return Err(error);
                }
                Some((session_id, participant_id))
            }
            None => None,
        };
        let participant_id = participant.as_ref().map(|(_, id)| id.clone());
        self.ai_attachments.insert(
            aid.clone(),
            AiAttachmentHandle {
                media,
                connection_id: connection_id.clone(),
                _permit: ai_permit,
                status: Arc::clone(&status),
                participant,
                _input: input_registration,
            },
        );
        // A drain sets its flag before it lists attachments, and this attach
        // inserted before it reads the flag; the map's shard lock orders the
        // two, so either the drain tears this attachment down or the attach
        // sees the flag. Whichever of the attach and a teardown claims the
        // attachment first decides whether it is ever announced.
        let refused = if self.ai_draining.load(Ordering::SeqCst) {
            Some(RvoipError::InvalidState("AI attachments are draining"))
        } else if status.try_announce() {
            None
        } else {
            // Torn down (its Connection ended or a drain began) while it
            // attached; the teardown is already under way.
            Some(RvoipError::InvalidState(
                "AI attachment ended while attaching",
            ))
        };
        if let Some(error) = refused {
            drop(lifecycle_guards);
            self.remove_ai_owner(&aid);
            return Err(error);
        }
        self.emit(Event::AiAttached {
            connection_id,
            attachment_id: aid.clone(),
            participant_id,
            provider_ref,
            agent_version,
            at: Utc::now(),
        });
        let _ = announced.send(());
        drop(lifecycle_guards);
        self.supervise_ai_routes(aid.clone(), statuses);
        Ok(aid)
    }

    /// Which call an AI attachment's tools run for.
    fn ai_tool_context(
        &self,
        connection_id: &ConnectionId,
        attachment_id: &crate::ids::AiAttachmentId,
    ) -> crate::harness::ToolContext {
        let mut context = crate::harness::ToolContext::new(connection_id.clone());
        context.attachment_id = Some(attachment_id.clone());
        let participant = self
            .ai_attachments
            .get(attachment_id)
            .and_then(|handle| handle.participant.clone());
        if let Some((session_id, agent)) = participant {
            context.conversation_id = self.sessions.get(&session_id).map(|entry| {
                let session = entry.value().read().expect("sess lock poisoned");
                session.conversation_id.clone()
            });
            context.session_id = Some(session_id);
            context.agent = Some(agent);
        }
        context
    }

    /// Which call the tools of an agent with its own Connection run for.
    pub(crate) fn agent_tool_context(
        &self,
        connection_id: &ConnectionId,
    ) -> crate::harness::ToolContext {
        let mut context = crate::harness::ToolContext::new(connection_id.clone());
        let Some(session_id) = self.session_of(connection_id) else {
            return context;
        };
        if let Some(session) = self.sessions.get(&session_id) {
            let session = session.value().read().expect("sess lock poisoned");
            context.conversation_id = Some(session.conversation_id.clone());
            context.agent = session
                .connections
                .get(connection_id)
                .map(|connection| connection.participant_id.clone());
        }
        context.session_id = Some(session_id);
        context
    }

    /// The audio stream of an AI attachment's Connection.
    async fn ai_audio_stream(
        &self,
        connection_id: &ConnectionId,
    ) -> Option<Arc<dyn crate::stream::MediaStream>> {
        self.adapter_for(connection_id)
            .ok()?
            .streams(connection_id.clone())
            .await
            .ok()?
            .into_iter()
            .find(|stream| stream.kind() == StreamKind::Audio)
    }

    /// P5 — attach a listener tap. Spawns a per-Connection task that
    /// forwards inbound audio frames to the chosen sink. Separated-
    /// streams default: each Connection's audio lands as its own
    /// stream into the sink (no mixing). The `ListenerSink::Channel`
    /// variant is consumed via [`Self::listener_channel`] which
    /// returns the receive end the consumer can pull from.
    pub fn attach_listener(
        self: &Arc<Self>,
        target: crate::commands::ListenerTarget,
        sink: crate::commands::ListenerSink,
    ) -> Result<crate::ids::ListenerId> {
        use crate::commands::{ListenerSink, ListenerTarget};
        let connection_target = matches!(target, ListenerTarget::Connection(_));
        let conns: Vec<ConnectionId> = match target {
            ListenerTarget::Connection(c) => vec![c],
            ListenerTarget::Session(sid) => self
                .sessions
                .get(&sid)
                .map(|e| {
                    e.value()
                        .read()
                        .expect("sess lock poisoned")
                        .connections
                        .keys()
                        .cloned()
                        .collect()
                })
                .ok_or_else(|| RvoipError::SessionNotFound(sid))?,
        };
        if conns.is_empty() {
            return Err(RvoipError::AdmissionRejected(
                "listener target has no Connections",
            ));
        }
        for connection_id in &conns {
            let _ = self.adapter_for(connection_id)?;
        }
        let lifecycle_tickets = self.capture_connection_lifecycles(&conns)?;

        let lid = crate::ids::ListenerId::new();
        let me = Arc::clone(self);

        // Build the per-sink frame consumer. Channel sinks expose a
        // receiver via `listener_channels`; File/Url sinks just log
        // the byte count (full file/HTTP implementations live in
        // consumer crates).
        let (tx_for_channel, rx_for_channel) = match sink {
            ListenerSink::Channel => {
                let (t, r) = tokio::sync::mpsc::channel::<crate::stream::MediaFrame>(256);
                (Some(t), Some(r))
            }
            _ => (None, None),
        };
        if let Some(rx) = rx_for_channel {
            self.listener_channels
                .insert(lid.clone(), Mutex::new(Some(rx)));
        }
        let lid_for_task = lid.clone();
        let connection_ids = conns.clone();
        let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
        let (moves_tx, mut moves) = tokio::sync::mpsc::unbounded_channel();
        // The graph route currently tapping each Connection; only the
        // listener's own task touches it.
        let routes = Mutex::new(HashMap::new());
        let follow = connection_target.then(|| ListenerFollow { moves: moves_tx });
        let task = tokio::spawn(async move {
            if start_rx.await.is_err() {
                return;
            }
            let mut tasks = tokio::task::JoinSet::new();
            let mut children: HashMap<ConnectionId, tokio::task::AbortHandle> = HashMap::new();
            for cid in conns {
                if let Some(child) = me
                    .spawn_listener_child(
                        &lid_for_task,
                        cid.clone(),
                        &tx_for_channel,
                        &routes,
                        &mut tasks,
                    )
                    .await
                {
                    children.insert(cid, child);
                }
            }
            loop {
                tokio::select! {
                    joined = tasks.join_next() => {
                        // Keep remaining source taps alive until each source
                        // closes or detach aborts this parent (which drops
                        // and aborts the JoinSet).
                        if joined.is_none() {
                            break;
                        }
                    }
                    Some((from, to)) = moves.recv() => {
                        // Make before break: tap the new Connection first.
                        if let Some(child) = me
                            .spawn_listener_child(&lid_for_task, to.clone(), &tx_for_channel, &routes, &mut tasks)
                            .await
                        {
                            children.insert(to, child);
                        }
                        if let Some(child) = children.remove(&from) {
                            // Mark the route moved before aborting, so its
                            // supervisor does not take the listener down.
                            // Done here rather than at commit: the source's
                            // child may not have tapped it until now.
                            if let Some(route_id) = routes
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .remove(&from)
                            {
                                me.retired_tap_routes.insert(route_id);
                            }
                            // Aborting drops the child's route, which removes
                            // its tap.
                            child.abort();
                        }
                    }
                }
            }
            me.remove_listener_owner(&lid_for_task);
        });
        let lifecycle_guards = match self.lock_connection_lifecycles(&lifecycle_tickets) {
            Ok(guards) => guards,
            Err(error) => {
                task.abort();
                self.listener_channels.remove(&lid);
                return Err(error);
            }
        };
        self.listener_tasks.insert(
            lid.clone(),
            MediaTaskHandle {
                abort: task.abort_handle(),
                connection_ids: connection_ids.clone(),
                _connection_observer: follow
                    .as_ref()
                    .map(|_| ObserverCount::new(&self.connection_observers)),
                follow,
            },
        );
        self.emit(Event::ListenerAttached {
            listener_id: lid.clone(),
            at: Utc::now(),
        });
        drop(lifecycle_guards);
        let _ = start_tx.send(());
        Ok(lid)
    }

    /// Tap one Connection for a listener and spawn its forwarding child.
    /// Returns the child's own stop token.
    async fn spawn_listener_child(
        self: &Arc<Self>,
        listener_id: &crate::ids::ListenerId,
        connection_id: ConnectionId,
        channel: &Option<tokio::sync::mpsc::Sender<crate::stream::MediaFrame>>,
        routes: &Mutex<HashMap<ConnectionId, MediaRouteId>>,
        tasks: &mut tokio::task::JoinSet<()>,
    ) -> Option<tokio::task::AbortHandle> {
        let (route, mut receiver) = self
            .media_tap_for_connection(connection_id.clone(), 64)
            .await
            .ok()?;
        if let Some(status) = route.status() {
            routes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(connection_id, status.id().clone());
            self.supervise_listener_route(listener_id.clone(), status);
        }
        let channel = channel.clone();
        // Stopped by aborting it, so the frame loop polls nothing extra.
        Some(tasks.spawn(async move {
            // Holding the route in this task couples graph membership to the
            // task lifetime. JoinSet aborts children on drop.
            let _route = route;
            while let Some(frame) = receiver.recv().await {
                if let Some(tx) = &channel {
                    if tx.send(frame).await.is_err() {
                        break;
                    }
                }
                // File/URL sinks drop the frame; full persistence is
                // supplied by consumer crates.
            }
        }))
    }

    /// P5 — take the receiver for a `Channel` listener.
    /// Single-take per listener; subsequent calls return `None`.
    pub fn listener_channel(
        &self,
        id: &crate::ids::ListenerId,
    ) -> Option<tokio::sync::mpsc::Receiver<crate::stream::MediaFrame>> {
        self.listener_channels
            .get(id)
            .and_then(|e| e.value().lock().expect("listener lock poisoned").take())
    }

    /// Detach an AI agent, listener or recording. An AI attachment that was
    /// still running reports [`AiTerminalOutcome::Cancelled`]; one that had
    /// already ended keeps its own outcome.
    pub async fn detach(&self, attachment: crate::commands::AttachmentRef) -> Result<()> {
        use crate::commands::AttachmentRef;
        match attachment {
            AttachmentRef::Ai(id) => {
                if let Some((_, mut handle)) = self.ai_attachments.remove(&id) {
                    self.leave_ai_participant(handle.participant.take());
                    handle.status.end_with(AiTerminalOutcome::Cancelled);
                    let stop = handle.media.begin_cooperative_stop();
                    let permit = handle._permit.take();
                    let status = Arc::clone(&handle.status);
                    let announced = status.claim_for_teardown();
                    drop(handle);
                    Self::complete_ai_teardown(
                        &self.events,
                        self.cross_crate_publisher.as_deref(),
                        id,
                        stop,
                        status,
                        permit,
                        self.provider_teardown_timeout(),
                        announced,
                    )
                    .await;
                    Ok(())
                } else {
                    Err(RvoipError::AdmissionRejected("ai attachment not found"))
                }
            }
            AttachmentRef::Listener(id) => {
                self.remove_listener_owner(&id);
                Ok(())
            }
            AttachmentRef::Recording(id) => self.stop_recording(id).await.map(|_| ()),
        }
    }

    /// P4 — enforce inline body cap. >64KB must use attachments[].
    fn validate_inline_body(message: &Message) -> Result<()> {
        const MAX_INLINE_BODY: usize = 64 * 1024;
        if message.body.len() > MAX_INLINE_BODY && message.attachments.is_empty() {
            return Err(RvoipError::AdmissionRejected(
                "message body exceeds 64KB inline cap; use attachments[] with an OOB URL",
            ));
        }
        Ok(())
    }

    pub async fn renegotiate_media(
        &self,
        connection_id: ConnectionId,
        capabilities: CapabilityDescriptor,
    ) -> Result<crate::capability::NegotiatedCodecs> {
        let adapter = self.adapter_for(&connection_id)?;
        let negotiated = adapter
            .renegotiate_media(connection_id.clone(), capabilities)
            .await?;

        // Gap plan §4.2 v1 punch list — if the connection is in a
        // cross-transport bridge, hot-swap its transcoders so the
        // pump's `from_pt`/`to_pt` reflect the post-renegotiation
        // codec on this leg. The other leg's codec is unchanged
        // (renegotiate_media is per-connection); the swap only
        // touches the direction whose PT actually moved.
        if let Some(peer) = self.bridge_peer_of(&connection_id) {
            if let Some(audio) = negotiated.audio.as_ref() {
                // A2 — snapshot the bridge handle's relevant state
                // (orientation + swap channel availability) WITHOUT
                // holding the DashMap iterator guard across any
                // .await. Extract bridge_id first, then re-fetch
                // by id inside a tight non-async scope.
                let bridge_id_opt: Option<BridgeId> = {
                    self.cross_bridges
                        .iter()
                        .find(|e| e.value().a == connection_id || e.value().b == connection_id)
                        .map(|e| e.key().clone())
                };
                if let Some(bridge_id) = bridge_id_opt {
                    // Snapshot orientation (no .await held).
                    let orientation_this_is_a = self
                        .cross_bridges
                        .get(&bridge_id)
                        .map(|e| e.value().a == connection_id);
                    let Some(orientation_this_is_a) = orientation_this_is_a else {
                        return Ok(negotiated);
                    };

                    // A2 — direct .await for the peer's stream
                    // lookup (was `block_in_place + block_on`).
                    let peer_codec = if let Ok(adp) = self.adapter_for(&peer) {
                        adp.streams(peer.clone())
                            .await
                            .ok()
                            .and_then(|streams| {
                                streams
                                    .into_iter()
                                    .find(|s| s.kind() == StreamKind::Audio)
                                    .map(|s| s.codec())
                            })
                            .unwrap_or_else(|| audio.clone())
                    } else {
                        audio.clone()
                    };

                    let (a_codec, b_codec) = if orientation_this_is_a {
                        (audio.clone(), peer_codec)
                    } else {
                        (peer_codec, audio.clone())
                    };
                    // Snapshot only cloneable swap state while the map
                    // entry is guarded. Channel backpressure, pump acks,
                    // and graph updates all happen after the guard drops.
                    let swap_controller = self
                        .cross_bridges
                        .get(&bridge_id)
                        .map(|entry| entry.value().swap_controller());
                    let swap_result = match swap_controller {
                        Some(Ok(controller)) => controller.swap_codecs(a_codec, b_codec).await,
                        Some(Err(error)) => Err(error),
                        None => Ok(()),
                    };
                    if let Err(e) = swap_result {
                        metrics::counter!(
                            "uctp_renegotiations_completed_total",
                            "outcome" => "bridge-swap-failed",
                        )
                        .increment(1);
                        warn!(
                            ?connection_id,
                            error = %e,
                            "orchestrator: bridge transcoder hot-swap failed"
                        );
                        return Err(e);
                    } else {
                        metrics::counter!(
                            "uctp_renegotiations_completed_total",
                            "outcome" => "hot-swapped",
                        )
                        .increment(1);
                    }
                }
            }
        }

        Ok(negotiated)
    }

    /// P2 — mute one direction (Send / Receive / Both) on a Connection.
    /// Dispatches through the registered adapter; adapters that don't
    /// implement mute return `RvoipError::NotImplemented`.
    pub async fn mute(&self, connection_id: ConnectionId, direction: MuteDirection) -> Result<()> {
        let adapter = self.adapter_for(&connection_id)?;
        adapter.mute(connection_id, direction).await
    }

    pub async fn unmute(
        &self,
        connection_id: ConnectionId,
        direction: MuteDirection,
    ) -> Result<()> {
        let adapter = self.adapter_for(&connection_id)?;
        adapter.unmute(connection_id, direction).await
    }

    /// P2 — start playback of `source` toward the peer on
    /// `connection_id`. The returned [`PlaybackHandle`] cancels
    /// playback on `.cancel()`.
    ///
    /// For [`AudioSource::TtsRequest`] the provider receives the audio
    /// stream's negotiated codec as [`TtsRequest::destination_codec`]
    /// (`sample_rate_hz` stays `None`). Its declared
    /// [`TtsAudioFormat`] decides delivery: PCM is re-framed to 20 ms and
    /// encoded through the same encoder as [`Self::play_pcm`] (PCMU, PCMA,
    /// feature-enabled Opus); destination-encoded packets are re-stamped
    /// with the stream id, negotiated payload type and RTP timestamps. Both
    /// are paced at one 20 ms frame per 20 ms on a fixed schedule. Output
    /// the destination cannot carry fails here and cancels the provider.
    ///
    /// [`TtsRequest::destination_codec`]: crate::harness::TtsRequest::destination_codec
    /// [`TtsAudioFormat`]: crate::harness::TtsAudioFormat
    pub async fn play_audio(
        &self,
        connection_id: ConnectionId,
        source: AudioSource,
    ) -> Result<PlaybackHandle> {
        let adapter = self.adapter_for(&connection_id)?;
        // Spoken prompts synthesize through the orchestrator's registered
        // TTS providers and pump into the connection's audio stream — the
        // same delivery path AI attachments speak through — so any adapter
        // that exposes streams plays prompts without its own TTS stack.
        // Other sources (recorded URLs) stay with the adapter, which owns
        // fetching and decoding for its transport.
        let AudioSource::TtsRequest {
            provider_ref,
            text,
            voice,
        } = source
        else {
            return adapter.play_audio(connection_id, source).await;
        };
        let tts = self
            .tts_providers
            .get(&provider_ref)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or(RvoipError::AdmissionRejected(
                "play_audio: TTS provider not registered",
            ))?;
        let lifecycle_tickets =
            self.capture_connection_lifecycles(std::slice::from_ref(&connection_id))?;
        let streams = adapter.streams(connection_id.clone()).await?;
        let audio = streams
            .into_iter()
            .find(|stream| stream.kind() == StreamKind::Audio)
            .ok_or(RvoipError::AdmissionRejected(
                "play_audio: connection has no audio stream",
            ))?;
        let frames_out = audio.try_frames_out()?;
        let codec = audio.codec();
        // The provider learns the destination codec; the PCM-rate preference
        // stays unset because an RTP clock rate is not a PCM rate.
        let playback = tts
            .synthesize(crate::harness::TtsRequest {
                voice,
                text,
                sample_rate_hz: None,
                destination_codec: Some(codec.clone()),
            })
            .await?;
        // The guard cancels the provider if its declared output cannot be
        // delivered to this destination.
        let source = TtsPlaybackCancelGuard::new(playback);
        let frames = crate::playback::TtsFrameAdapter::new(
            source.playback().audio_format(),
            audio.id(),
            codec,
        )?;
        self.start_stream_playback(
            &lifecycle_tickets,
            connection_id,
            StreamPlaybackSource::Tts { source, frames },
            frames_out,
        )
    }

    /// Play caller-fed mono PCM through the negotiated audio stream. Supports
    /// PCMU/PCMA and feature-enabled Opus; resamples/upmixes with media-core,
    /// paces 20 ms frames on a fixed schedule, and reports acceptance by the
    /// transport queue.
    /// Completion does not prove peer playout. Negotiation is fixed for this
    /// playback; cancel before renegotiating the connection's audio codec.
    pub async fn play_pcm(
        &self,
        connection_id: ConnectionId,
        source: crate::playback::PcmPlaybackSource,
    ) -> Result<PlaybackHandle> {
        let tickets = self.capture_connection_lifecycles(std::slice::from_ref(&connection_id))?;
        let adapter = self.adapter_for(&connection_id)?;
        let audio = adapter
            .streams(connection_id.clone())
            .await?
            .into_iter()
            .find(|stream| stream.kind() == StreamKind::Audio)
            .ok_or(RvoipError::AdmissionRejected(
                "play_pcm: connection has no audio stream",
            ))?;
        let output = audio.try_frames_out()?;
        let producer = crate::playback::PcmFrameProducer::new(source, audio.id(), audio.codec())?;
        self.start_stream_playback(
            &tickets,
            connection_id,
            StreamPlaybackSource::Pcm(producer),
            output,
        )
    }

    fn start_stream_playback(
        &self,
        tickets: &[ConnectionLifecycleTicket],
        connection_id: ConnectionId,
        mut playback: StreamPlaybackSource,
        frames_out: mpsc::Sender<crate::stream::MediaFrame>,
    ) -> Result<PlaybackHandle> {
        let (handle, mut cancel_rx, completion) =
            PlaybackHandle::new_tracked(crate::ids::PlaybackId::new());
        let id = handle.id().clone();
        let terminal = tokio_util::sync::CancellationToken::new();
        let worker_terminal = terminal.clone();
        let mut route = PlaybackRouteGuard {
            routes: Arc::clone(&self.playback_routes),
            id: id.clone(),
            completion: Some(completion),
        };
        let task = async move {
            let mut pacer = crate::playback::FramePacer::default();
            let outcome = loop {
                let frame = tokio::select! {
                    biased;
                    _ = &mut cancel_rx => break PlaybackOutcome::Cancelled,
                    _ = worker_terminal.cancelled() => break PlaybackOutcome::Cancelled,
                    frame = playback.next_frame() => frame,
                };
                let frame = match frame {
                    Ok(Some(frame)) => frame,
                    Ok(None) => break PlaybackOutcome::Completed,
                    Err(_) => break PlaybackOutcome::Failed,
                };
                let release = pacer.next_release();
                let delivered = tokio::select! {
                    biased;
                    _ = &mut cancel_rx => break PlaybackOutcome::Cancelled,
                    _ = worker_terminal.cancelled() => break PlaybackOutcome::Cancelled,
                    result = async {
                        tokio::time::sleep_until(release).await;
                        frames_out.send(frame).await
                    } => result,
                };
                if delivered.is_err() {
                    break PlaybackOutcome::Failed;
                }
            };
            playback.finish(outcome).await;
            route.finish(outcome);
        };
        // Fence installation against terminal teardown after asynchronous
        // stream lookup and synthesis, and against supervisor drain.
        let guards = self.lock_connection_lifecycles(tickets)?;
        self.playback_tasks.spawn_with_commit(task, || {
            self.playback_routes.insert(id, (connection_id, terminal));
            Ok(())
        })?;
        drop(guards);
        Ok(handle)
    }

    /// Bridge two connections — wires a bidirectional frame pump between
    /// their audio streams, inserting a transcoder when the negotiated
    /// codecs differ. Per INTERFACE_DESIGN.md §10.2.
    ///
    /// Adapters populate audio streams lazily (typically on
    /// `connection.ready`), so a caller that calls
    /// `bridge_connections` immediately from `Event::ConnectionInbound`
    /// may race the stream registration. This method polls for both
    /// streams up to [`Config::bridge_stream_deadline`] before failing
    /// with `AdmissionRejected("no audio stream")`. Set the deadline to
    /// zero in `Config` for strict no-wait behavior.
    ///
    /// Errors:
    /// - `AdmissionRejected` if `a == b` or either is already bridged.
    /// - `ConnectionNotFound` if either connection is unknown.
    /// - `NoAdapterForTransport` if either connection's transport has no adapter.
    /// - `AdmissionRejected("no audio stream")` if either side still has no
    ///   audio `MediaStream` after the deadline.
    /// - `UnsupportedCodec(name)` if a negotiated codec has no PT mapping.
    #[instrument(skip(self), fields(a = %a, b = %b, bridge_id))]
    pub async fn bridge_connections(&self, a: ConnectionId, b: ConnectionId) -> Result<BridgeId> {
        self.bridge_connections_directional_with_data_policy(
            a,
            b,
            DirectionalMediaBridgePlan::bidirectional(),
            Arc::new(PassThroughDataMessageBridgePolicy),
        )
        .await
    }

    /// Bridge media and application data between two exact connections.
    ///
    /// Media uses the same one-source-per-connection graphs as
    /// [`Self::bridge_connections`]. Application data uses independent,
    /// bounded per-direction workers. Adapter-event ingest never waits for
    /// the policy or the target transport, and transformed messages are
    /// validated before dispatch.
    #[instrument(skip(self, data_policy), fields(a = %a, b = %b, bridge_id))]
    pub async fn bridge_connections_with_data_policy(
        &self,
        a: ConnectionId,
        b: ConnectionId,
        data_policy: Arc<dyn DataMessageBridgePolicy>,
    ) -> Result<BridgeId> {
        self.bridge_connections_directional_with_data_policy(
            a,
            b,
            DirectionalMediaBridgePlan::bidirectional(),
            data_policy,
        )
        .await
    }

    /// Bridge only the explicitly enabled media directions while retaining
    /// the standard pass-through application-data route.
    pub async fn bridge_connections_directional(
        &self,
        a: ConnectionId,
        b: ConnectionId,
        media_plan: DirectionalMediaBridgePlan,
    ) -> Result<BridgeId> {
        self.bridge_connections_directional_with_data_policy(
            a,
            b,
            media_plan,
            Arc::new(PassThroughDataMessageBridgePolicy),
        )
        .await
    }

    /// Bridge explicitly enabled media directions plus application data.
    ///
    /// Both Connection streams, codecs, requested destination senders, and
    /// lifecycle tickets are validated before either source receiver is
    /// acquired. A disabled source half is never consumed.
    #[instrument(skip(self, data_policy), fields(a = %a, b = %b, bridge_id))]
    pub async fn bridge_connections_directional_with_data_policy(
        &self,
        a: ConnectionId,
        b: ConnectionId,
        media_plan: DirectionalMediaBridgePlan,
        data_policy: Arc<dyn DataMessageBridgePolicy>,
    ) -> Result<BridgeId> {
        if self
            .connection_lifecycle_tasks
            .draining
            .load(Ordering::Acquire)
        {
            return Err(RvoipError::InvalidState(
                "connection lifecycle supervisor is draining",
            ));
        }
        if a == b {
            return Err(RvoipError::AdmissionRejected(
                "cannot bridge a connection to itself",
            ));
        }
        let lifecycle_tickets = self.capture_connection_lifecycles(&[a.clone(), b.clone()])?;
        let id = BridgeId::new();
        let reservation = self.reserve_cross_bridge(id.clone(), a.clone(), b.clone())?;
        let PreparedCrossBridge {
            mut handle,
            mut data_route,
            media_statuses: statuses,
            data_terminal,
        } = self
            .prepare_cross_bridge_for_commit(
                id.clone(),
                a.clone(),
                b.clone(),
                media_plan,
                data_policy,
                true,
                None,
                crate::bridge::peer_switch::PeerRouteTicket::initial(),
            )
            .await?;
        if let Err(error) = self.validate_connection_lifecycles(&lifecycle_tickets) {
            let (_media, ()) = tokio::join!(handle.stop(), data_route.stop());
            return Err(error);
        }
        let terminal_task = self.cross_bridge_terminal_task(id.clone(), statuses, data_terminal);
        let mut handle = Some(handle);
        let mut data_route = Some(data_route);
        let mut reservation = Some(reservation);
        // Keep the non-Send std::sync lifecycle guards inside this entirely
        // synchronous scope. In particular, the lock-error cleanup awaits
        // below must not retain the Result temporary whose Ok variant contains
        // those guards; public bridge futures are required to remain Send.
        let commit = match self.lock_connection_lifecycles(&lifecycle_tickets) {
            Ok(lifecycle_guards) => {
                let result = self.connection_lifecycle_tasks.spawn_with_commit(
                    terminal_task,
                    || -> Result<()> {
                        self.cross_bridges.insert(
                            id.clone(),
                            handle
                                .take()
                                .expect("prepared bridge is consumed exactly once"),
                        );
                        self.cross_bridge_data_routes.insert(
                            id.clone(),
                            data_route
                                .take()
                                .expect("prepared data route is consumed exactly once"),
                        );
                        reservation
                            .take()
                            .expect("bridge reservation exists until commit")
                            .commit();
                        self.cross_bridges
                            .get(&id)
                            .expect("new bridge exists during commit")
                            .activate_media();
                        self.emit(Event::ConnectionsBridged {
                            bridge_id: id.clone(),
                            a,
                            b,
                            at: Utc::now(),
                        });
                        Ok(())
                    },
                );
                drop(lifecycle_guards);
                result
            }
            Err(error) => Err(error),
        };
        if let Err(error) = commit {
            let mut handle = handle
                .take()
                .expect("failed bridge commit retains its prepared media");
            let mut data_route = data_route
                .take()
                .expect("failed bridge commit retains its prepared data route");
            let (_media, ()) = tokio::join!(handle.stop(), data_route.stop());
            return Err(error);
        }
        Ok(id)
    }

    /// Replace a bridge destination only when both the existing and candidate
    /// transports expose generation-aware delivery queues.
    ///
    /// This is the one-shot form of
    /// [`Self::prepare_transport_fenced_peer_handoff`] followed by a commit
    /// bounded by [`Config::bridge_stream_deadline`].
    pub async fn replace_bridge_destination_transport_fenced(
        &self,
        expected_bridge_id: BridgeId,
        ingress: ConnectionId,
        expected_destination: ConnectionId,
        replacement_destination: ConnectionId,
    ) -> Result<BridgeDestinationReplacement> {
        self.require_transport_fenced_bridge(&expected_bridge_id)?;
        self.require_transport_fenced_audio_stream(&replacement_destination)
            .await?;
        self.replace_bridge_destination(
            expected_bridge_id,
            ingress,
            expected_destination,
            replacement_destination,
        )
        .await
    }

    /// Replace one exact bridge destination while preserving the ingress
    /// Connection and Session.
    ///
    /// The expected bridge ID is a generation fence. Core prepares and waits
    /// for every new media route before one synchronous ownership commit
    /// replaces the old bridge. The returned bridge ID is freshly minted and
    /// must be supplied to a later replacement; replaying the old ID cannot
    /// modify the new generation. The caller remains responsible for ending
    /// the retired destination Connection after this method succeeds.
    ///
    /// This is the one-shot form of the two-phase peer handoff: it prepares
    /// exactly as [`Self::prepare_peer_handoff`] does, except that the
    /// replacement inherits the retiring bridge's media plan and data policy
    /// and `expected_destination` must name the retiring peer, and then
    /// commits with a peer quiescence bounded by
    /// [`Config::bridge_stream_deadline`]. Losing a replacement race to a
    /// concurrent contender is reported as `BridgeNotFound` at every
    /// detection point.
    #[instrument(
        skip(self),
        fields(
            expected_bridge_id = %expected_bridge_id,
            ingress = %ingress,
            expected_destination = %expected_destination,
            replacement_destination = %replacement_destination
        )
    )]
    pub async fn replace_bridge_destination(
        &self,
        expected_bridge_id: BridgeId,
        ingress: ConnectionId,
        expected_destination: ConnectionId,
        replacement_destination: ConnectionId,
    ) -> Result<BridgeDestinationReplacement> {
        let handoff = self
            .prepare_peer_replacement(
                expected_bridge_id,
                ingress,
                Some(&expected_destination),
                replacement_destination,
                None,
            )
            .await?;
        let receipt = self
            .commit_peer_handoff_bounded(handoff, self.config.bridge_stream_deadline)
            .await?;
        Ok(BridgeDestinationReplacement {
            previous_bridge_id: receipt.previous_bridge_id,
            bridge_id: receipt.bridge_id,
            ingress: receipt.retained,
            previous_destination: receipt.source,
            destination: receipt.target,
        })
    }

    /// Prepare a peer handoff, refusing any bridge or replacement transport
    /// that cannot fence transport delivery.
    ///
    /// The original bridge must have been built over generation-aware
    /// delivery queues, and `target`'s audio stream must expose one too;
    /// otherwise `NotImplemented` is returned before anything is reserved.
    /// The preparation itself is [`Self::prepare_peer_handoff`].
    #[instrument(
        skip(self, media_plan, data_policy),
        fields(
            expected_bridge_id = %expected_bridge_id,
            retained = %retained,
            target_connection = %target
        )
    )]
    pub async fn prepare_transport_fenced_peer_handoff(
        &self,
        expected_bridge_id: BridgeId,
        retained: ConnectionId,
        target: ConnectionId,
        media_plan: DirectionalMediaBridgePlan,
        data_policy: Arc<dyn DataMessageBridgePolicy>,
    ) -> Result<PreparedPeerHandoff> {
        self.require_transport_fenced_bridge(&expected_bridge_id)?;
        self.require_transport_fenced_audio_stream(&target).await?;
        let handoff = self
            .prepare_peer_handoff(
                expected_bridge_id,
                retained,
                target,
                media_plan,
                data_policy,
            )
            .await?;
        if !handoff.prepared.handle.peer_transport_fenced {
            handoff.abandon().await;
            return Err(RvoipError::NotImplemented(
                "replacement bridge does not expose a transport delivery fence",
            ));
        }
        Ok(handoff)
    }

    /// Prepare an inactive replacement peer for `retained` while its current
    /// bridge keeps forwarding.
    ///
    /// `expected_bridge_id` is a generation fence; the retiring peer is
    /// derived from that bridge (the endpoint that is not `retained`) and is
    /// reported by [`PreparedPeerHandoff::source_connection`], so a caller
    /// can compare it with its own expectation before committing. The
    /// replacement bridge keeps the original bridge's endpoint orientation.
    ///
    /// `media_plan` is relative to `(retained, target)` and, together with
    /// `data_policy`, applies to the replacement bridge; the one-shot
    /// [`Self::replace_bridge_destination`] passes the retiring bridge's own
    /// plan and policy here. The replacement's media routes are installed and
    /// waited for, its data workers are started, and `target` is reserved
    /// for the pending generation, but no forwarding changes and no event is
    /// emitted until commit. Dropping the result rolls all of that back.
    ///
    /// Legacy streams provide only the graph-level fence; a caller that needs
    /// transport-level cutoff must use
    /// [`Self::prepare_transport_fenced_peer_handoff`].
    ///
    /// Errors:
    /// - `InvalidState` while the lifecycle supervisor is draining.
    /// - `AdmissionRejected` if the connections are not distinct, `retained`
    ///   is not on the expected bridge, the three connections do not share
    ///   one Session, or `target` is already bridged.
    /// - `NotImplemented` if the bridge was not built by the peer-gated path.
    /// - `BridgeNotFound` if the bridge generation is gone or was already
    ///   retired by a competing replacement.
    /// - `ConnectionNotFound` if an endpoint ended during preparation.
    #[instrument(
        skip(self, media_plan, data_policy),
        fields(
            expected_bridge_id = %expected_bridge_id,
            retained = %retained,
            target_connection = %target
        )
    )]
    pub async fn prepare_peer_handoff(
        &self,
        expected_bridge_id: BridgeId,
        retained: ConnectionId,
        target: ConnectionId,
        media_plan: DirectionalMediaBridgePlan,
        data_policy: Arc<dyn DataMessageBridgePolicy>,
    ) -> Result<PreparedPeerHandoff> {
        self.prepare_peer_replacement(
            expected_bridge_id,
            retained,
            None,
            target,
            Some((media_plan, data_policy)),
        )
        .await
    }

    /// Commit a prepared handoff after pausing the retiring peer and waiting
    /// up to `timeout` for its admitted transport deliveries to drain.
    ///
    /// On timeout the retiring peer resumes, the preparation is rolled back,
    /// and `InvalidState` is returned; the original bridge is undisturbed.
    /// A handoff prepared by another `Orchestrator` is refused. Losing the
    /// generation to a concurrent replacement is `BridgeNotFound`.
    pub async fn commit_peer_handoff_with_timeout(
        &self,
        handoff: PreparedPeerHandoff,
        timeout: Duration,
    ) -> Result<BridgeId> {
        self.commit_peer_handoff_with_timeout_and_receipt(handoff, timeout)
            .await
            .map(|receipt| receipt.bridge_id)
    }

    /// [`Self::commit_peer_handoff_with_timeout`] returning the full receipt,
    /// whose `committed_at` is the exact timestamp published on
    /// [`Event::PeerHandoffCommitted`].
    pub async fn commit_peer_handoff_with_timeout_and_receipt(
        &self,
        handoff: PreparedPeerHandoff,
        timeout: Duration,
    ) -> Result<PeerHandoffReceipt> {
        self.commit_peer_handoff_bounded(handoff, timeout).await
    }

    /// [`Self::commit_peer_handoff_with_timeout_and_receipt`], then apply
    /// `disposition` to the retired source Connection in the same operation.
    ///
    /// With [`HandoffSourceDisposition::End`] the source is ended only after
    /// the replacement bridge is published, so the retained Connection hears
    /// the target with no gap. The end runs under the lifecycle supervisor
    /// and is requested exactly once. The end gets whatever the commit left
    /// of `timeout`, and never less than a few seconds, so the source's
    /// hangup is sent rather than cut off. The
    /// receipt is normally returned as soon as the bridge is published; only
    /// if the lifecycle supervisor is at capacity or draining does the end
    /// run before this returns. Cancelling this future after commit cannot
    /// hide the cutover. Watch for the source's
    /// [`Event::ConnectionEnded`] to observe completion. A failed commit
    /// leaves the source untouched.
    pub async fn commit_peer_handoff_with_disposition(
        &self,
        handoff: PreparedPeerHandoff,
        timeout: Duration,
        disposition: HandoffSourceDisposition,
    ) -> Result<PeerHandoffReceipt> {
        let deadline = tokio::time::Instant::now() + timeout;
        let receipt = self.commit_peer_handoff_bounded(handoff, timeout).await?;
        if let HandoffSourceDisposition::End(reason) = disposition {
            self.end_handoff_source(receipt.source.clone(), reason, deadline)
                .await;
        }
        Ok(receipt)
    }

    /// End a handoff's retired source under the lifecycle supervisor, by
    /// `deadline` or [`HANDOFF_SOURCE_END_MIN`] from now, whichever is later.
    /// If the supervisor is at capacity or draining, the end runs inline
    /// instead, so it is never silently skipped.
    async fn end_handoff_source(
        &self,
        source: ConnectionId,
        reason: EndReason,
        deadline: tokio::time::Instant,
    ) {
        let adapter = match self.adapter_for_cleanup(&source) {
            Ok(adapter) => adapter,
            Err(error) => {
                debug!(source = %source, %error, "handoff source already gone");
                return;
            }
        };
        let deadline = deadline.max(tokio::time::Instant::now() + HANDOFF_SOURCE_END_MIN);
        let task_source = source.clone();
        let end = async move {
            match tokio::time::timeout_at(deadline, adapter.end(task_source.clone(), reason)).await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    warn!(source = %task_source, %error, "ending the handoff source failed")
                }
                Err(_) => warn!(
                    source = %task_source,
                    "ending the handoff source did not finish in time"
                ),
            }
        };
        if let Err(end) = self.connection_lifecycle_tasks.try_spawn(end) {
            debug!(
                source = %source,
                "lifecycle supervisor refused the handoff source end; ending it inline"
            );
            end.await;
        }
    }

    /// Commit a prepared handoff without suspending.
    ///
    /// The retiring peer is fenced only if it has no transport delivery in
    /// flight at this instant; a legacy (graph-only) bridge always
    /// qualifies. If a fenced transport is mid-send, the handoff is rolled
    /// back and `InvalidState` is returned so the caller can retry with
    /// [`Self::commit_peer_handoff_with_timeout`]. Retired-route cleanup is
    /// handed to the lifecycle supervisor rather than awaited.
    pub fn commit_peer_handoff(&self, handoff: PreparedPeerHandoff) -> Result<BridgeId> {
        self.commit_peer_handoff_with_receipt(handoff)
            .map(|receipt| receipt.bridge_id)
    }

    /// [`Self::commit_peer_handoff`] returning the full receipt.
    pub fn commit_peer_handoff_with_receipt(
        &self,
        handoff: PreparedPeerHandoff,
    ) -> Result<PeerHandoffReceipt> {
        let mut handoff = handoff;
        if let Err(error) = self.check_peer_handoff_owner(&handoff) {
            // A foreign handoff must roll back on its own Orchestrator; only
            // its reservation and route owners know that Orchestrator.
            handoff.outcome.fail(PeerHandoffFailure::Rejected);
            drop(handoff);
            return Err(error);
        }
        let previous_bridge_id = handoff.previous_bridge_id.clone();
        let quiescence = match poll_once(handoff.expected_peer.quiesce()) {
            Some(Some(guard)) => guard,
            Some(None) => {
                handoff.outcome.fail(PeerHandoffFailure::Superseded);
                self.abandon_peer_handoff_in_background(handoff);
                return Err(RvoipError::BridgeNotFound(previous_bridge_id));
            }
            None => {
                handoff.outcome.fail(PeerHandoffFailure::DeliveryInFlight);
                self.abandon_peer_handoff_in_background(handoff);
                return Err(RvoipError::InvalidState(
                    "bridge transport delivery is in flight; use a bounded handoff commit",
                ));
            }
        };
        let published = self.publish_peer_handoff(handoff);
        drop(quiescence);
        published.map_err(|rejected| {
            let RejectedPeerHandoff {
                error,
                prepared,
                reservation,
                outcome,
            } = rejected;
            self.stop_prepared_bridge_in_background(prepared, reservation, outcome);
            error
        })
    }

    async fn commit_peer_handoff_bounded(
        &self,
        handoff: PreparedPeerHandoff,
        timeout: Duration,
    ) -> Result<PeerHandoffReceipt> {
        let mut handoff = handoff;
        if let Err(error) = self.check_peer_handoff_owner(&handoff) {
            handoff.outcome.fail(PeerHandoffFailure::Rejected);
            handoff.abandon().await;
            return Err(error);
        }
        let previous_bridge_id = handoff.previous_bridge_id.clone();
        // Losing the generation between prepare and commit is not an invalid
        // state; report it as the same `BridgeNotFound` a late contender gets
        // from the registry lookup so callers can classify a glare loss.
        let quiescence = match tokio::time::timeout(timeout, handoff.expected_peer.quiesce()).await
        {
            Ok(Some(guard)) => guard,
            Ok(None) => {
                handoff.outcome.fail(PeerHandoffFailure::Superseded);
                handoff.abandon().await;
                return Err(RvoipError::BridgeNotFound(previous_bridge_id));
            }
            Err(_) => {
                handoff.outcome.fail(PeerHandoffFailure::TimedOut);
                handoff.abandon().await;
                return Err(RvoipError::InvalidState(
                    "bridge transport delivery did not quiesce before replacement",
                ));
            }
        };
        let published = self.publish_peer_handoff(handoff);
        drop(quiescence);
        match published {
            Ok(receipt) => Ok(receipt),
            Err(rejected) => Err(rejected.stop().await),
        }
    }

    fn check_peer_handoff_owner(&self, handoff: &PreparedPeerHandoff) -> Result<()> {
        if Arc::ptr_eq(&handoff.reservation.owners, &self.cross_bridge_owners) {
            Ok(())
        } else {
            Err(RvoipError::InvalidState(
                "handoff belongs to another orchestrator",
            ))
        }
    }

    fn abandon_peer_handoff_in_background(&self, handoff: PreparedPeerHandoff) {
        let PreparedPeerHandoff {
            prepared,
            reservation,
            outcome,
            ..
        } = handoff;
        self.stop_prepared_bridge_in_background(prepared, reservation, outcome);
    }

    /// Retire a prepared-but-unpublished bridge from a synchronous context.
    /// The target reservation is released now, exactly as dropping a
    /// [`PreparedPeerHandoff`] would; route removal converges under the
    /// lifecycle supervisor, and `outcome` reports the failure once it has.
    /// If the supervisor refuses the task, dropping the future drops the
    /// route owners, whose `Drop` implementations remove the routes and abort
    /// the data workers as the fail-closed fallback, and the outcome with
    /// them.
    fn stop_prepared_bridge_in_background(
        &self,
        prepared: PreparedCrossBridge,
        reservation: ReplacementDestinationReservation,
        outcome: PeerHandoffOutcome,
    ) {
        let bridge_id = prepared.handle.id.clone();
        let spawned = self.connection_lifecycle_tasks.spawn(async move {
            prepared.stop().await;
            drop(outcome);
        });
        if !spawned {
            debug!(
                bridge_id = %bridge_id,
                "prepared handoff rollback relied on drop fallbacks while cleanup admission was closed"
            );
        }
        drop(reservation);
    }

    fn require_transport_fenced_bridge(&self, expected_bridge_id: &BridgeId) -> Result<()> {
        if self
            .cross_bridges
            .get(expected_bridge_id)
            .is_some_and(|bridge| bridge.peer_transport_fenced)
        {
            Ok(())
        } else {
            Err(RvoipError::NotImplemented(
                "original bridge does not expose a transport delivery fence",
            ))
        }
    }

    /// Wait up to [`Config::bridge_stream_deadline`] for the Connection's
    /// audio stream and require it to expose a generation-aware peer queue.
    async fn require_transport_fenced_audio_stream(
        &self,
        connection_id: &ConnectionId,
    ) -> Result<()> {
        let adapter = self.adapter_for(connection_id)?;
        let deadline = self.config.bridge_stream_deadline;
        let started = std::time::Instant::now();
        loop {
            let stream = adapter
                .streams(connection_id.clone())
                .await?
                .into_iter()
                .find(|stream| stream.kind() == StreamKind::Audio);
            if let Some(stream) = stream {
                stream.try_peer_frames_out().map_err(|error| match error {
                    RvoipError::NotImplemented(_) => RvoipError::NotImplemented(
                        "replacement transport does not expose a delivery fence",
                    ),
                    other => other,
                })?;
                return Ok(());
            }
            if started.elapsed() >= deadline {
                return Err(RvoipError::AdmissionRejected(
                    "replacement transport has no audio stream within deadline",
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Shared preparation for the one-shot and two-phase replacement paths.
    ///
    /// `expected_source`, when given, must equal the peer derived from the
    /// bridge. `media` overrides the retiring bridge's plan (relative to
    /// `(retained, target)`) and data policy; `None` inherits both.
    async fn prepare_peer_replacement(
        &self,
        expected_bridge_id: BridgeId,
        retained: ConnectionId,
        expected_source: Option<&ConnectionId>,
        target: ConnectionId,
        media: Option<(DirectionalMediaBridgePlan, Arc<dyn DataMessageBridgePolicy>)>,
    ) -> Result<PreparedPeerHandoff> {
        if self
            .connection_lifecycle_tasks
            .draining
            .load(Ordering::Acquire)
        {
            return Err(RvoipError::InvalidState(
                "connection lifecycle supervisor is draining",
            ));
        }
        if retained == target
            || expected_source.is_some_and(|source| source == &retained || source == &target)
        {
            return Err(RvoipError::AdmissionRejected(
                "bridge replacement connections must be distinct",
            ));
        }

        let (old_a, old_b, bridge_plan, expected_peer) =
            self.cross_bridges
                .get(&expected_bridge_id)
                .map(|entry| -> Result<_> {
                    let handle = entry.value();
                    Ok((
                        handle.a.clone(),
                        handle.b.clone(),
                        handle.directional_media_plan()?,
                        {
                            // A bridge with no peer ticket was never transport
                            // fenced, which is a capability error. A ticket that
                            // exists but is no longer active was retired by a
                            // replacement that already committed, which is a lost
                            // race. Keep the two apart so a glare loser reports
                            // the same rejection wherever it is detected.
                            let ticket = handle
                                .peer_route_ticket()
                                .ok_or(RvoipError::NotImplemented(
                                "bridge destination replacement requires a transport-fenced bridge",
                            ))?;
                            if !ticket.is_active() {
                                return Err(RvoipError::BridgeNotFound(expected_bridge_id.clone()));
                            }
                            ticket
                        },
                    ))
                })
                .transpose()?
                .ok_or_else(|| RvoipError::BridgeNotFound(expected_bridge_id.clone()))?;
        // The retiring peer is whichever bridge endpoint is not retained. A
        // caller-supplied expectation is checked against it, never used in
        // its place.
        let (retained_is_a, source) = if old_a == retained {
            (true, old_b.clone())
        } else if old_b == retained {
            (false, old_a.clone())
        } else {
            return Err(RvoipError::AdmissionRejected(
                "bridge replacement endpoints do not match the expected generation",
            ));
        };
        if expected_source.is_some_and(|expected| expected != &source) {
            return Err(RvoipError::AdmissionRejected(
                "bridge replacement endpoints do not match the expected generation",
            ));
        }
        if source == target {
            return Err(RvoipError::AdmissionRejected(
                "bridge replacement connections must be distinct",
            ));
        }
        let (media_plan, data_policy) = match media {
            Some((plan, policy)) => {
                // The caller's plan is relative to (retained, target); the
                // replacement keeps the original (a, b) orientation.
                let plan = if retained_is_a {
                    plan
                } else {
                    DirectionalMediaBridgePlan::new(plan.b_to_a(), plan.a_to_b())?
                };
                (plan, policy)
            }
            None => (
                bridge_plan,
                self.cross_bridge_data_routes
                    .get(&expected_bridge_id)
                    .map(|route| route.policy())
                    .ok_or(RvoipError::InvalidState(
                        "bridge replacement requires its data route",
                    ))?,
            ),
        };

        match (
            self.session_of(&retained),
            self.session_of(&source),
            self.session_of(&target),
        ) {
            (Some(retained_session), Some(source_session), Some(target_session))
                if retained_session == source_session && retained_session == target_session => {}
            // Core has always allowed bridges between registry-only
            // Connections. Preserve that low-level test/embedding surface,
            // while rejecting any partial or cross-Session replacement.
            (None, None, None) => {}
            _ => {
                return Err(RvoipError::AdmissionRejected(
                    "bridge replacement connections must belong to one session",
                ));
            }
        }
        let lifecycle_tickets = self.capture_connection_lifecycles(&[
            retained.clone(),
            source.clone(),
            target.clone(),
        ])?;
        let bridge_id = BridgeId::new();
        let reservation = self.reserve_cross_bridge_replacement_destination(
            &expected_bridge_id,
            &retained,
            &source,
            target.clone(),
            bridge_id.clone(),
        )?;
        let (new_a, new_b) = if retained_is_a {
            (retained.clone(), target.clone())
        } else {
            (target.clone(), retained.clone())
        };
        let replacement_context = ReplacementPreparationContext {
            source: retained.clone(),
            pending_destination: target.clone(),
        };
        // Losing a replacement race is not an invalid state. Another
        // contender committed against this bridge generation, so report the
        // same outcome a late contender already gets from the registry
        // lookup and from `reserve_cross_bridge_replacement_destination`.
        // One classifiable rejection lets a caller re-read the topology and
        // retry instead of having to parse three different reasons.
        let replacement_peer = expected_peer
            .stage()
            .ok_or_else(|| RvoipError::BridgeNotFound(expected_bridge_id.clone()))?;
        let prepared = self
            .prepare_cross_bridge_for_commit(
                bridge_id,
                new_a,
                new_b,
                media_plan,
                data_policy,
                false,
                Some(&replacement_context),
                replacement_peer.clone(),
            )
            .await?;

        if let Err(error) = self.validate_connection_lifecycles(&lifecycle_tickets) {
            prepared.stop().await;
            return Err(error);
        }
        // Stream lookup and route activation suspended above. Live endpoint
        // lifecycles prove the Connections, not the bridge generation, which
        // a concurrent replacement may have retired meanwhile.
        if !expected_peer.is_current() {
            prepared.stop().await;
            return Err(RvoipError::BridgeNotFound(expected_bridge_id));
        }

        self.emit(Event::PeerHandoffStarted {
            previous_bridge_id: expected_bridge_id.clone(),
            retained: retained.clone(),
            source: source.clone(),
            target: target.clone(),
            at: Utc::now(),
        });
        let outcome = PeerHandoffOutcome {
            events: self.events.clone(),
            cross_crate_publisher: self.cross_crate_publisher.clone(),
            previous_bridge_id: expected_bridge_id.clone(),
            target: target.clone(),
            failure: Some(PeerHandoffFailure::Abandoned),
        };
        Ok(PreparedPeerHandoff {
            prepared,
            reservation,
            lifecycle_tickets,
            previous_bridge_id: expected_bridge_id,
            previous_a: old_a,
            previous_b: old_b,
            retained,
            source,
            target,
            expected_peer,
            replacement_peer,
            outcome,
        })
    }

    /// The ownership-fenced publication of a prepared handoff. Never
    /// suspends. The caller must already hold the retiring peer's quiescence.
    fn publish_peer_handoff(
        &self,
        handoff: PreparedPeerHandoff,
    ) -> std::result::Result<PeerHandoffReceipt, RejectedPeerHandoff> {
        let PreparedPeerHandoff {
            prepared,
            reservation,
            lifecycle_tickets,
            previous_bridge_id: expected_bridge_id,
            previous_a: old_a,
            previous_b: old_b,
            retained,
            source,
            target,
            expected_peer,
            replacement_peer,
            mut outcome,
        } = handoff;
        let bridge_id = prepared.handle.id.clone();
        let new_a = prepared.handle.a.clone();
        let new_b = prepared.handle.b.clone();
        let terminal_task = self.cross_bridge_terminal_task(
            bridge_id.clone(),
            prepared.media_statuses.clone(),
            prepared.data_terminal.clone(),
        );
        let mut prepared = Some(prepared);
        let mut reservation = Some(reservation);
        // Set when the commit is refused because a fenced transport still
        // holds a delivery guard.
        let mut delivery_in_flight = false;
        // Keep the non-Send std::sync lifecycle guards inside this entirely
        // synchronous scope so the public commit futures remain Send.
        let commit = match self.lock_connection_lifecycles(&lifecycle_tickets) {
            Ok(lifecycle_guards) => {
                let result = self.connection_lifecycle_tasks.spawn_with_commit(
                    terminal_task,
                    || -> Result<(CrossBridgeHandle, CrossBridgeDataRoute, PeerHandoffReceipt)> {
                        let _ownership_guard = self
                            .bridge_ownership_lock
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let generation_matches = self
                            .cross_bridges
                            .get(&expected_bridge_id)
                            .is_some_and(|current| current.a == old_a && current.b == old_b);
                        let retained_owner_matches = self
                            .cross_bridge_owners
                            .get(&retained)
                            .is_some_and(|owner| owner.value() == &expected_bridge_id);
                        let source_owner_matches = self
                            .cross_bridge_owners
                            .get(&source)
                            .is_some_and(|owner| owner.value() == &expected_bridge_id);
                        if !generation_matches || !retained_owner_matches || !source_owner_matches
                        {
                            return Err(RvoipError::BridgeNotFound(expected_bridge_id.clone()));
                        }
                        let target_owner_matches = self
                            .cross_bridge_owners
                            .get(&target)
                            .is_some_and(|owner| owner.value() == &bridge_id);
                        if !target_owner_matches {
                            return Err(RvoipError::BridgeNotFound(expected_bridge_id.clone()));
                        }
                        if !self
                            .cross_bridge_data_routes
                            .contains_key(&expected_bridge_id)
                        {
                            return Err(RvoipError::InvalidState(
                                "bridge data route ended during replacement",
                            ));
                        }
                        if !replacement_peer.commit_from(&expected_peer) {
                            // Under quiescence the only way to fail is a
                            // generation change. Without it, a fenced
                            // transport may still hold a delivery guard.
                            return Err(if expected_peer.is_current() {
                                delivery_in_flight = true;
                                RvoipError::InvalidState(
                                    "bridge transport delivery is in flight; use a bounded handoff commit",
                                )
                            } else {
                                RvoipError::BridgeNotFound(expected_bridge_id.clone())
                            });
                        }

                        // Fence queued and in-flight application-data work in
                        // the same synchronous generation commit as media.
                        // Removing the route from the registry prevents new
                        // enqueue operations; aborting its workers here keeps
                        // retained messages from reaching the retired peer
                        // after the replacement generation is published.
                        self.cross_bridge_data_routes
                            .get(&expected_bridge_id)
                            .expect("bridge data route was checked under ownership lock")
                            .abort_workers();

                        let PreparedCrossBridge {
                            handle: new_handle,
                            data_route: new_data_route,
                            ..
                        } = prepared
                            .take()
                            .expect("prepared bridge is consumed exactly once");

                        // Every slow/fallible preparation and every generation
                        // check has completed. Forwarding gates are synchronous
                        // and infallible, so old-off/new-on is the linearization
                        // boundary: the candidate was silent before this point
                        // and the retired generation cannot publish afterward.
                        self.cross_bridges
                            .get(&expected_bridge_id)
                            .expect("bridge generation was checked under ownership lock")
                            .deactivate_media();
                        new_handle.activate_media();

                        let (_, old_handle) = self
                            .cross_bridges
                            .remove(&expected_bridge_id)
                            .expect("bridge generation was checked under ownership lock");
                        let (_, old_data_route) = self
                            .cross_bridge_data_routes
                            .remove(&expected_bridge_id)
                            .expect("bridge data route was checked under ownership lock");
                        self.cross_bridges.insert(bridge_id.clone(), new_handle);
                        self.cross_bridge_data_routes
                            .insert(bridge_id.clone(), new_data_route);
                        self.cross_bridge_owners
                            .insert(retained.clone(), bridge_id.clone());
                        self.cross_bridge_owners.remove(&source);
                        reservation
                            .take()
                            .expect("replacement destination reservation exists until commit")
                            .commit();
                        let committed_at = Utc::now();
                        let receipt = PeerHandoffReceipt {
                            previous_bridge_id: expected_bridge_id.clone(),
                            bridge_id: bridge_id.clone(),
                            retained: retained.clone(),
                            source: source.clone(),
                            target: target.clone(),
                            committed_at,
                        };
                        self.emit(Event::PeerHandoffCommitted {
                            previous_bridge_id: expected_bridge_id.clone(),
                            bridge_id: bridge_id.clone(),
                            retained: retained.clone(),
                            source: source.clone(),
                            target: target.clone(),
                            at: committed_at,
                        });
                        self.emit(Event::ConnectionsUnbridged {
                            bridge_id: expected_bridge_id.clone(),
                            at: Utc::now(),
                        });
                        self.emit(Event::ConnectionsBridged {
                            bridge_id: bridge_id.clone(),
                            a: new_a.clone(),
                            b: new_b.clone(),
                            at: Utc::now(),
                        });
                        Ok((old_handle, old_data_route, receipt))
                    },
                );
                drop(lifecycle_guards);
                result
            }
            Err(error) => Err(error),
        };

        let (mut old_handle, mut old_data_route, receipt) = match commit {
            Ok(committed) => {
                outcome.committed();
                committed
            }
            Err(error) => {
                if delivery_in_flight {
                    outcome.fail(PeerHandoffFailure::DeliveryInFlight);
                } else {
                    outcome.fail_with(&error);
                }
                return Err(RejectedPeerHandoff {
                    outcome,
                    error,
                    prepared: prepared
                        .take()
                        .expect("rejected commit retains its prepared bridge"),
                    reservation: reservation
                        .take()
                        .expect("rejected commit retains its target reservation"),
                });
            }
        };

        // There must be no suspension point between publishing the committed
        // generation and returning its receipt. A caller may cancel any
        // future at an `.await`; if retired-route cleanup were awaited here,
        // cancellation could hide a successful cutover and invite the caller
        // to roll domain state back to a bridge that is already retired.
        // Retired resources converge under the bounded lifecycle supervisor.
        let previous_bridge_id = receipt.previous_bridge_id.clone();
        let replacement_bridge_id = receipt.bridge_id.clone();
        let cleanup_spawned = self.connection_lifecycle_tasks.spawn(async move {
            let (media_result, ()) = tokio::join!(old_handle.stop(), old_data_route.stop());
            if let Err(error) = media_result {
                warn!(
                    previous_bridge_id = %previous_bridge_id,
                    new_bridge_id = %replacement_bridge_id,
                    %error,
                    "replacement committed but the retired bridge did not converge cleanly"
                );
            }
        });
        if !cleanup_spawned {
            // Dropping the rejected cleanup future synchronously drops both
            // owners. Their Drop implementations disable/remove media routes
            // and abort data workers as the fail-closed fallback.
            warn!(
                previous_bridge_id = %receipt.previous_bridge_id,
                new_bridge_id = %receipt.bridge_id,
                "replacement committed while retired bridge cleanup admission was closed"
            );
        }

        // Synchronous, so the receipt still returns without suspending.
        self.begin_attachment_follow(&receipt.source, &receipt.target);
        Ok(receipt)
    }

    /// Whether two Connections are bound to the same participant of one
    /// Session.
    fn same_participant(&self, a: &ConnectionId, b: &ConnectionId) -> bool {
        let Some(session_id) = self.session_of(a) else {
            return false;
        };
        self.sessions.get(&session_id).is_some_and(|entry| {
            let session = entry.value().read().expect("sess lock poisoned");
            match (session.connections.get(a), session.connections.get(b)) {
                (Some(a), Some(b)) => a.participant_id == b.participant_id,
                _ => false,
            }
        })
    }

    /// After a committed handoff from `source` to `target` of the same
    /// participant, move that participant's Connection-targeted recordings,
    /// transcriptions and listeners to `target`. Session-targeted ones
    /// already cover `target` as a Session member. A handoff between
    /// different participants moves nothing.
    ///
    /// The ownership switch happens here, synchronously: the source's routes
    /// are marked as moved (so the source ending cannot tear the attachment
    /// down) and the attachment names `target`. Tapping `target` and then
    /// retiring the source's routes runs in the background.
    fn begin_attachment_follow(&self, source: &ConnectionId, target: &ConnectionId) {
        // With no Connection-scoped observer live anywhere, a handoff pays
        // one atomic load here.
        if self.connection_observers.load(Ordering::SeqCst) == 0 {
            return;
        }
        if source == target || !self.same_participant(source, target) {
            return;
        }
        let mut recordings = Vec::new();
        for mut entry in self.recordings.iter_mut() {
            let handle = entry.value_mut();
            if handle.session_id.is_some() || !handle.connection_ids.contains(source) {
                continue;
            }
            for route_id in handle.media.route_ids_for(source) {
                self.retired_tap_routes.insert(route_id);
            }
            handle.connection_ids.retain(|id| id != source);
            if !handle.connection_ids.contains(target) {
                handle.connection_ids.push(target.clone());
            }
            recordings.push(entry.key().clone());
        }
        let mut transcriptions: Vec<(crate::ids::TranscriptionId, Option<Arc<SegmentRun>>)> =
            Vec::new();
        for mut entry in self.transcriptions.iter_mut() {
            let handle = entry.value_mut();
            if handle.session_id.is_some() || !handle.connection_ids.contains(source) {
                continue;
            }
            for route_id in handle.media.route_ids_for(source) {
                self.retired_tap_routes.insert(route_id);
            }
            handle.connection_ids.retain(|id| id != source);
            if !handle.connection_ids.contains(target) {
                handle.connection_ids.push(target.clone());
            }
            let segments = handle.segments.clone();
            transcriptions.push((entry.key().clone(), segments));
        }
        for mut entry in self.listener_tasks.iter_mut() {
            let handle = entry.value_mut();
            let Some(follow) = &handle.follow else {
                continue;
            };
            if !handle.connection_ids.contains(source) {
                continue;
            }
            // The listener's own task marks the source route moved when it
            // handles this, so a send to a stopped listener leaves nothing.
            if follow.moves.send((source.clone(), target.clone())).is_ok() {
                handle.connection_ids.retain(|id| id != source);
                if !handle.connection_ids.contains(target) {
                    handle.connection_ids.push(target.clone());
                }
            }
        }
        // A Connection-targeted recording under a Session is linked to that
        // Session's vCon; it now also covers `target`.
        for mut entry in self.session_recordings.iter_mut() {
            for (recording_id, connection_ids) in entry.value_mut().iter_mut() {
                if recordings.contains(recording_id) && !connection_ids.contains(target) {
                    connection_ids.push(target.clone());
                }
            }
        }
        if recordings.is_empty() && transcriptions.is_empty() {
            return;
        }
        let Some(orchestrator) = self.self_weak.get().and_then(Weak::upgrade) else {
            return;
        };
        // Marked now, not when the move task starts: a source that fails
        // before then must not end a Connection run whose target is about to
        // open. Each mark is released by its move, or by its drop if the move
        // never runs.
        let transcription_moves: Vec<PendingTranscriptionMove> = transcriptions
            .into_iter()
            .map(|(transcription_id, segments)| {
                PendingTranscriptionMove::begin(
                    Arc::clone(&orchestrator),
                    transcription_id,
                    segments,
                )
            })
            .collect();
        let source = source.clone();
        let target = target.clone();
        let spawned = self.connection_lifecycle_tasks.spawn(async move {
            for recording_id in recordings {
                orchestrator
                    .move_recording(&recording_id, &source, &target)
                    .await;
            }
            for pending in transcription_moves {
                let transcription_id = pending.transcription_id.clone();
                orchestrator
                    .move_transcription(&transcription_id, pending, &source, &target)
                    .await;
            }
        });
        if !spawned {
            warn!("handoff attachment move was not admitted while lifecycle tasks drain");
        }
    }

    /// Tap `target` for a recording, then drain and retire its `source`
    /// routes, so frames already accepted from `source` still reach the sink.
    async fn move_recording(
        self: &Arc<Self>,
        recording_id: &crate::ids::RecordingId,
        source: &ConnectionId,
        target: &ConnectionId,
    ) {
        let Some((sink, pause, write_failed)) = self.recordings.get(recording_id).map(|entry| {
            let handle = entry.value();
            (
                Arc::clone(&handle.sink),
                Arc::clone(&handle.pause),
                Arc::clone(&handle.write_failed),
            )
        }) else {
            return;
        };
        let tapped = self.recording_tap_for_connection(target.clone(), 64).await;
        let Some(mut entry) = self.recordings.get_mut(recording_id) else {
            return;
        };
        let mut statuses = Vec::new();
        match tapped {
            Ok((route, receiver)) => {
                statuses.extend(route.status());
                let task = self.spawn_recording_pump(
                    recording_id.clone(),
                    receiver,
                    sink,
                    pause,
                    write_failed,
                );
                entry
                    .value_mut()
                    .media
                    .push_for(target.clone(), route, task);
                self.open_recording_span(recording_id, target);
            }
            Err(error) => warn!(
                recording_id = %recording_id,
                %error,
                "recording could not tap the handoff target"
            ),
        }
        entry
            .value()
            .covered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(target.clone());
        let retired = entry.value_mut().media.take_for(source);
        drop(entry);
        self.supervise_recording_routes(recording_id.clone(), statuses);
        for (mut route, task) in retired {
            if let Some(route) = route.take() {
                let _ = route.drain().await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        }
        // The source's span ends once its queued frames have been written.
        self.close_recording_spans(recording_id, Some(source));
    }

    /// Give a transcription an ASR stream on `target`, then stop its
    /// `source` stream. The source's leg ends with its audio. In a per-segment
    /// run, a target that cannot be given a stream is reported on its own leg
    /// and the source is still stopped; a Connection run left with no leg then
    /// ends with that failure.
    async fn move_transcription(
        self: &Arc<Self>,
        transcription_id: &crate::ids::TranscriptionId,
        mut pending: PendingTranscriptionMove,
        source: &ConnectionId,
        target: &ConnectionId,
    ) {
        let Some((provider, provider_name, stop, segments)) =
            self.transcriptions.get(transcription_id).map(|entry| {
                let handle = entry.value();
                (
                    Arc::clone(&handle.provider),
                    handle.provider_name.clone(),
                    handle.media.shutdown_token(),
                    handle.segments.clone(),
                )
            })
        else {
            return;
        };
        if stop.is_cancelled() {
            return;
        }
        // In a per-segment run the target's audio belongs to the target's
        // participant. A target without one cannot be given a leg.
        let target_context = match &segments {
            Some(_) => self.leg_context(target),
            None => None,
        };
        let segment = match (&segments, &target_context) {
            (Some(run), Some(context)) => Some(SegmentLeg {
                run: Arc::clone(run),
                context: context.clone(),
                gate: None,
            }),
            _ => None,
        };
        let leg_stop = stop.child_token();
        let opened = if segments.is_some() && target_context.is_none() {
            Err(RvoipError::InvalidState(
                "handoff target is not in a session",
            ))
        } else {
            self.open_transcription_leg(
                transcription_id,
                target.clone(),
                &provider,
                &provider_name,
                leg_stop.clone(),
                segment,
            )
            .await
        };
        let Some(mut entry) = self.transcriptions.get_mut(transcription_id) else {
            // The pending mark is released by the guard as this returns.
            leg_stop.cancel();
            // The transcription stopped while the target opened. Its close is
            // tracked, so a drain waits for it as well.
            if let Ok((route, mut task)) = opened {
                drop(route);
                let timeout = self.provider_teardown_timeout();
                self.transcription_teardown_tasks.spawn(async move {
                    if tokio::time::timeout(timeout, &mut task).await.is_err() {
                        task.abort();
                    }
                });
            }
            return;
        };
        let segmented = segments.is_some();
        if let Some(run) = &segments {
            // Before the source is signalled to stop, so its end is its own.
            run.retire_leg(source);
        }
        let mut statuses = Vec::new();
        let mut target_failed = false;
        let handle = entry.value_mut();
        match opened {
            Ok((route, task)) => {
                statuses.extend(route.status().map(|status| (Some(target.clone()), status)));
                handle.media.push_for(target.clone(), route, task);
                handle.leg_stops.insert(target.clone(), leg_stop);
                handle
                    .covered
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(target.clone());
            }
            Err(error) => {
                if segmented {
                    target_failed = true;
                } else {
                    warn!(
                        transcription_id = %transcription_id,
                        %error,
                        "transcription could not open a stream for the handoff target"
                    );
                }
            }
        }
        if let Some(stop) = handle.leg_stops.remove(source) {
            stop.cancel();
        }
        let retired = handle.media.take_for(source);
        // Released here, after the target is current or has failed. If no
        // leg is left, the run ends with its reason, or with OpenFailed when
        // the target never opened.
        let ended = pending.release();
        drop(entry);
        self.supervise_transcription_routes(transcription_id.clone(), statuses);
        if target_failed {
            if let (Some(run), Some(context)) = (&segments, &target_context) {
                run.report_unopened(
                    context,
                    TranscriptionEndReason::Failed(TranscriptionFailure::OpenFailed),
                    |event| self.emit(event),
                );
            }
        }
        if let Some(reason) = ended {
            let reason = if target_failed {
                TranscriptionEndReason::Failed(TranscriptionFailure::OpenFailed)
            } else {
                reason
            };
            self.remove_transcription_owner(transcription_id, reason);
        }
        let deadline = tokio::time::Instant::now() + self.provider_teardown_timeout();
        for (mut route, mut task) in retired {
            if let Some(route) = route.take() {
                let _ = route.remove().await;
            }
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                task.abort();
                // A per-segment run reports a leg that will not close through
                // that leg's own end, so nothing is emitted here.
                if !segmented {
                    self.emit(Event::TranscriptionFailed {
                        transcription_id: transcription_id.clone(),
                        reason: TranscriptionFailure::TeardownTimedOut,
                        at: Utc::now(),
                    });
                }
            }
        }
    }

    /// Prepare installed but silent media routes and bounded data workers
    /// without publishing them into the bridge registry. Callers must
    /// lifecycle-check and activate+commit the returned bundle or stop it on
    /// every error path.
    async fn prepare_cross_bridge_for_commit(
        &self,
        id: BridgeId,
        a: ConnectionId,
        b: ConnectionId,
        media_plan: DirectionalMediaBridgePlan,
        data_policy: Arc<dyn DataMessageBridgePolicy>,
        buffer_before_commit: bool,
        replacement_context: Option<&ReplacementPreparationContext>,
        peer_ticket: crate::bridge::peer_switch::PeerRouteTicket,
    ) -> Result<PreparedCrossBridge> {
        let a_adapter = self.adapter_for(&a)?;
        let b_adapter = self.adapter_for(&b)?;
        let deadline = self.config.bridge_stream_deadline;
        let poll_interval = std::time::Duration::from_millis(50);
        let start = std::time::Instant::now();
        let (a_audio, b_audio) = loop {
            let a_streams = a_adapter.streams(a.clone()).await?;
            let b_streams = b_adapter.streams(b.clone()).await?;
            let a_audio = a_streams
                .into_iter()
                .find(|stream| stream.kind() == StreamKind::Audio);
            let b_audio = b_streams
                .into_iter()
                .find(|stream| stream.kind() == StreamKind::Audio);
            match (a_audio, b_audio) {
                (Some(a_stream), Some(b_stream)) => break (a_stream, b_stream),
                _ if start.elapsed() >= deadline => {
                    return Err(RvoipError::AdmissionRejected(
                        "no audio stream on one or both connections within deadline",
                    ));
                }
                _ => {
                    #[cfg(feature = "test-hooks")]
                    if replacement_context.is_some() {
                        self.wait_at_replacement_preparation_test_gate(
                            ReplacementPreparationBoundary::StreamAvailabilityRetryDelay,
                        )
                        .await?;
                    }
                    tokio::time::sleep(poll_interval).await;
                }
            }
        };

        let a_codec = a_audio.codec();
        let b_codec = b_audio.codec();
        validate_bridge_codec_admission(&a_codec)?;
        validate_bridge_codec_admission(&b_codec)?;
        let a_out = if media_plan.b_to_a() {
            Some(crate::media_graph::MediaSinkTarget::for_stream(
                a_audio.as_ref(),
            )?)
        } else {
            None
        };
        let b_out = if media_plan.a_to_b() {
            Some(crate::media_graph::MediaSinkTarget::for_stream(
                b_audio.as_ref(),
            )?)
        } else {
            None
        };
        let peer_transport_fenced = [a_out.as_ref(), b_out.as_ref()]
            .into_iter()
            .flatten()
            .all(crate::media_graph::MediaSinkTarget::is_transport_fenced);
        if [a_out.as_ref(), b_out.as_ref()]
            .into_iter()
            .flatten()
            .any(crate::media_graph::MediaSinkTarget::is_closed)
        {
            return Err(RvoipError::InvalidState(
                "bridge media target is already closed",
            ));
        }

        let (a_source_graph, b_source_graph) = self
            .media_graphs_for_directional_bridge(
                a.clone(),
                Arc::clone(&a_audio),
                b.clone(),
                Arc::clone(&b_audio),
                media_plan,
                replacement_context,
            )
            .await?;
        let mut a_to_b = None;
        if let Some(b_out) = b_out {
            let graph =
                a_source_graph.expect("validated A-to-B plan initializes the A source graph");
            let route = graph.add_dormant_peer_sink_target(
                b_codec.clone(),
                b_out,
                peer_ticket.clone(),
                buffer_before_commit,
            )?;
            if let Some(context) = replacement_context {
                debug_assert!(
                    (a == context.source && b == context.pending_destination)
                        || (a == context.pending_destination && b == context.source),
                    "replacement preparation endpoints must match bridge endpoints"
                );
                #[cfg(feature = "test-hooks")]
                self.wait_at_replacement_preparation_test_gate(if a == context.source {
                    ReplacementPreparationBoundary::SourceToPendingRouteActivation
                } else {
                    ReplacementPreparationBoundary::PendingToSourceRouteActivation
                })
                .await?;
            }
            if route.wait_active().await.is_err() {
                let _ = route.remove().await;
                return Err(RvoipError::InvalidState(
                    "A-to-B bridge route terminated during setup",
                ));
            }
            a_to_b = Some((graph, route));
        }
        let mut b_to_a = None;
        if let Some(a_out) = a_out {
            let graph =
                b_source_graph.expect("validated B-to-A plan initializes the B source graph");
            let route = match graph.add_dormant_peer_sink_target(
                a_codec,
                a_out,
                peer_ticket.clone(),
                buffer_before_commit,
            ) {
                Ok(route) => route,
                Err(error) => {
                    if let Some((_, route)) = a_to_b.take() {
                        let _ = route.remove().await;
                    }
                    return Err(error);
                }
            };
            if let Some(context) = replacement_context {
                debug_assert!(
                    (a == context.source && b == context.pending_destination)
                        || (a == context.pending_destination && b == context.source),
                    "replacement preparation endpoints must match bridge endpoints"
                );
                #[cfg(feature = "test-hooks")]
                self.wait_at_replacement_preparation_test_gate(if b == context.source {
                    ReplacementPreparationBoundary::SourceToPendingRouteActivation
                } else {
                    ReplacementPreparationBoundary::PendingToSourceRouteActivation
                })
                .await?;
            }
            if route.wait_active().await.is_err() {
                let a_route = a_to_b.take().map(|(_, route)| route);
                let (a_result, b_result) = tokio::join!(
                    async move {
                        match a_route {
                            Some(route) => route.remove().await,
                            None => Ok(false),
                        }
                    },
                    route.remove()
                );
                let _ = (a_result, b_result);
                return Err(RvoipError::InvalidState(
                    "B-to-A bridge route terminated during setup",
                ));
            }
            b_to_a = Some((graph, route));
        }

        let mut handle = CrossBridgeHandle::with_directional_managed_media_graphs(
            id,
            a.clone(),
            b.clone(),
            a_to_b,
            b_to_a,
        );
        handle.peer_ticket = Some(peer_ticket);
        handle.peer_transport_fenced = peer_transport_fenced;
        // A keyframe request from a leg's peer is about media that leg
        // *sends*, which originates on the other leg: forward it there, only
        // for directions that carry media. Inactive until the handle's media
        // is activated at commit.
        let keyframe_directions = [
            media_plan.a_to_b().then_some((&b_audio, &a_audio)),
            media_plan.b_to_a().then_some((&a_audio, &b_audio)),
        ];
        handle.keyframe_relay = crate::bridge::keyframe_relay::KeyframeRelay::start(
            keyframe_directions.into_iter().flatten(),
            crate::bridge::keyframe_relay::DEFAULT_KEYFRAME_REQUEST_INTERVAL,
        );
        let media_statuses = handle.managed_media_route_statuses();
        debug_assert!(
            !media_statuses.is_empty(),
            "validated bridge has a media route"
        );
        let data_route = CrossBridgeDataRoute::new(
            a,
            b,
            Arc::clone(&a_adapter),
            Arc::clone(&b_adapter),
            data_policy,
        );
        let data_terminal = data_route.terminal_status();
        Ok(PreparedCrossBridge {
            handle,
            data_route,
            media_statuses,
            data_terminal,
        })
    }

    async fn media_graphs_for_directional_bridge(
        &self,
        a: ConnectionId,
        a_stream: Arc<dyn crate::stream::MediaStream>,
        b: ConnectionId,
        b_stream: Arc<dyn crate::stream::MediaStream>,
        media_plan: DirectionalMediaBridgePlan,
        replacement_context: Option<&ReplacementPreparationContext>,
    ) -> Result<(Option<MediaGraphHandle>, Option<MediaGraphHandle>)> {
        let mut bridge_policy = directional_bridge_media_graph_policy(
            self.connection_transport(&a)?,
            self.connection_transport(&b)?,
        );
        // An unpaced application stream (for example Webex BYOVA or Vapi in
        // ordered mode) needs every frame in order: hold the source instead
        // of dropping. The shorter declared stall budget wins.
        bridge_policy.backpressure_stall_timeout = [
            a_stream.lossless_delivery_stall_timeout(),
            b_stream.lossless_delivery_stall_timeout(),
        ]
        .into_iter()
        .flatten()
        .min();
        let a_lane = a_stream.media_lane();
        let b_lane = b_stream.media_lane();
        let lane_inline = bridge_lane_inline_delivery(
            self.config.lane_inline_graph_delivery,
            a_lane.as_ref(),
            b_lane.as_ref(),
        );
        let mut sources = Vec::with_capacity(2);
        if media_plan.a_to_b() {
            sources.push(DirectionalGraphSource {
                is_a: true,
                connection_id: a,
                codec: a_stream.codec(),
                stream: a_stream,
                policy: bridge_policy.clone(),
                placement: media_graph_placement(a_lane.clone(), b_lane.clone()),
                lane_inline,
            });
        }
        if media_plan.b_to_a() {
            sources.push(DirectionalGraphSource {
                is_a: false,
                connection_id: b,
                codec: b_stream.codec(),
                stream: b_stream,
                policy: bridge_policy,
                placement: media_graph_placement(b_lane, a_lane),
                lane_inline,
            });
        }
        sources.sort_by(|left, right| left.connection_id.cmp(&right.connection_id));

        // Owned guards avoid self-referential lock/guard storage and remain
        // Send while a later stable-order lock is awaited.
        let init_locks = sources
            .iter()
            .map(|source| {
                (
                    source.connection_id.clone(),
                    self.media_graph_inits
                        .entry(source.connection_id.clone())
                        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                        .clone(),
                )
            })
            .collect::<Vec<_>>();
        let mut _init_guards = Vec::with_capacity(init_locks.len());
        for (connection_id, lock) in init_locks {
            if let Some(context) = replacement_context {
                debug_assert!(
                    connection_id == context.source || connection_id == context.pending_destination,
                    "replacement graph source must be source or pending destination"
                );
                #[cfg(feature = "test-hooks")]
                self.wait_at_replacement_preparation_test_gate(
                    if connection_id == context.source {
                        ReplacementPreparationBoundary::SourceMediaGraphInitLock
                    } else {
                        ReplacementPreparationBoundary::PendingMediaGraphInitLock
                    },
                )
                .await?;
            }
            _init_guards.push(lock.lock_owned().await);
        }

        // A concurrent broadcast or listener may have installed one of the
        // graphs before these locks were acquired. Recheck under the locks and
        // reserve only the still-missing sources.
        let mut a_graph = None;
        let mut b_graph = None;
        let mut missing = Vec::with_capacity(sources.len());
        for source in sources {
            if let Some(graph) = self
                .media_graphs
                .get(&source.connection_id)
                .map(|entry| entry.value().clone())
            {
                if source.is_a {
                    a_graph = Some(graph);
                } else {
                    b_graph = Some(graph);
                }
            } else {
                validate_media_graph_codec(&source.codec)?;
                missing.push(source);
            }
        }
        if missing.is_empty() {
            return Ok((a_graph, b_graph));
        }

        let missing_ids = missing
            .iter()
            .map(|source| source.connection_id.clone())
            .collect::<Vec<_>>();
        let lifecycle_tickets = self.capture_connection_lifecycles(&missing_ids)?;
        self.ensure_operational_event_stream_healthy()?;

        let mut reserved = Vec::with_capacity(missing.len());
        for source in missing {
            let transport = self.connection_transport(&source.connection_id)?;
            let lifecycle = lifecycle_tickets
                .iter()
                .find(|ticket| ticket.connection_id == source.connection_id)
                .cloned()
                .expect("captured lifecycle exists for each missing graph source");
            // Every reservation remains rollback-capable in this vector until
            // all missing sources have been reserved successfully.
            let receiver = source.stream.reserve_frames_in()?;
            reserved.push(ReservedDirectionalGraphSource {
                source,
                transport,
                lifecycle,
                receiver,
            });
        }

        // Prevent a terminal lifecycle transition from racing graph ownership
        // commit. No await occurs while these std::sync guards are held.
        let lifecycle_guards = self.lock_connection_lifecycles(&lifecycle_tickets)?;
        let mut created = Vec::with_capacity(reserved.len());
        for reserved_source in reserved {
            let connection_id = reserved_source.source.connection_id.clone();
            let codec = reserved_source.source.codec;
            let policy = reserved_source.source.policy;
            let placement = reserved_source.source.placement;
            let lane_inline = reserved_source.source.lane_inline;
            let receiver = reserved_source.receiver.commit();
            let graph =
                start_directional_media_graph(receiver, codec, policy, placement, lane_inline)
                    .expect("directional graph codec was validated before receiver commit");
            self.media_graphs
                .insert(connection_id.clone(), graph.clone());
            if let Err(error) = self.supervise_media_activity(
                connection_id.clone(),
                reserved_source.transport,
                reserved_source.lifecycle,
                graph.subscribe_activity(),
            ) {
                for created_id in created {
                    if let Some((_, stale)) = self.media_graphs.remove(&created_id) {
                        stale.shutdown();
                    }
                }
                if let Some((_, stale)) = self.media_graphs.remove(&connection_id) {
                    stale.shutdown();
                }
                return Err(error);
            }
            if reserved_source.source.is_a {
                a_graph = Some(graph);
            } else {
                b_graph = Some(graph);
            }
            created.push(connection_id);
        }
        drop(lifecycle_guards);
        Ok((a_graph, b_graph))
    }

    /// Return the reusable media graph for a Connection, creating it from the
    /// Connection's audio stream on first use. Broadcast adapters call this
    /// method to attach a sink without stealing frames from an active bridge.
    pub async fn media_graph_for_connection(
        &self,
        connection_id: ConnectionId,
    ) -> Result<MediaGraphHandle> {
        let adapter = self.adapter_for(&connection_id)?;
        if let Some(graph) = self.media_graphs.get(&connection_id) {
            return Ok(graph.value().clone());
        }
        let stream = adapter
            .streams(connection_id.clone())
            .await?
            .into_iter()
            .find(|stream| stream.kind() == StreamKind::Audio)
            .ok_or(RvoipError::AdmissionRejected("no audio stream"))?;
        self.media_graph_for_stream(connection_id, stream).await
    }

    async fn media_graph_for_stream(
        &self,
        connection_id: ConnectionId,
        stream: Arc<dyn crate::stream::MediaStream>,
    ) -> Result<MediaGraphHandle> {
        if let Some(graph) = self.media_graphs.get(&connection_id) {
            return Ok(graph.value().clone());
        }
        // Serialize first-use only for this Connection so concurrent
        // bridge/broadcast requests cannot both take its single receiver,
        // without coupling independent calls to one global mutex.
        let init_lock = self
            .media_graph_inits
            .entry(connection_id.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = init_lock.lock().await;
        if let Some(graph) = self.media_graphs.get(&connection_id) {
            return Ok(graph.value().clone());
        }
        let codec = stream.codec();
        // Validation must precede the destructive single-consumer take. Once
        // acquired, a receiver cannot be put back into a MediaStream.
        validate_media_graph_codec(&codec)?;
        let transport = self.connection_transport(&connection_id)?;
        let mut lifecycles =
            self.capture_connection_lifecycles(std::slice::from_ref(&connection_id))?;
        let lifecycle = lifecycles
            .pop()
            .expect("one connection lifecycle was captured");
        // A listener, broadcast or recording graph has no single target: it
        // runs on the source's lane if the source hosts reader graphs.
        let placement = media_graph_placement(stream.media_lane(), None);
        let source = stream.try_frames_in()?;
        let graph = start_media_graph_on(
            source,
            codec,
            MediaGraphPolicy::default(),
            placement.as_ref(),
        )?;
        self.media_graphs
            .insert(connection_id.clone(), graph.clone());
        if let Err(error) = self.supervise_media_activity(
            connection_id.clone(),
            transport,
            lifecycle,
            graph.subscribe_activity(),
        ) {
            if let Some((_, stale)) = self.media_graphs.remove(&connection_id) {
                stale.shutdown();
            }
            return Err(error);
        }
        // The adapter stream lookup above is asynchronous. A disconnect may
        // have removed the Connection while it was in flight; insert first,
        // then revalidate so either this path or `forget_connection` observes
        // and shuts down the graph in every interleaving.
        if !self.connections.contains_key(&connection_id) {
            if let Some((_, stale)) = self.media_graphs.remove(&connection_id) {
                stale.shutdown();
            }
            return Err(RvoipError::ConnectionNotFound(connection_id));
        }
        Ok(graph)
    }

    fn supervise_media_activity(
        &self,
        connection_id: ConnectionId,
        transport: Transport,
        lifecycle: ConnectionLifecycleTicket,
        mut activity: tokio::sync::watch::Receiver<
            Option<crate::media_graph::MediaGraphActivityObservation>,
        >,
    ) -> Result<()> {
        if self.operational_event_stream.get().is_none() {
            return Ok(());
        }
        self.ensure_operational_event_stream_healthy()?;
        let owner = self
            .self_weak
            .get()
            .expect("orchestrator self reference is initialized")
            .clone();
        let spawned = self.connection_lifecycle_tasks.spawn(async move {
            let mut generation = 0_u64;
            let mut delivered_source_frames = 0_u64;
            while activity.changed().await.is_ok() {
                let Some(orchestrator) = owner.upgrade() else {
                    break;
                };
                // Terminal handlers use the same lock. The lifecycle check
                // below therefore either publishes before terminal or sees
                // the retired exact ticket and exits; it can never resurrect
                // activity after an Ended/Failed event.
                let _operational_order = orchestrator.operational_event_order.lock().await;
                let observation = activity.borrow_and_update().clone();
                let Some(observation) = observation else {
                    continue;
                };
                match orchestrator.media_activity_lifecycle_decision(&lifecycle, transport) {
                    MediaActivityLifecycleDecision::Publish => {}
                    MediaActivityLifecycleDecision::AwaitConnected => continue,
                    MediaActivityLifecycleDecision::Retired => break,
                }
                let Some(next_generation) = generation.checked_add(1) else {
                    if let Some(stream) = orchestrator.operational_event_stream.get() {
                        stream.mark_degraded(OperationalEventStreamFailure::SequenceExhausted);
                    }
                    break;
                };
                let delivered = orchestrator
                    .emit_operational(
                        connection_id.clone(),
                        transport,
                        observation.observed_at,
                        OperationalEventKind::MediaActivity {
                            generation: next_generation,
                        },
                    )
                    .await;
                if !delivered {
                    break;
                }
                generation = next_generation;
                let coalesced = observation
                    .source_frames
                    .saturating_sub(delivered_source_frames)
                    .saturating_sub(1);
                delivered_source_frames = observation.source_frames;
                metrics::counter!("rvoip_core_media_activity_events_total").increment(1);
                metrics::counter!("rvoip_core_media_activity_coalesced_frames_total")
                    .increment(coalesced);
            }
            debug!(
                ?transport,
                ?connection_id,
                generation,
                "media activity observer stopped"
            );
        });
        if spawned {
            Ok(())
        } else if self
            .connection_lifecycle_tasks
            .draining
            .load(Ordering::Acquire)
        {
            Err(RvoipError::InvalidState(
                "connection lifecycle supervisor is draining",
            ))
        } else {
            metrics::counter!(
                "rvoip_core_media_activity_observer_rejections_total",
                "reason" => "capacity"
            )
            .increment(1);
            Err(RvoipError::AdmissionRejected(
                "connection lifecycle task capacity is full",
            ))
        }
    }

    /// Attach a bounded observer channel to a Connection's reusable source
    /// graph. The returned route owns its graph membership and removes itself
    /// on drop, which makes attachment cancellation leak-free.
    async fn media_tap_for_connection(
        &self,
        connection_id: ConnectionId,
        channel_capacity: usize,
    ) -> Result<(
        MediaTapRoute,
        tokio::sync::mpsc::Receiver<crate::stream::MediaFrame>,
    )> {
        let graph = self.media_graph_for_connection(connection_id).await?;
        let source_codec = graph.latest_snapshot().source_codec;
        let (target, receiver) = tokio::sync::mpsc::channel(channel_capacity.max(1));
        let route = graph.add_managed_sink(source_codec, target)?;
        route
            .wait_active()
            .await
            .map_err(|_| RvoipError::InvalidState("media graph route terminated during setup"))?;
        Ok((MediaTapRoute::new(route), receiver))
    }

    /// Attach a recording consumer whose graph queue is drained during an
    /// explicit stop or source shutdown. The caller must keep consuming the
    /// returned receiver while `ManagedMediaRoute::drain` runs.
    async fn recording_tap_for_connection(
        &self,
        connection_id: ConnectionId,
        channel_capacity: usize,
    ) -> Result<(
        MediaTapRoute,
        tokio::sync::mpsc::Receiver<crate::stream::MediaFrame>,
    )> {
        let graph = self.media_graph_for_connection(connection_id).await?;
        let source_codec = graph.latest_snapshot().source_codec;
        let (target, receiver) = tokio::sync::mpsc::channel(channel_capacity.max(1));
        let route = graph.add_recording_sink(source_codec, target)?;
        route
            .wait_active()
            .await
            .map_err(|_| RvoipError::InvalidState("media graph route terminated during setup"))?;
        Ok((MediaTapRoute::new(route), receiver))
    }

    /// Return the latest retained operational snapshot for a connection's
    /// reusable source graph. The snapshot is aggregate-safe and contains no
    /// tenant, participant, or packet payload data.
    /// Discard queued media on a connection's graph — barge-in.
    ///
    /// Audio already queued for playout is stale the moment the far party
    /// starts speaking. Without this the jitter-buffer depth becomes the
    /// barge-in latency floor: the agent keeps talking for the buffer's worth
    /// of time after the caller interrupts. Asterisk (`FLUSH_MEDIA`), Twilio
    /// (`clear`) and jambonz (`killAudio`) all expose the same primitive.
    ///
    /// Returns the number of frames discarded, or `None` if the connection has
    /// no media graph.
    pub async fn flush_media_graph(&self, connection_id: &ConnectionId) -> Option<usize> {
        let graph = self
            .media_graphs
            .get(connection_id)
            .map(|entry| entry.value().clone())?;
        graph.flush_sinks_and_wait().await.ok()
    }

    pub fn media_graph_latest_snapshot(
        &self,
        connection_id: &ConnectionId,
    ) -> Option<crate::media_graph::MediaGraphSnapshot> {
        self.media_graphs
            .get(connection_id)
            .map(|graph| graph.value().latest_snapshot())
    }

    /// Place a barrier on the graph actor and return a current operational
    /// snapshot. The handle is cloned before awaiting so no route-table guard
    /// is held across the asynchronous boundary.
    pub async fn media_graph_snapshot(
        &self,
        connection_id: &ConnectionId,
    ) -> Option<crate::media_graph::MediaGraphSnapshot> {
        let graph = self
            .media_graphs
            .get(connection_id)
            .map(|entry| entry.value().clone())?;
        Some(graph.snapshot().await)
    }

    /// Attach an arbitrary destination to a Connection's source graph.
    pub async fn attach_media_sink(
        &self,
        connection_id: ConnectionId,
        codec: crate::capability::CodecInfo,
        target: tokio::sync::mpsc::Sender<crate::stream::MediaFrame>,
    ) -> Result<crate::ids::MediaRouteId> {
        let _ = self.adapter_for(&connection_id)?;
        let lifecycle_tickets =
            self.capture_connection_lifecycles(std::slice::from_ref(&connection_id))?;
        let graph = self.media_graph_for_connection(connection_id).await?;
        let route_id = graph.add_sink(codec, target)?;
        if let Err(error) = await_media_route(&graph, &route_id).await {
            let _ = graph.remove_sink_and_wait(route_id).await;
            return Err(error);
        }
        if let Err(error) = self.validate_connection_lifecycles(&lifecycle_tickets) {
            let _ = graph.remove_sink_and_wait(route_id).await;
            return Err(error);
        }
        let lifecycle_error = match self.lock_connection_lifecycles(&lifecycle_tickets) {
            Ok(guards) => {
                drop(guards);
                None
            }
            Err(error) => Some(error),
        };
        if let Some(error) = lifecycle_error {
            let _ = graph.remove_sink_and_wait(route_id).await;
            return Err(error);
        }
        Ok(route_id)
    }

    /// Feed a broadcast publisher from a Connection's audio source through a
    /// managed MediaGraph route.
    ///
    /// The route is a normal graph sink in [`BroadcastPublisher::codec`]
    /// whose target is [`BroadcastPublisher::frames_out`]. The graph owns the
    /// Connection's source receiver, so bridges, recorders and other
    /// publishers keep reading it, and publishers sharing a codec share one
    /// transcode. The returned handle owns the route only: closing or
    /// dropping it detaches the publisher without shutting the publisher
    /// down.
    ///
    /// Fails without creating a graph when the publisher's codec is not
    /// supported by the media graph, and fails when the publisher's frame
    /// input is already closed or the Connection ends during setup.
    ///
    /// [`BroadcastPublisher::codec`]: crate::broadcast::BroadcastPublisher::codec
    /// [`BroadcastPublisher::frames_out`]: crate::broadcast::BroadcastPublisher::frames_out
    pub async fn attach_broadcast_publisher(
        &self,
        connection_id: ConnectionId,
        publisher: Arc<dyn crate::broadcast::BroadcastPublisher>,
    ) -> Result<crate::managed_broadcast::ManagedBroadcastRoute> {
        let codec = publisher.codec();
        // Reject an unsupported codec before creating the source graph: a
        // first graph creation consumes the MediaStream's single receiver.
        validate_media_graph_codec(&codec)?;
        let target = publisher.frames_out();
        if target.is_closed() {
            return Err(RvoipError::InvalidState(
                "broadcast publisher frame input is closed",
            ));
        }
        let _ = self.adapter_for(&connection_id)?;
        let lifecycle_tickets =
            self.capture_connection_lifecycles(std::slice::from_ref(&connection_id))?;
        let graph = self
            .media_graph_for_connection(connection_id.clone())
            .await?;
        let route = graph.add_managed_sink(codec, target)?;
        if route.wait_active().await.is_err() {
            return Err(RvoipError::InvalidState(
                "broadcast media route terminated during setup",
            ));
        }
        if let Err(error) = self.validate_connection_lifecycles(&lifecycle_tickets) {
            let _ = route.remove().await;
            return Err(error);
        }
        let lifecycle_error = match self.lock_connection_lifecycles(&lifecycle_tickets) {
            Ok(guards) => {
                drop(guards);
                None
            }
            Err(error) => Some(error),
        };
        if let Some(error) = lifecycle_error {
            let _ = route.remove().await;
            return Err(error);
        }
        Ok(crate::managed_broadcast::ManagedBroadcastRoute::new(
            connection_id,
            publisher,
            route,
        ))
    }

    /// Publish a Connection's reusable audio source under a canonical
    /// Session/Stream identity for the existing subscription fanout path.
    ///
    /// The returned lease owns a bounded MediaGraph sink, the publisher
    /// registry generation, and its fanout task. It never acquires the source
    /// MediaStream receiver directly, so bridges, recorders, and other
    /// publishers can consume the same source graph concurrently.
    pub async fn register_virtual_publisher(
        self: &Arc<Self>,
        source_connection_id: ConnectionId,
        descriptor: crate::virtual_publisher::VirtualPublisherDescriptor,
    ) -> Result<crate::virtual_publisher::ManagedVirtualPublisher> {
        self.register_virtual_publisher_inner(source_connection_id, descriptor, None)
            .await
    }

    /// Publish a Connection's reusable audio source using an explicit target
    /// codec for the logical publisher.
    ///
    /// The target is installed as a normal MediaGraph sink. Publishers with
    /// the same target codec therefore reuse the graph's codec group and each
    /// source frame is transcoded at most once for that group. The publisher
    /// registry advertises the target codec, not the source codec.
    pub async fn register_virtual_publisher_with_codec(
        self: &Arc<Self>,
        source_connection_id: ConnectionId,
        descriptor: crate::virtual_publisher::VirtualPublisherDescriptor,
        target_codec: crate::capability::CodecInfo,
    ) -> Result<crate::virtual_publisher::ManagedVirtualPublisher> {
        // Reject an unsupported target before creating the source graph. A
        // first graph creation consumes the MediaStream's single receiver.
        validate_media_graph_codec(&target_codec)?;
        self.register_virtual_publisher_inner(source_connection_id, descriptor, Some(target_codec))
            .await
    }

    async fn register_virtual_publisher_inner(
        self: &Arc<Self>,
        source_connection_id: ConnectionId,
        descriptor: crate::virtual_publisher::VirtualPublisherDescriptor,
        target_codec: Option<crate::capability::CodecInfo>,
    ) -> Result<crate::virtual_publisher::ManagedVirtualPublisher> {
        if descriptor.session_id.as_str().is_empty()
            || descriptor.stream_id.as_str().is_empty()
            || descriptor.participant.trim().is_empty()
        {
            return Err(RvoipError::InvalidState(
                "virtual publisher identity fields must be non-empty",
            ));
        }

        let _ = self.adapter_for(&source_connection_id)?;
        let lifecycle_tickets =
            self.capture_connection_lifecycles(std::slice::from_ref(&source_connection_id))?;
        let graph = self
            .media_graph_for_connection(source_connection_id.clone())
            .await?;
        let codec = target_codec.unwrap_or_else(|| graph.latest_snapshot().source_codec);
        let (target, frames) = tokio::sync::mpsc::channel(
            crate::virtual_publisher::DEFAULT_VIRTUAL_PUBLISHER_QUEUE_CAPACITY,
        );
        let route = graph.add_managed_sink(codec.clone(), target)?;
        if route.wait_active().await.is_err() {
            return Err(RvoipError::InvalidState(
                "virtual publisher media route terminated during setup",
            ));
        }
        if let Err(error) = self.validate_connection_lifecycles(&lifecycle_tickets) {
            let _ = route.remove().await;
            return Err(error);
        }

        // Keep every std::sync lifecycle guard inside a synchronous helper.
        // A failed finalization returns only Send-owned values, so cleanup can
        // be awaited without retaining a lock guard (or its Result temporary)
        // in this public future.
        match self.finalize_virtual_publisher_registration(
            source_connection_id,
            descriptor,
            route,
            frames,
            codec,
            &lifecycle_tickets,
        ) {
            Ok(publisher) => Ok(publisher),
            Err((route, error)) => {
                let _ = route.remove().await;
                Err(error)
            }
        }
    }

    fn finalize_virtual_publisher_registration(
        self: &Arc<Self>,
        source_connection_id: ConnectionId,
        descriptor: crate::virtual_publisher::VirtualPublisherDescriptor,
        route: crate::media_graph::ManagedMediaRoute,
        frames: tokio::sync::mpsc::Receiver<crate::stream::MediaFrame>,
        codec: crate::capability::CodecInfo,
        lifecycle_tickets: &[ConnectionLifecycleTicket],
    ) -> std::result::Result<
        crate::virtual_publisher::ManagedVirtualPublisher,
        (crate::media_graph::ManagedMediaRoute, RvoipError),
    > {
        let lifecycle_guards = match self.lock_connection_lifecycles(lifecycle_tickets) {
            Ok(guards) => guards,
            Err(error) => return Err((route, error)),
        };
        let registry = self.publisher_registry();
        let registration_id = match registry.register_managed(
            descriptor.session_id.clone(),
            descriptor.stream_id.to_string(),
            crate::subscriptions::PublisherEntry {
                connection: source_connection_id.clone(),
                participant: descriptor.participant.clone(),
                kind: "audio".to_string(),
                codec: Some(codec),
            },
        ) {
            Ok(registration_id) => registration_id,
            Err(_) => {
                return Err((
                    route,
                    RvoipError::AdmissionRejected("virtual publisher stream is already registered"),
                ));
            }
        };
        let publisher = crate::virtual_publisher::ManagedVirtualPublisher::start(
            Arc::downgrade(self),
            source_connection_id,
            descriptor,
            route,
            frames,
            registry,
            registration_id,
        );
        drop(lifecycle_guards);
        Ok(publisher)
    }

    pub fn detach_media_sink(
        &self,
        connection_id: &ConnectionId,
        route_id: crate::ids::MediaRouteId,
    ) -> bool {
        self.media_graphs
            .get(connection_id)
            .is_some_and(|graph| graph.remove_sink(route_id))
    }

    pub async fn unbridge_connections(&self, bridge_id: BridgeId) -> Result<()> {
        // Cross-transport bridges first. Do not publish success until both
        // media directions have acknowledged removal or pump termination.
        if self.remove_cross_bridge_internal(&bridge_id).await? {
            self.emit(Event::ConnectionsUnbridged {
                bridge_id,
                at: Utc::now(),
            });
            return Ok(());
        }
        // SIP-fast-path BridgeManager.
        match self.bridges.remove(&bridge_id) {
            Some(_handle) => {
                // Drop tears down the bridge synchronously.
                self.emit(Event::ConnectionsUnbridged {
                    bridge_id,
                    at: Utc::now(),
                });
                Ok(())
            }
            None => Err(RvoipError::BridgeNotFound(bridge_id)),
        }
    }
}

/// Prove that a negotiated stream has both an RTP payload label and a codec
/// implementation before the bridge acquires either stream's single-consumer
/// receiver. Dynamic codecs such as AMR-WB have no conventional payload type,
/// so their negotiated value must be considered here.
fn validate_bridge_codec_admission(codec: &CodecInfo) -> Result<()> {
    resolve_payload_type(codec).ok_or_else(|| RvoipError::UnsupportedCodec(codec.name.clone()))?;
    validate_media_graph_codec(codec)
}

fn principal_has_complete_owner(principal: &AuthenticatedPrincipal) -> bool {
    !principal.subject.trim().is_empty()
        && principal
            .issuer
            .as_deref()
            .is_some_and(|issuer| !issuer.trim().is_empty())
        && principal
            .tenant
            .as_deref()
            .is_some_and(|tenant| !tenant.trim().is_empty())
}

fn principal_scopes_match_assurance(principal: &AuthenticatedPrincipal) -> bool {
    match &principal.assurance {
        crate::identity::IdentityAssurance::TaskScoped { scopes, .. }
        | crate::identity::IdentityAssurance::UserAuthorized { scopes, .. } => {
            principal.scopes.as_slice() == scopes.as_slice()
        }
        _ => principal.scopes.is_empty(),
    }
}

// Allow forwarding the `RejectReason` argument from older call sites that
// already had it imported. Re-exported for consumer convenience.
pub use crate::adapter::RejectReason as InboundRejectReason;

/// P6 — tenant-id lookup keyed on the freshly-inserted Conversation.
/// Cheap: one DashMap get + one RwLock read.
fn tenant_id_for_index(
    conversations: &Arc<DashMap<ConversationId, Arc<RwLock<Conversation>>>>,
    id: &ConversationId,
) -> TenantId {
    conversations
        .get(id)
        .map(|e| {
            e.value()
                .read()
                .expect("conv lock poisoned")
                .tenant_id
                .clone()
        })
        .unwrap_or_default()
}

/// `MediaGraphHandle::add_sink` is deliberately nonblocking. Orchestrator
/// operations have a stronger contract: once bridge/attach returns, the route
/// must already be active so the caller's first frame is not lost while the
/// graph actor is still processing its command queue.
async fn await_media_route(graph: &MediaGraphHandle, route_id: &MediaRouteId) -> Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        if graph
            .snapshot()
            .await
            .sinks
            .iter()
            .any(|sink| &sink.route_id == route_id)
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(RvoipError::InvalidState(
                "media graph route activation timed out",
            ));
        }
        tokio::task::yield_now().await;
    }
}

#[cfg(test)]
mod cross_crate_publisher_tests {
    use super::*;
    use rvoip_infra_common::events::cross_crate::RvoipCoreCrossCrateEvent;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Semaphore as TokioSemaphore;

    #[tokio::test]
    async fn prepared_outbound_cleanup_completion_is_sticky_for_all_waiters() {
        let capacity = Arc::new(Semaphore::new(1));
        let permit = capacity.try_acquire_owned().expect("test cleanup capacity");
        let shared = Arc::new(PreparedOutboundShared::new(permit));

        let first = {
            let shared = Arc::clone(&shared);
            tokio::spawn(async move { shared.wait_for_cleanup().await })
        };
        let second = {
            let shared = Arc::clone(&shared);
            tokio::spawn(async move { shared.wait_for_cleanup().await })
        };
        tokio::task::yield_now().await;

        shared
            .decision
            .store(PREPARED_OUTBOUND_ABORTED, Ordering::Release);
        shared.cleanup_complete.cancel();

        tokio::time::timeout(Duration::from_secs(1), async {
            first.await.expect("first cleanup waiter");
            second.await.expect("second cleanup waiter");
        })
        .await
        .expect("registered cleanup waiters must wake");

        tokio::time::timeout(Duration::from_millis(25), shared.wait_for_cleanup())
            .await
            .expect("a waiter created after completion must not miss it");
    }

    #[test]
    fn amazon_connect_directional_bridges_tolerate_startup_backpressure() {
        for (left, right) in [
            (Transport::Sip, Transport::AmazonConnect),
            (Transport::AmazonConnect, Transport::Sip),
        ] {
            let default = MediaGraphPolicy::default();
            let policy = directional_bridge_media_graph_policy(left, right);
            assert_eq!(
                policy.minimum_eviction_samples,
                AMAZON_CONNECT_MINIMUM_EVICTION_SAMPLES
            );
            // The Connect policy overrides only minimum_eviction_samples, so the
            // queue sizes must track the default rather than a literal. Asserting
            // the v0.3.5 values here is what broke when the default moved to 25.
            assert_eq!(policy.sink_queue_frames, default.sink_queue_frames);
            assert_eq!(
                policy.pre_sink_buffer_frames,
                default.pre_sink_buffer_frames
            );
        }
    }

    #[test]
    fn ordinary_directional_bridges_retain_default_eviction_policy() {
        let default = MediaGraphPolicy::default();
        let policy = directional_bridge_media_graph_policy(Transport::Sip, Transport::WebRtc);
        assert_eq!(
            policy.minimum_eviction_samples,
            default.minimum_eviction_samples
        );
        assert_eq!(policy.sink_queue_frames, default.sink_queue_frames);
        assert_eq!(
            policy.pre_sink_buffer_frames,
            default.pre_sink_buffer_frames
        );
    }

    #[cfg(feature = "amr-wb")]
    #[test]
    fn bridge_codec_admission_accepts_negotiated_amr_wb_and_rejects_incomplete_metadata() {
        let valid = CodecInfo {
            name: "AMR-WB".into(),
            clock_rate_hz: 16_000,
            channels: 1,
            fmtp: Some("octet-align=1".into()),
            payload_type: Some(105),
        };
        validate_bridge_codec_admission(&valid)
            .expect("negotiated AMR-WB payload type 105 must be bridgeable");

        let missing_payload = CodecInfo {
            payload_type: None,
            ..valid.clone()
        };
        assert!(matches!(
            validate_bridge_codec_admission(&missing_payload),
            Err(RvoipError::UnsupportedCodec(codec)) if codec == "AMR-WB"
        ));

        let malformed_fmtp = CodecInfo {
            fmtp: Some("octet-align=invalid".into()),
            ..valid
        };
        assert!(matches!(
            validate_bridge_codec_admission(&malformed_fmtp),
            Err(RvoipError::UnsupportedCodec(codec)) if codec == "AMR-WB"
        ));
    }

    struct RecordingSink {
        events: Mutex<Vec<String>>,
        block_first: AtomicBool,
        first_started: TokioSemaphore,
        release_first: TokioSemaphore,
        delivered: TokioSemaphore,
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    impl RecordingSink {
        fn new(block_first: bool) -> Self {
            Self {
                events: Mutex::new(Vec::new()),
                block_first: AtomicBool::new(block_first),
                first_started: TokioSemaphore::new(0),
                release_first: TokioSemaphore::new(0),
                delivered: TokioSemaphore::new(0),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
            }
        }

        fn event_ids(&self) -> Vec<String> {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    #[async_trait::async_trait]
    impl CrossCrateEventSink for RecordingSink {
        async fn publish(&self, event: RvoipCrossCrateEvent) -> std::result::Result<(), String> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);

            if self.block_first.swap(false, Ordering::SeqCst) {
                self.first_started.add_permits(1);
                let permit = self
                    .release_first
                    .acquire()
                    .await
                    .map_err(|error| error.to_string())?;
                permit.forget();
            }

            let id = match event {
                RvoipCrossCrateEvent::Core(RvoipCoreCrossCrateEvent::ConnectionInbound {
                    connection_id,
                }) => connection_id,
                _ => return Err("unexpected cross-crate test event".to_owned()),
            };
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(id);
            self.active.fetch_sub(1, Ordering::SeqCst);
            self.delivered.add_permits(1);
            Ok(())
        }
    }

    fn inbound_event(id: &str) -> Event {
        Event::ConnectionInbound {
            connection_id: ConnectionId::from_string(id),
            at: Utc::now(),
        }
    }

    async fn consume_permits(semaphore: &TokioSemaphore, count: u32) {
        let permit = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            semaphore.acquire_many(count),
        )
        .await
        .expect("timed out waiting for event publication")
        .expect("test semaphore closed");
        permit.forget();
    }

    #[tokio::test]
    async fn cross_crate_publisher_preserves_fifo_with_one_worker() {
        let sink = Arc::new(RecordingSink::new(false));
        let publisher = CrossCrateEventPublisher::with_capacity(sink.clone(), 8);

        for id in ["one", "two", "three"] {
            assert_eq!(
                publisher.enqueue(inbound_event(id).to_cross_crate()),
                CrossCrateEnqueueResult::Enqueued
            );
        }
        consume_permits(&sink.delivered, 3).await;

        assert_eq!(sink.event_ids(), ["one", "two", "three"]);
        assert_eq!(sink.max_active.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn saturation_drops_cross_crate_only_and_keeps_in_process_delivery() {
        let sink = Arc::new(RecordingSink::new(true));
        let publisher = CrossCrateEventPublisher::with_capacity(sink.clone(), 2);
        let (events, _) = broadcast::channel(8);
        let mut in_process = events.subscribe();

        let _ = Orchestrator::emit_to_channels(&events, Some(&publisher), inbound_event("one"));
        consume_permits(&sink.first_started, 1).await;
        let _ = Orchestrator::emit_to_channels(&events, Some(&publisher), inbound_event("two"));
        let _ = Orchestrator::emit_to_channels(&events, Some(&publisher), inbound_event("three"));
        assert_eq!(
            Orchestrator::emit_to_channels(&events, Some(&publisher), inbound_event("four")),
            Some(CrossCrateEnqueueResult::DroppedFull)
        );
        // Even an event rejected by the cross-crate queue must remain visible
        // on the rich, in-process bus.

        sink.release_first.add_permits(1);
        consume_permits(&sink.delivered, 3).await;
        assert_eq!(sink.event_ids(), ["one", "two", "three"]);

        let mut observed = Vec::new();
        for _ in 0..4 {
            let event = tokio::time::timeout(std::time::Duration::from_secs(1), in_process.recv())
                .await
                .expect("timed out waiting for in-process event")
                .expect("in-process event bus closed");
            let Event::ConnectionInbound { connection_id, .. } = event else {
                panic!("unexpected in-process event");
            };
            observed.push(connection_id.to_string());
        }
        assert_eq!(observed, ["one", "two", "three", "four"]);
    }

    fn install_stream_wait_lifecycle(
        orchestrator: &Orchestrator,
        connection_id: &ConnectionId,
    ) -> ConnectionLifecycleTicket {
        orchestrator.connections.insert(
            connection_id.clone(),
            ConnectionEntry {
                transport: Transport::Sip,
                direction: Direction::Inbound,
                principal: None,
                inbound_context: None,
                inbound_context_retired: false,
                inbound_publication: InboundPublicationState::Unseen,
                inbound_admission_terminal: None,
                staged_inbound_data: None,
                normalized_lifecycle_was_visible: false,
                deferred_authentication: None,
                deferred_principal_authentication: None,
                end_request: ConnectionEndRequest::None,
            },
        );
        assert!(orchestrator.ensure_connection_lifecycle(connection_id));
        orchestrator
            .capture_stream_wait_context(connection_id)
            .expect("capture active wait lifecycle")
            .0
    }

    #[test]
    fn stream_wait_revalidation_distinguishes_terminal_generation() {
        let orchestrator = Orchestrator::new(Config::default());
        let connection_id = ConnectionId::new();
        let lifecycle = install_stream_wait_lifecycle(&orchestrator, &connection_id);
        {
            let mut state = lifecycle
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.generation += 1;
            state.active = false;
            state.retired = true;
        }
        orchestrator.connections.remove(&connection_id);

        assert_eq!(
            orchestrator.validate_stream_wait_lifecycle(&lifecycle),
            Err(StreamWaitError::ConnectionTerminated)
        );
    }

    #[test]
    fn stream_wait_revalidation_distinguishes_replaced_generation() {
        let orchestrator = Orchestrator::new(Config::default());
        let connection_id = ConnectionId::new();
        let lifecycle = install_stream_wait_lifecycle(&orchestrator, &connection_id);
        orchestrator.connection_lifecycles.insert(
            connection_id,
            Arc::new(Mutex::new(ConnectionLifecycleState {
                generation: lifecycle.generation + 1,
                active: true,
                retired: false,
                admission_outcomes_notified: HashSet::new(),
                operational_connected_emitted: false,
                outbound_peer_dependency: None,
            })),
        );

        assert_eq!(
            orchestrator.validate_stream_wait_lifecycle(&lifecycle),
            Err(StreamWaitError::GenerationReplaced)
        );
    }
}

#[cfg(test)]
mod periodic_worker_tests {
    use super::*;

    #[tokio::test]
    async fn duplicate_startup_is_bounded_and_drain_is_terminal() {
        let core = Orchestrator::new(Config::default());
        for _ in 0..10 {
            core.try_spawn_media_quality_sampler(Duration::from_secs(60))
                .unwrap();
            core.try_spawn_idle_closer(Duration::from_secs(60)).unwrap();
            core.try_spawn_capacity_scheduler().unwrap();
        }
        assert_eq!(core.periodic_task_count(), 3);
        core.drain_periodic_tasks().await;
        assert_eq!(core.periodic_task_count(), 0);
        core.drain_periodic_tasks().await;
        assert!(core.try_spawn_capacity_scheduler().is_err());
    }

    #[tokio::test]
    async fn periodic_tasks_do_not_keep_the_orchestrator_alive() {
        let core = Orchestrator::new(Config::default());
        core.try_spawn_media_quality_sampler(Duration::from_secs(60))
            .unwrap();
        core.try_spawn_idle_closer(Duration::from_secs(60)).unwrap();
        core.try_spawn_capacity_scheduler().unwrap();
        let weak = Arc::downgrade(&core);
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        drop(core);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn quality_averages_optional_rtcp_fields_only_over_streams_that_carry_them() {
        use crate::stream::QualitySnapshot;
        assert!(average_quality_snapshots(&[]).is_none());
        let with_rtcp = QualitySnapshot {
            jitter_ms: 10.0,
            packet_loss_pct: 2.0,
            mos: Some(4.0),
            rtt_ms: Some(40.0),
            remote_packet_loss_pct: Some(5.0),
            remote_jitter_ms: Some(8.0),
        };
        let local_only = QualitySnapshot {
            jitter_ms: 20.0,
            packet_loss_pct: 4.0,
            ..QualitySnapshot::default()
        };
        let averaged = average_quality_snapshots(&[with_rtcp, local_only]).unwrap();
        assert_eq!(averaged.jitter_ms, 15.0);
        assert_eq!(averaged.packet_loss_pct, 3.0);
        assert_eq!(averaged.mos, Some(4.0));
        assert_eq!(averaged.rtt_ms, Some(40.0));
        assert_eq!(averaged.remote_packet_loss_pct, Some(5.0));
        assert_eq!(averaged.remote_jitter_ms, Some(8.0));
        let none = average_quality_snapshots(&[QualitySnapshot::default()]).unwrap();
        assert_eq!(none.rtt_ms, None);
        assert_eq!(none.remote_packet_loss_pct, None);
    }

    #[tokio::test]
    async fn zero_intervals_are_rejected_without_spawning() {
        let core = Orchestrator::new(Config {
            capacity_report_interval: Some(Duration::ZERO),
            ..Config::default()
        });
        assert!(core
            .try_spawn_media_quality_sampler(Duration::ZERO)
            .is_err());
        assert!(core.try_spawn_idle_closer(Duration::ZERO).is_err());
        assert!(core.try_spawn_capacity_scheduler().is_err());
        assert_eq!(core.periodic_task_count(), 0);
    }

    #[tokio::test]
    async fn exited_periodic_worker_is_restarted_by_the_next_start_request() {
        let core = Orchestrator::new(Config {
            capacity_report_interval: Some(Duration::from_millis(10)),
            ..Config::default()
        });
        // A capacity worker that dies (here: panics) must not leave the kind
        // marked as running forever.
        core.start_periodic_task(PeriodicTaskKind::Capacity, async {
            panic!("simulated periodic worker panic");
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while core.periodic_task_count() != 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("panicking periodic worker should finish");

        let mut events = core.subscribe_events();
        core.try_spawn_capacity_scheduler().unwrap();
        assert_eq!(core.periodic_task_count(), 1, "replacement worker runs");
        let report = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(Event::CapacityReport { .. }) = events.recv().await {
                    return;
                }
            }
        })
        .await;
        assert!(report.is_ok(), "restarted capacity worker must emit");
        core.drain_periodic_tasks().await;
    }

    /// The idle closer is aborted by periodic drain. That is only safe while
    /// a non-forcing close completes within a single poll, so an abort can
    /// never interleave with it. Pin that invariant.
    #[tokio::test]
    async fn non_forcing_close_completes_in_one_poll_so_idle_closer_abort_is_safe() {
        use std::future::Future as _;
        use std::task::{Context, Poll, Waker};

        let core = Orchestrator::new(Config::default());
        let idle = core
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::Ephemeral { idle_close_secs: 0 },
                HashMap::new(),
            )
            .await
            .unwrap();
        let busy = core
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::Ephemeral { idle_close_secs: 0 },
                HashMap::new(),
            )
            .await
            .unwrap();
        core.start_session(busy.clone(), SessionMedium::Voice, Vec::new())
            .await
            .unwrap();

        let mut cx = Context::from_waker(Waker::noop());
        let mut close_idle = std::pin::pin!(core.close_conversation(idle.clone(), false));
        assert!(matches!(
            close_idle.as_mut().poll(&mut cx),
            Poll::Ready(Ok(()))
        ));
        let mut close_busy = std::pin::pin!(core.close_conversation(busy, false));
        assert!(matches!(
            close_busy.as_mut().poll(&mut cx),
            Poll::Ready(Err(_))
        ));
    }

    #[tokio::test]
    async fn lifecycle_shutdown_also_joins_periodic_tasks() {
        let core = Orchestrator::new(Config::default());
        core.try_spawn_capacity_scheduler().unwrap();
        core.drain_connection_lifecycle_tasks().await;
        assert_eq!(core.periodic_task_count(), 0);
    }
}

#[cfg(test)]
mod tenant_quota_reconciliation_tests {
    use super::*;
    use crate::config::TenantQuotas;

    fn limits(n: usize) -> TenantQuotas {
        TenantQuotas {
            max_concurrent_recordings: Some(n),
            max_concurrent_ai_sessions: Some(n),
            ..Default::default()
        }
    }

    #[test]
    fn repeated_limits_and_growth_account_for_held_permits() {
        let core = Orchestrator::new(Config::default());
        let tenant = TenantId::new();
        core.set_tenant_quotas(tenant.clone(), limits(10)).unwrap();
        let recording = core.recording_sems.get(&tenant).unwrap().clone();
        let ai = core.ai_sems.get(&tenant).unwrap().clone();
        let _recording = recording.clone().try_acquire_many_owned(3).unwrap();
        let _ai = ai.clone().try_acquire_many_owned(3).unwrap();
        for _ in 0..10 {
            core.set_tenant_quotas(tenant.clone(), limits(10)).unwrap();
        }
        assert_eq!(recording.available_permits(), 7);
        assert_eq!(ai.available_permits(), 7);
        core.set_tenant_quotas(tenant, limits(12)).unwrap();
        assert_eq!(recording.available_permits(), 9);
        assert_eq!(ai.available_permits(), 9);
    }

    #[test]
    fn shrink_is_rejected_even_when_requested_limit_exceeds_available_permits() {
        let core = Orchestrator::new(Config::default());
        let tenant = TenantId::new();
        core.set_tenant_quotas(tenant.clone(), limits(10)).unwrap();
        let sem = core.ai_sems.get(&tenant).unwrap().clone();
        let _held = sem.clone().try_acquire_many_owned(8).unwrap();
        assert!(core.set_tenant_quotas(tenant.clone(), limits(5)).is_err());
        assert_eq!(sem.available_permits(), 2);
        assert_eq!(
            core.tenant_quotas
                .get(&tenant)
                .unwrap()
                .max_concurrent_ai_sessions,
            Some(10)
        );
    }

    #[test]
    fn rejected_second_limit_does_not_partially_grow_the_first() {
        let core = Orchestrator::new(Config::default());
        let tenant = TenantId::new();
        core.set_tenant_quotas(tenant.clone(), limits(10)).unwrap();
        let _held = core
            .ai_sems
            .get(&tenant)
            .unwrap()
            .clone()
            .try_acquire_owned()
            .unwrap();
        let result = core.set_tenant_quotas(
            tenant.clone(),
            TenantQuotas {
                max_concurrent_recordings: Some(20),
                max_concurrent_ai_sessions: Some(5),
                ..Default::default()
            },
        );
        assert!(result.is_err());
        assert_eq!(
            core.recording_sems
                .get(&tenant)
                .unwrap()
                .available_permits(),
            10
        );
        assert!(core
            .set_tenant_quotas(tenant, limits(Semaphore::MAX_PERMITS + 1))
            .is_err());
    }

    #[test]
    fn drained_limits_can_shrink_and_be_removed() {
        let core = Orchestrator::new(Config::default());
        let tenant = TenantId::new();
        core.set_tenant_quotas(tenant.clone(), limits(10)).unwrap();
        core.set_tenant_quotas(tenant.clone(), limits(2)).unwrap();
        assert_eq!(
            core.recording_sems
                .get(&tenant)
                .unwrap()
                .available_permits(),
            2
        );
        core.set_tenant_quotas(tenant.clone(), TenantQuotas::default())
            .unwrap();
        assert!(!core.recording_sems.contains_key(&tenant));
        assert!(!core.ai_sems.contains_key(&tenant));
    }

    #[test]
    fn concurrent_identical_updates_do_not_inflate_capacity() {
        let core = Orchestrator::new(Config::default());
        let tenant = TenantId::new();
        core.set_tenant_quotas(tenant.clone(), limits(10)).unwrap();
        let sem = core.recording_sems.get(&tenant).unwrap().clone();
        let _held = sem.clone().try_acquire_many_owned(3).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let core = core.clone();
                let tenant = tenant.clone();
                std::thread::spawn(move || {
                    for _ in 0..100 {
                        core.set_tenant_quotas(tenant.clone(), limits(10)).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(sem.available_permits(), 7);
    }
}

#[cfg(test)]
mod bounded_lifecycle_tests {
    use super::*;

    /// Retained (connection lifecycle, session, conversation) rows.
    fn retained_rows(core: &Orchestrator) -> (usize, usize, usize) {
        (
            core.connection_lifecycles.len(),
            core.sessions.len(),
            core.conversations.len(),
        )
    }

    /// Cross-crate sink that calls back into registry-locking orchestrator
    /// APIs while handling each published event, then reports completion.
    struct ReentrantSink {
        core: OnceLock<Weak<Orchestrator>>,
        done: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl CrossCrateEventSink for ReentrantSink {
        async fn publish(&self, _event: RvoipCrossCrateEvent) -> std::result::Result<(), String> {
            if let Some(core) = self.core.get().and_then(Weak::upgrade) {
                let _ = core.connection_id_budget_usage();
                let _ = core.release_closed_conversation(&ConversationId::from_string("absent"));
            }
            self.done.notify_one();
            Ok(())
        }
    }

    /// Regression guard: cross-crate delivery that re-enters registry-locking
    /// APIs must not deadlock against bounded conversation/session creation.
    /// Delivery is queued to a separate task, so this also passes when the
    /// event is emitted under the registry lock; it pins the contract rather
    /// than proving the lock-scope change.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reentrant_cross_crate_sink_does_not_deadlock_bounded_creation() {
        let sink = Arc::new(ReentrantSink {
            core: OnceLock::new(),
            done: tokio::sync::Notify::new(),
        });
        let core = Orchestrator::new_with_cross_crate_sink(Config::default(), sink.clone());
        sink.core.set(Arc::downgrade(&core)).unwrap();
        core.configure_bounded_connection_lifecycles(8).unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            let conversation = core
                .open_conversation(
                    TenantId::new(),
                    ConversationPolicy::default(),
                    HashMap::new(),
                )
                .await
                .unwrap();
            sink.done.notified().await;
            core.start_session(conversation, SessionMedium::Voice, Vec::new())
                .await
                .unwrap();
            sink.done.notified().await;
        })
        .await
        .expect("re-entrant event delivery deadlocked bounded creation");
    }

    #[tokio::test]
    async fn bounded_lifecycle_churn_exceeds_old_lifetime_cap_without_reuse() {
        let core = Orchestrator::new(Config::default());
        core.configure_bounded_connection_lifecycles(4).unwrap();
        let survivor = ConnectionId::new();
        assert!(core.track_connection(&survivor, Transport::Sip, None));
        let old = ConnectionId::new();
        assert!(core.track_connection(&old, Transport::Sip, None));
        let stale = core
            .capture_connection_lifecycles(&[old.clone()])
            .unwrap()
            .remove(0);
        let ended = core.begin_connection_teardown(&old, InboundAdmissionTermination::RemoteEnded);
        core.finish_connection_teardown(&old, ended).await;
        assert_eq!(core.connection_id_budget_usage(), (1, 4));
        assert!(core.validate_connection_lifecycles(&[stale]).is_err());
        assert!(!core.track_connection(&old, Transport::Sip, None));
        assert!(!core.track_connection(
            &ConnectionId::from_string(old.as_str()),
            Transport::Sip,
            None
        ));
        let mut previous = old.to_string();
        for _ in 0..270_000 {
            let id = ConnectionId::new();
            assert!(
                id.as_str() > previous.as_str(),
                "minted counter must never wrap or repeat"
            );
            previous = id.to_string();
            assert!(core.track_connection(&id, Transport::Sip, None));
            assert_eq!(core.connection_id_budget_usage(), (2, 4));
            let ended =
                core.begin_connection_teardown(&id, InboundAdmissionTermination::RemoteEnded);
            core.finish_connection_teardown(&id, ended).await;
            assert_eq!(core.connection_id_budget_usage(), (1, 4));
        }
        assert!(core.capture_connection_lifecycles(&[survivor]).is_ok());
        assert!(core.configure_bounded_connection_lifecycles(8).is_err());
    }

    #[tokio::test]
    async fn terminal_before_originate_and_serialized_identity_cannot_revive() {
        let core = Orchestrator::new(Config::default());
        core.configure_bounded_connection_lifecycles(2).unwrap();
        let id = ConnectionId::new();
        let ended = core.begin_connection_teardown(&id, InboundAdmissionTermination::RemoteEnded);
        core.finish_connection_teardown(&id, ended).await;
        assert!(core.claim_outbound_connection(&id, Transport::Sip).is_err());
        let fresh = ConnectionId::new();
        let ticket = core
            .claim_outbound_connection(&fresh, Transport::Sip)
            .unwrap();
        // A lookup-only command ID must retire the canonical capability too.
        let lookup = ConnectionId::from_string(fresh.as_str());
        let ended =
            core.begin_connection_teardown(&lookup, InboundAdmissionTermination::RemoteEnded);
        core.finish_connection_teardown(&lookup, ended).await;
        assert!(fresh.lifecycle_retired());
        assert!(core.validate_connection_lifecycles(&[ticket]).is_err());
        assert!(core
            .claim_outbound_connection(&fresh, Transport::Sip)
            .is_err());
        assert_eq!(retained_rows(&core), (0, 0, 0));
    }

    #[tokio::test]
    async fn model_capacity_is_enforced_and_reclaimed_without_conversation_reuse() {
        let core = Orchestrator::new(Config {
            capture_session_vcon: false,
            ..Config::default()
        });
        core.configure_bounded_connection_lifecycles(2).unwrap();
        let tenant = TenantId::new();
        let policy = ConversationPolicy::Ephemeral {
            idle_close_secs: 30,
        };
        let first = core
            .open_conversation(tenant.clone(), policy.clone(), HashMap::new())
            .await
            .unwrap();
        core.open_conversation(tenant.clone(), policy.clone(), HashMap::new())
            .await
            .unwrap();
        assert!(core
            .open_conversation(tenant.clone(), policy.clone(), HashMap::new())
            .await
            .is_err());
        let a = core
            .start_session(
                first.clone(),
                crate::session::SessionMedium::Voice,
                Vec::new(),
            )
            .await
            .unwrap();
        let b = core
            .start_session(
                first.clone(),
                crate::session::SessionMedium::Voice,
                Vec::new(),
            )
            .await
            .unwrap();
        assert!(core
            .start_session(
                first.clone(),
                crate::session::SessionMedium::Voice,
                Vec::new()
            )
            .await
            .is_err());
        core.end_session(a, EndReason::Normal).await.unwrap();
        core.end_session(b, EndReason::Normal).await.unwrap();
        core.close_conversation(first.clone(), false).await.unwrap();
        core.release_closed_conversation(&first).unwrap();
        let next = core
            .open_conversation(tenant, policy, HashMap::new())
            .await
            .unwrap();
        assert_ne!(first, next);
        assert_eq!(retained_rows(&core), (0, 0, 2));
    }

    #[cfg(feature = "vcon")]
    #[tokio::test]
    async fn unfinalized_vcon_builder_prevents_history_release() {
        let core = Orchestrator::new(Config::default());
        core.configure_bounded_connection_lifecycles(2).unwrap();
        let cid = core
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::Ephemeral {
                    idle_close_secs: 30,
                },
                HashMap::new(),
            )
            .await
            .unwrap();
        let sid = core
            .start_session(
                cid.clone(),
                crate::session::SessionMedium::Voice,
                Vec::new(),
            )
            .await
            .unwrap();
        let session = core.sessions.get(&sid).unwrap().clone();
        {
            let mut session = session.write().unwrap();
            session.state = SessionState::Ended;
        }
        core.close_conversation(cid.clone(), false).await.unwrap();
        assert!(core.release_closed_conversation(&cid).is_err());
        assert!(core.session_vcons.contains_key(&sid));
        assert_eq!(retained_rows(&core), (0, 1, 1));
    }

    #[tokio::test]
    async fn foreign_claim_and_string_birth_are_rejected_without_retiring_owner() {
        let owner = Orchestrator::new(Config::default());
        let other = Orchestrator::new(Config::default());
        owner.configure_bounded_connection_lifecycles(2).unwrap();
        other.configure_bounded_connection_lifecycles(2).unwrap();
        let id = ConnectionId::new();
        assert!(owner.track_connection(&id, Transport::Sip, None));
        assert!(!other.track_connection(&id, Transport::Sip, None));
        other.retire_untracked_connection_id(&id);
        assert!(!id.lifecycle_retired());
        assert!(owner.capture_connection_lifecycles(&[id.clone()]).is_ok());
        let alias = ConnectionId::from_string(id.as_str());
        assert!(!other.track_connection(&alias, Transport::Sip, None));
        assert!(owner.capture_connection_lifecycles(&[id]).is_ok());
    }

    #[tokio::test]
    async fn lifecycle_capacity_stays_reserved_until_cleanup_completes() {
        let core = Orchestrator::new(Config::default());
        core.configure_bounded_connection_lifecycles(1).unwrap();
        let id = ConnectionId::new();
        assert!(core.track_connection(&id, Transport::Sip, None));
        let ended = core.begin_connection_teardown(&id, InboundAdmissionTermination::RemoteEnded);
        assert!(!core.track_connection(&ConnectionId::new(), Transport::Sip, None));
        core.finish_connection_teardown(&id, ended).await;
        assert!(core.track_connection(&ConnectionId::new(), Transport::Sip, None));
    }

    #[tokio::test]
    async fn completed_conversation_history_releases_sessions_and_tenant_index() {
        let core = Orchestrator::new(Config {
            capture_session_vcon: false,
            ..Config::default()
        });
        core.configure_bounded_connection_lifecycles(4).unwrap();
        for _ in 0..1_000 {
            let tenant = TenantId::from_string("tenant-bounded-history");
            let cid = core
                .open_conversation(
                    tenant.clone(),
                    ConversationPolicy::Ephemeral {
                        idle_close_secs: 30,
                    },
                    HashMap::new(),
                )
                .await
                .unwrap();
            let sid = core
                .start_session(
                    cid.clone(),
                    crate::session::SessionMedium::Voice,
                    Vec::new(),
                )
                .await
                .unwrap();
            assert!(core.release_closed_conversation(&cid).is_err());
            core.end_session(sid, EndReason::Normal).await.unwrap();
            core.close_conversation(cid.clone(), false).await.unwrap();
            // vCon-enabled builds must retain unfinalized audit builders.
            assert!(core.release_closed_conversation(&cid).unwrap());
            assert!(core
                .open_conversation_with_id(
                    cid.clone(),
                    tenant.clone(),
                    ConversationPolicy::Ephemeral {
                        idle_close_secs: 30
                    },
                    HashMap::new()
                )
                .await
                .is_err());
            assert!(core
                .open_conversation_with_id(
                    ConversationId::from_string(cid.as_str()),
                    tenant.clone(),
                    ConversationPolicy::Ephemeral {
                        idle_close_secs: 30
                    },
                    HashMap::new()
                )
                .await
                .is_err());
            assert_eq!(retained_rows(&core), (0, 0, 0));
            assert!(!core.conversations_by_tenant.contains_key(&tenant));
        }
    }

    fn assert_admission_does_not_lock_unrelated_lifecycle(outbound: bool) {
        let core = Orchestrator::new(Config::default());
        core.configure_bounded_connection_lifecycles(128).unwrap();
        let survivor = ConnectionId::new();
        assert!(core.track_connection(&survivor, Transport::Sip, None));
        let state = Arc::clone(core.connection_lifecycles.get(&survivor).unwrap().value());
        // Hold one unrelated live lifecycle's lock. Admission that scans the
        // lifecycle table to recover capacity has to wait for it.
        let held = state.lock().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let owner = Arc::clone(&core);
        let admission = std::thread::spawn(move || {
            // 65 admissions cross the former every-64 inbound sweep interval;
            // outbound admission used to sweep on every claim.
            let admitted = (0..65).all(|_| {
                let id = ConnectionId::new();
                if outbound {
                    owner.claim_outbound_connection(&id, Transport::Sip).is_ok()
                } else {
                    owner.track_connection(&id, Transport::Sip, None)
                }
            });
            sender.send(admitted).unwrap();
        });
        let progressed = receiver.recv_timeout(Duration::from_secs(1));
        // Release and join before asserting so a scanning build fails cleanly.
        drop(held);
        admission.join().unwrap();
        assert_eq!(
            progressed,
            Ok(true),
            "admission scanned an unrelated live lifecycle"
        );
        assert_eq!(core.connection_id_budget_usage(), (66, 128));
        assert!(core.capture_connection_lifecycles(&[survivor]).is_ok());
    }

    #[tokio::test]
    async fn inbound_admission_does_not_scan_unrelated_live_lifecycles() {
        assert_admission_does_not_lock_unrelated_lifecycle(false);
    }

    #[tokio::test]
    async fn outbound_admission_does_not_scan_unrelated_live_lifecycles() {
        assert_admission_does_not_lock_unrelated_lifecycle(true);
    }

    #[tokio::test]
    async fn exact_reclamation_requires_both_cleanup_and_matching_quarantine_resolution() {
        for cleanup_first in [false, true] {
            let core = Orchestrator::new(Config::default());
            core.configure_bounded_connection_lifecycles(1).unwrap();
            let id = ConnectionId::new();
            assert!(core.track_connection(&id, Transport::Sip, None));
            core.adapter_cleanup_quarantines.insert(
                id.clone(),
                AdapterCleanupQuarantine {
                    transport: Transport::Sip,
                    lifecycle_generation: 1,
                },
            );
            let ended =
                core.begin_connection_teardown(&id, InboundAdmissionTermination::RemoteEnded);
            assert!(!core.track_connection(&ConnectionId::new(), Transport::Sip, None));
            assert!(core
                .claim_outbound_connection(&ConnectionId::new(), Transport::Sip)
                .is_err());
            if cleanup_first {
                core.finish_connection_teardown(&id, ended).await;
                assert_eq!(core.connection_id_budget_usage(), (1, 1));
                assert!(id.lifecycle_reclaimable());
                // A stale generation must not release the quarantine.
                core.resolve_adapter_cleanup_quarantine(&id, Transport::Sip, 2);
                assert_eq!(core.adapter_cleanup_quarantine_count(), 1);
                assert_eq!(core.connection_id_budget_usage(), (1, 1));
                core.resolve_adapter_cleanup_quarantine(&id, Transport::Sip, 1);
            } else {
                core.resolve_adapter_cleanup_quarantine(&id, Transport::Sip, 1);
                assert_eq!(core.adapter_cleanup_quarantine_count(), 0);
                assert_eq!(core.connection_id_budget_usage(), (1, 1));
                assert!(!id.lifecycle_reclaimable());
                core.finish_connection_teardown(&id, ended).await;
            }
            assert_eq!(core.connection_id_budget_usage(), (0, 1));
            assert!(!core.track_connection(&id, Transport::Sip, None));
            assert!(core.claim_outbound_connection(&id, Transport::Sip).is_err());
            let replacement = ConnectionId::new();
            assert!(core.track_connection(&replacement, Transport::Sip, None));
            // A duplicate completion for the retired identity cannot release
            // the replacement's capacity or revive the stale capability.
            core.resolve_adapter_cleanup_quarantine(&id, Transport::Sip, 1);
            assert_eq!(core.connection_id_budget_usage(), (1, 1));
            assert!(core.capture_connection_lifecycles(&[replacement]).is_ok());
        }
    }

    #[test]
    fn grace_expiry_saturates_instead_of_overflowing() {
        let now = Utc::now();
        assert_eq!(
            Orchestrator::grace_expiry(now, Duration::MAX),
            chrono::DateTime::<Utc>::MAX_UTC
        );
        assert_eq!(
            Orchestrator::grace_expiry(chrono::DateTime::<Utc>::MAX_UTC, Duration::from_secs(1)),
            chrono::DateTime::<Utc>::MAX_UTC
        );
        assert_eq!(
            Orchestrator::grace_expiry(now, Duration::from_secs(30)),
            now + chrono::Duration::seconds(30)
        );
    }

    fn bind_outbound(core: &Orchestrator, id: &ConnectionId, session: &SessionId) {
        let ticket = core.claim_outbound_connection(id, Transport::Sip).unwrap();
        core.commit_outbound_connection(&ticket, Transport::Sip, session, ParticipantId::new())
            .unwrap();
    }

    /// When both legs of a two-leg call hang up, the automatic Session end
    /// finalizes exactly like `end_session`: `VconReady`, one
    /// `RecordingVconLinked` per recording, and no per-Session rows left.
    #[cfg(feature = "vcon")]
    #[tokio::test]
    async fn automatic_session_end_finalizes_vcon_and_links_recordings() {
        let core = Orchestrator::new(Config::default());
        core.configure_bounded_connection_lifecycles(8).unwrap();
        let conversation = core
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::Ephemeral {
                    idle_close_secs: 30,
                },
                HashMap::new(),
            )
            .await
            .unwrap();
        let sid = core
            .start_session(conversation.clone(), SessionMedium::Voice, Vec::new())
            .await
            .unwrap();
        let caller = ConnectionId::new();
        let callee = ConnectionId::new();
        bind_outbound(&core, &caller, &sid);
        bind_outbound(&core, &callee, &sid);
        let both = crate::ids::RecordingId::new();
        let first_leg = crate::ids::RecordingId::new();
        core.session_recordings.insert(
            sid.clone(),
            vec![
                (both.clone(), vec![caller.clone(), callee.clone()]),
                (first_leg.clone(), vec![caller.clone()]),
            ],
        );
        let mut events = core.subscribe_events();

        for leg in [&caller, &callee] {
            let ended =
                core.begin_connection_teardown(leg, InboundAdmissionTermination::RemoteEnded);
            core.finish_connection_teardown(leg, ended).await;
        }

        let mut ended = false;
        let mut ready = None;
        let mut linked = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !ended || ready.is_none() || linked.len() < 2 {
            let event = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("SessionEnded, VconReady and both links arrive")
                .expect("event channel open");
            match event {
                Event::SessionEnded { session_id, .. } if session_id == sid => ended = true,
                Event::VconReady {
                    session_id, handle, ..
                } if session_id == sid => ready = Some(handle),
                Event::RecordingVconLinked {
                    recording_id,
                    session_id,
                    handle,
                    ..
                } if session_id == sid => {
                    let ready = ready.as_ref().expect("links follow VconReady");
                    assert_eq!(handle.url, ready.url);
                    linked.push(recording_id);
                }
                _ => {}
            }
        }
        linked.sort_by_key(|id| id.to_string());
        let mut expected = vec![both, first_leg];
        expected.sort_by_key(|id| id.to_string());
        assert_eq!(linked, expected, "each recording is linked exactly once");
        assert!(!core.session_vcons.contains_key(&sid));
        assert!(!core.session_recordings.contains_key(&sid));
        let session = core.sessions.get(&sid).unwrap().clone();
        assert_eq!(session.read().unwrap().state, SessionState::Ended);

        // Ending the already-ended Session again finalizes nothing twice.
        core.end_session(sid.clone(), EndReason::Normal)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(
                    event,
                    Event::VconReady { .. }
                        | Event::RecordingVconLinked { .. }
                        | Event::SessionEnded { .. }
                ),
                "no duplicate finalization: {event:?}"
            );
        }
        // The finalized vCon no longer pins the closed Conversation.
        core.close_conversation(conversation.clone(), false)
            .await
            .unwrap();
        core.release_closed_conversation(&conversation).unwrap();
    }

    #[tokio::test]
    async fn ending_session_removes_exact_members_and_preserves_rebound_owner() {
        let core = Orchestrator::new(Config {
            capture_session_vcon: false,
            ..Config::default()
        });
        core.configure_bounded_connection_lifecycles(8).unwrap();
        let conversation = core
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::Ephemeral {
                    idle_close_secs: 30,
                },
                HashMap::new(),
            )
            .await
            .unwrap();
        let first = core
            .start_session(conversation.clone(), SessionMedium::Voice, Vec::new())
            .await
            .unwrap();
        let other = core
            .start_session(conversation, SessionMedium::Voice, Vec::new())
            .await
            .unwrap();
        let own = ConnectionId::new();
        let rebound = ConnectionId::new();
        let unrelated = ConnectionId::new();
        bind_outbound(&core, &own, &first);
        bind_outbound(&core, &rebound, &first);
        bind_outbound(&core, &unrelated, &other);
        // Model a membership snapshot whose reverse-index entry has already
        // moved to another owner. Terminal cleanup must be conditional.
        core.sessions_by_connection
            .insert(rebound.clone(), other.clone());
        core.end_session(first.clone(), EndReason::Normal)
            .await
            .unwrap();
        assert!(!core.sessions_by_connection.contains_key(&own));
        assert_eq!(core.session_of(&rebound), Some(other.clone()));
        assert_eq!(core.session_of(&unrelated), Some(other.clone()));
        let session = core.sessions.get(&first).unwrap().clone();
        assert_eq!(session.read().unwrap().state, SessionState::Ended);
        assert_eq!(
            session.read().unwrap().connections.len(),
            2,
            "historical membership stays available"
        );
        let late = ConnectionId::new();
        let ticket = core
            .claim_outbound_connection(&late, Transport::Sip)
            .unwrap();
        assert!(core
            .commit_outbound_connection(&ticket, Transport::Sip, &first, ParticipantId::new())
            .is_err());
        assert!(!core.sessions_by_connection.contains_key(&late));
        core.end_session(first, EndReason::Normal).await.unwrap();
        assert_eq!(core.session_of(&rebound), Some(other));
    }

    #[tokio::test]
    async fn ending_session_does_not_scan_unrelated_session_bindings() {
        let core = Orchestrator::new(Config {
            capture_session_vcon: false,
            ..Config::default()
        });
        core.configure_bounded_connection_lifecycles(64).unwrap();
        let conversation = core
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::Ephemeral {
                    idle_close_secs: 30,
                },
                HashMap::new(),
            )
            .await
            .unwrap();
        let ending = core
            .start_session(conversation.clone(), SessionMedium::Voice, Vec::new())
            .await
            .unwrap();
        let live = core
            .start_session(conversation, SessionMedium::Voice, Vec::new())
            .await
            .unwrap();
        let member = ConnectionId::new();
        bind_outbound(&core, &member, &ending);
        // Find another live call's binding in a different reverse-index shard
        // than the ending session's member.
        let unrelated = loop {
            let candidate = ConnectionId::new();
            bind_outbound(&core, &candidate, &live);
            let held = core.sessions_by_connection.get(&candidate).unwrap();
            let shares_shard = core.sessions_by_connection.try_get_mut(&member).is_locked();
            drop(held);
            if !shares_shard {
                break candidate;
            }
        };
        // Hold a reader on that unrelated binding. Ending the session must
        // not need to write-lock the whole reverse index.
        let held = core.sessions_by_connection.get(&unrelated).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let owner = Arc::clone(&core);
        let ending_session = ending.clone();
        let ender = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let ended = runtime.block_on(owner.end_session(ending_session, EndReason::Normal));
            sender.send(ended.is_ok()).unwrap();
        });
        let progressed = receiver.recv_timeout(Duration::from_secs(1));
        // Release and join before asserting so a scanning build fails cleanly.
        drop(held);
        ender.join().unwrap();
        assert_eq!(
            progressed,
            Ok(true),
            "ending one session scanned every live session binding"
        );
        assert!(!core.sessions_by_connection.contains_key(&member));
        assert_eq!(core.session_of(&unrelated), Some(live));
    }
}

#[cfg(test)]
mod adapter_event_consumer_tests {
    use super::*;

    /// Hold `finish_connection_teardown` open for `id` until `release`.
    fn hold_teardown(core: &Orchestrator, id: &ConnectionId) -> (Arc<Notify>, Arc<Notify>) {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *core.teardown_progress_test_gate.lock().unwrap() =
            Some((id.clone(), Arc::clone(&entered), Arc::clone(&release)));
        (entered, release)
    }

    fn track_visible(core: &Orchestrator, id: &ConnectionId) {
        assert!(core.track_connection(id, Transport::Sip, None));
        core.connections
            .get_mut(id)
            .unwrap()
            .normalized_lifecycle_was_visible = true;
    }

    fn ended(connection_id: &ConnectionId) -> AdapterEvent {
        AdapterEvent::Ended {
            connection_id: connection_id.clone(),
            reason: EndReason::Normal,
        }
    }

    #[tokio::test]
    async fn slow_terminal_teardown_does_not_block_unrelated_adapter_event() {
        let core = Orchestrator::new(Config::default());
        let mut events = core.install_operational_event_stream(8).unwrap();
        let first = ConnectionId::new();
        let second = ConnectionId::new();
        track_visible(&core, &first);
        track_visible(&core, &second);
        let (entered, release) = hold_teardown(&core, &first);
        let (sender, receiver) = mpsc::channel(4);
        let consumer = tokio::spawn(Orchestrator::consume_adapter_events(
            Arc::downgrade(&core),
            Transport::Sip,
            receiver,
        ));
        sender
            .send(OrchestratorAdapterEvent::Public(ended(&first)))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .expect("first teardown entered");
        sender
            .send(OrchestratorAdapterEvent::Public(ended(&second)))
            .await
            .unwrap();
        let progressed = tokio::time::timeout(Duration::from_millis(250), async {
            while core.connections.contains_key(&second) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let unrelated_terminal =
            tokio::time::timeout(Duration::from_millis(250), events.recv()).await;
        // A late event for the retired connection must not revive it while
        // its teardown is still held open.
        sender
            .send(OrchestratorAdapterEvent::Public(AdapterEvent::Connected {
                connection_id: first.clone(),
            }))
            .await
            .unwrap();
        release.notify_one();
        drop(sender);
        tokio::time::timeout(Duration::from_secs(2), consumer)
            .await
            .expect("consumer settled")
            .unwrap();
        let held_terminal = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("held terminal published")
            .unwrap();
        assert!(
            progressed.is_ok(),
            "one slow teardown stalled an unrelated connection's terminal event"
        );
        let unrelated_terminal = unrelated_terminal
            .expect("unrelated publication must progress")
            .unwrap();
        assert_eq!(unrelated_terminal.connection_id, second);
        assert!(matches!(
            unrelated_terminal.kind,
            OperationalEventKind::Ended { .. }
        ));
        assert_eq!(held_terminal.connection_id, first);
        assert!(matches!(
            held_terminal.kind,
            OperationalEventKind::Ended { .. }
        ));
        assert!(events.try_recv().is_err());
        assert!(!core.connections.contains_key(&first));
        core.drain_connection_lifecycle_tasks().await;
        assert_eq!(
            core.operational_event_stream_health(),
            OperationalEventStreamHealth::Healthy
        );
    }

    #[tokio::test]
    async fn terminal_fallback_retains_cleanup_without_stalling_translator() {
        let core = Orchestrator::new(Config::default());
        let mut events = core.install_operational_event_stream(8).unwrap();
        let id = ConnectionId::new();
        track_visible(&core, &id);
        let (entered, release) = hold_teardown(&core, &id);
        let sink = OrchestratorLifecycleSink {
            orchestrator: Arc::downgrade(&core),
            transport: Transport::Sip,
        };
        let terminal = ended(&id);
        let waiter = tokio::spawn(async move { sink.deliver_terminal(terminal).await });
        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .unwrap();
        assert!(!core.connections.contains_key(&id));
        assert!(
            events.try_recv().is_err(),
            "terminal publication must still follow cleanup"
        );
        let progressed = tokio::time::timeout(Duration::from_millis(250), async {
            while !waiter.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        release.notify_one();
        waiter.await.unwrap();
        // Drain aborts retained work; observe the publication first.
        let terminal = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        core.drain_connection_lifecycle_tasks().await;
        assert!(
            progressed.is_ok(),
            "the terminal fallback made the adapter wait for media cleanup"
        );
        assert_eq!(terminal.connection_id, id);
        assert!(matches!(terminal.kind, OperationalEventKind::Ended { .. }));
        assert!(events.try_recv().is_err());
        assert_eq!(
            core.operational_event_stream_health(),
            OperationalEventStreamHealth::Healthy
        );
    }

    #[tokio::test]
    async fn cancelled_fallback_waiter_preserves_backpressured_terminal_delivery() {
        let core = Orchestrator::new(Config::default());
        let mut events = core.install_operational_event_stream(1).unwrap();
        let id = ConnectionId::new();
        track_visible(&core, &id);
        // Fill the single-slot stream so terminal publication must wait.
        core.emit_operational(
            id.clone(),
            Transport::Sip,
            Utc::now(),
            OperationalEventKind::Connected,
        )
        .await;
        let waiter = {
            let sink = OrchestratorLifecycleSink {
                orchestrator: Arc::downgrade(&core),
                transport: Transport::Sip,
            };
            let terminal = ended(&id);
            tokio::spawn(async move { sink.deliver_terminal(terminal).await })
        };
        tokio::time::timeout(Duration::from_secs(1), async {
            while core.connections.contains_key(&id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("terminal retirement must start before cancellation");
        waiter.abort();
        let _ = waiter.await;
        assert_eq!(
            core.operational_event_stream_health(),
            OperationalEventStreamHealth::Healthy
        );
        assert!(matches!(
            events.recv().await.unwrap().kind,
            OperationalEventKind::Connected
        ));
        let terminal = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(terminal.connection_id, id);
        assert_eq!(terminal.sequence, 2);
        assert!(matches!(
            terminal.kind,
            OperationalEventKind::Ended {
                reason: OperationalEndReason::Normal
            }
        ));
        core.drain_connection_lifecycle_tasks().await;
        assert_eq!(
            core.operational_event_stream_health(),
            OperationalEventStreamHealth::Healthy
        );
    }

    #[tokio::test]
    async fn cancelled_failure_waiter_preserves_backpressured_terminal_delivery() {
        let core = Orchestrator::new(Config::default());
        let mut events = core.install_operational_event_stream(1).unwrap();
        let first = ConnectionId::new();
        core.emit_operational(
            first.clone(),
            Transport::Sip,
            Utc::now(),
            OperationalEventKind::Connected,
        )
        .await;
        let failed = ConnectionId::new();
        let waiter = {
            let core = Arc::clone(&core);
            let failed = failed.clone();
            tokio::spawn(async move {
                core.emit_core_connection_failure(failed, Transport::Sip, "test failure".into())
                    .await;
            })
        };
        // The order lock is held once publication waits on the full stream.
        while core.operational_event_order.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
        waiter.abort();
        let _ = waiter.await;
        assert_eq!(
            core.operational_event_stream_health(),
            OperationalEventStreamHealth::Healthy
        );
        assert_eq!(events.recv().await.unwrap().connection_id, first);
        let terminal = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(terminal.connection_id, failed);
        assert_eq!(terminal.sequence, 2);
        assert!(matches!(
            terminal.kind,
            OperationalEventKind::Failed {
                reason: OperationalFailureReason::CoreReported
            }
        ));
        core.drain_connection_lifecycle_tasks().await;
        assert_eq!(
            core.operational_event_stream_health(),
            OperationalEventStreamHealth::Healthy
        );
    }

    #[tokio::test]
    async fn core_failure_publication_runs_inline_when_supervisor_refuses() {
        let core = Orchestrator::new(Config::default());
        let mut events = core.install_operational_event_stream(1).unwrap();
        core.drain_connection_lifecycle_tasks().await;
        let failed = ConnectionId::new();
        core.emit_core_connection_failure(failed.clone(), Transport::Sip, "test failure".into())
            .await;
        let terminal = events.try_recv().unwrap();
        assert_eq!(terminal.connection_id, failed);
        assert!(matches!(
            terminal.kind,
            OperationalEventKind::Failed {
                reason: OperationalFailureReason::CoreReported
            }
        ));
        assert_eq!(
            core.operational_event_stream_health(),
            OperationalEventStreamHealth::Healthy
        );
    }

    #[tokio::test]
    async fn saturated_admission_does_not_wait_for_rejection_teardown() {
        check_saturated_admission_cleanup(false).await;
    }

    #[tokio::test]
    async fn saturated_admission_retains_inline_cleanup_when_supervisor_drains() {
        check_saturated_admission_cleanup(true).await;
    }

    async fn check_saturated_admission_cleanup(draining: bool) {
        let core = Orchestrator::new(Config::default());
        if draining {
            core.drain_connection_lifecycle_tasks().await;
        }
        let _admissions = core
            .install_inbound_admission_gate(1, Duration::from_secs(2))
            .unwrap();
        let _occupied = Arc::clone(&core.inbound_admission_gate.get().unwrap().permits)
            .acquire_owned()
            .await
            .unwrap();
        let id = ConnectionId::new();
        assert!(core.track_connection(&id, Transport::Sip, None));
        core.mark_connection_inbound(&id).unwrap();
        let lifecycle = core
            .capture_connection_lifecycles(std::slice::from_ref(&id))
            .unwrap()
            .remove(0);
        let (entered, release) = hold_teardown(&core, &id);
        let owner = Arc::clone(&core);
        let pending = PendingInboundPublication {
            connection_id: id.clone(),
            transport: Transport::Sip,
            participant_id: None,
            principal: None,
            observed_at: Utc::now(),
            lifecycle,
        };
        let gate = tokio::spawn(async move { owner.gate_or_publish_inbound(pending).await });
        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .unwrap();
        assert!(
            !core.connections.contains_key(&id),
            "rejection must retire the connection synchronously"
        );
        let progressed = tokio::time::timeout(Duration::from_millis(250), async {
            while !gate.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        release.notify_one();
        gate.await.unwrap();
        core.drain_connection_lifecycle_tasks().await;
        assert_eq!(
            progressed.is_ok(),
            !draining,
            "rejection cleanup must leave the admission path only while the supervisor accepts work"
        );
    }
}

#[cfg(test)]
mod media_graph_placement_tests {
    use super::*;
    use crate::stream::MediaLanePlacement;

    fn placed_on(placement: Option<tokio::runtime::Handle>) -> Option<tokio::runtime::Id> {
        placement.map(|handle| handle.id())
    }

    #[test]
    fn lane_inline_delivery_needs_the_switch_and_exactly_one_laned_side() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("lane");
        let lane = MediaLanePlacement::new(runtime.handle().clone())
            .with_reader_graphs(true)
            .with_writer_graphs(true);
        assert!(bridge_lane_inline_delivery(true, Some(&lane), None));
        assert!(bridge_lane_inline_delivery(true, None, Some(&lane)));
        assert!(!bridge_lane_inline_delivery(true, Some(&lane), Some(&lane)));
        assert!(!bridge_lane_inline_delivery(true, None, None));
        assert!(!bridge_lane_inline_delivery(false, Some(&lane), None));
        assert!(!bridge_lane_inline_delivery(false, None, Some(&lane)));
        assert!(!crate::Config::default().lane_inline_graph_delivery);
        assert!(
            crate::Config::default()
                .with_lane_inline_graph_delivery(true)
                .lane_inline_graph_delivery
        );
    }

    #[test]
    fn a_graph_runs_on_its_sources_lane_then_its_targets_lane_then_nowhere() {
        let source_runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("source lane");
        let target_runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("target lane");
        let source = source_runtime.handle().clone();
        let target = target_runtime.handle().clone();
        let lane = |handle: &tokio::runtime::Handle, reader: bool, writer: bool| {
            Some(
                MediaLanePlacement::new(handle.clone())
                    .with_reader_graphs(reader)
                    .with_writer_graphs(writer),
            )
        };

        // No stream publishes a lane: the caller's runtime, as before.
        assert_eq!(placed_on(media_graph_placement(None, None)), None);
        // A source that hosts reader graphs keeps its graph, whatever the
        // target publishes.
        for target_lane in [None, lane(&target, true, true)] {
            assert_eq!(
                placed_on(media_graph_placement(
                    lane(&source, true, false),
                    target_lane
                )),
                Some(source.id())
            );
        }
        // A source with a lane that does not host reader graphs is never
        // moved to its target's lane.
        assert_eq!(
            placed_on(media_graph_placement(
                lane(&source, false, true),
                lane(&target, true, true)
            )),
            None
        );
        // A source without a lane goes to a target that hosts writer graphs.
        assert_eq!(
            placed_on(media_graph_placement(None, lane(&target, false, true))),
            Some(target.id())
        );
        assert_eq!(
            placed_on(media_graph_placement(None, lane(&target, true, false))),
            None
        );
        // A published lane that hosts nothing places nothing.
        assert_eq!(
            placed_on(media_graph_placement(lane(&source, false, false), None)),
            None
        );
        drop(source_runtime);
        drop(target_runtime);
    }
}

#[cfg(test)]
mod transcription_route_tests {
    use super::*;

    struct NoAsr;

    #[async_trait::async_trait]
    impl crate::harness::AsrProvider for NoAsr {
        async fn open_stream(
            &self,
            _: ConnectionId,
            _: crate::harness::AsrConfig,
        ) -> Result<Box<dyn crate::harness::AsrStream>> {
            Err(RvoipError::InvalidState("not used"))
        }
    }

    #[tokio::test]
    async fn a_member_whose_audio_ends_leaves_no_retired_route_behind() {
        let orchestrator = Orchestrator::new(Config::default());
        let id = crate::ids::TranscriptionId::new();
        let member = ConnectionId::new();
        let codec = CodecInfo {
            name: "pcmu".into(),
            clock_rate_hz: 8_000,
            channels: 1,
            fmtp: None,
            payload_type: None,
        };
        let (audio, source) = tokio::sync::mpsc::channel(1);
        let graph =
            crate::media_graph::start_media_graph(source, codec.clone(), Default::default())
                .unwrap();
        let (sink, _frames) = tokio::sync::mpsc::channel(1);
        let route = graph.add_managed_sink(codec, sink).unwrap();
        route.wait_active().await.unwrap();
        let mut media = MediaTapHandle::default();
        media.push_for(
            member.clone(),
            MediaTapRoute::new(route),
            tokio::spawn(async {}),
        );
        let legs = media.leg_statuses();
        orchestrator.transcriptions.insert(
            id.clone(),
            TranscriptionHandle {
                media,
                connection_ids: vec![member.clone()],
                session_id: Some(SessionId::new()),
                provider: Arc::new(NoAsr),
                provider_name: "none".into(),
                segments: None,
                covered: Arc::new(Mutex::new(HashSet::from([member]))),
                leg_stops: HashMap::new(),
                _observer: ObserverCount::new(&orchestrator.session_observers),
            },
        );
        orchestrator.supervise_transcription_routes(id.clone(), legs);

        drop(audio);
        // The supervisor retires the leg and forgets the route in one step,
        // so on this single-threaded runtime both are seen together.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !orchestrator
                .transcriptions
                .get(&id)
                .is_some_and(|entry| entry.connection_ids.is_empty())
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the member's leg is retired");
        assert!(orchestrator.retired_tap_routes.is_empty());
    }
}

/// The next item a transcription pump reads. A per-segment run reads the
/// stream's segments; the older starts read its results, unchanged, with no
/// timing, language or model.
async fn next_item(
    stream: &dyn crate::harness::AsrStream,
    segment_mode: bool,
) -> Option<crate::harness::AsrSegment> {
    if segment_mode {
        stream.next_segment().await
    } else {
        stream.next().await.map(crate::harness::AsrSegment::new)
    }
}

/// A pending handoff move of one transcription. It marks the run as opening
/// a leg from the moment the handoff is committed, so the source leg's failure
/// cannot end a Connection run whose target has not yet opened. [`Self::release`]
/// clears the mark once the move has opened the target or failed. Dropping it
/// first, for a move that never runs, clears the mark and ends the run if
/// nothing is left.
pub(crate) struct PendingTranscriptionMove {
    orchestrator: Arc<Orchestrator>,
    transcription_id: crate::ids::TranscriptionId,
    run: Option<Arc<SegmentRun>>,
}

impl PendingTranscriptionMove {
    fn begin(
        orchestrator: Arc<Orchestrator>,
        transcription_id: crate::ids::TranscriptionId,
        run: Option<Arc<SegmentRun>>,
    ) -> Self {
        if let Some(run) = &run {
            run.begin_open();
        }
        Self {
            orchestrator,
            transcription_id,
            run,
        }
    }

    /// Clear the mark. Returns the reason a Connection run with nothing left
    /// to transcribe ends for, if it has one.
    fn release(&mut self) -> Option<TranscriptionEndReason> {
        self.run.take()?.end_open()
    }
}

impl Drop for PendingTranscriptionMove {
    fn drop(&mut self) {
        if let Some(reason) = self.release() {
            let _ = self
                .orchestrator
                .remove_transcription_owner(&self.transcription_id, reason);
        }
    }
}
