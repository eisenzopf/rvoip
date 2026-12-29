//! Dual-leg live transcription (first slice).
//!
//! A transcription session taps **two distinct legs** of one bridged call — a
//! customer leg and an agent leg — into one [`AsrProvider`], and publishes a
//! single sequence-numbered event stream tagged with `customer` / `agent`.
//!
//! The media plane is authoritative for *which* two Connections form the call
//! and whether they are currently bridged. This module deliberately keeps the
//! consumer-owned parts behind seams:
//!
//! * [`CallAssignmentSource`] resolves `call_uuid` + `assignment_id` to the two
//!   live Connections and the bridge generation. The integrating application
//!   backs this with its routing assignment; tests back it with an in-memory map
//!   over a real [`Orchestrator`] bridge.
//! * Consent, policy and `profile_id` resolution are the consumer's job. rvoip
//!   only forwards `profile_id` to the ASR provider and closes the session when
//!   the media plane's assignment changes.
//!
//! Both legs may live in one Session or in two: a gateway can bridge a SIP leg
//! and a WebRTC leg that belong to separate Sessions. Each leg is validated
//! against its own live Session (when the orchestrator binds it to one), and
//! both must name the same authoritative bridge generation.
//!
//! The service never reopens on its own after an assignment change: the old
//! `transcription_id` is terminal and a new session needs a new start. This
//! differs from the single-connection `Orchestrator::start_transcription`,
//! which follows a same-participant handoff: it moves to the new connection
//! under the same `transcription_id`. A dual-leg run ends on any bridge change,
//! and the call stays up.
//!
//! Lifecycle: a run ends once, with a reason such as `stopped`, `hangup`,
//! `assignment_changed`, `shutdown` (from `Orchestrator::drain_transcriptions`)
//! or `peer_closed` (see [`StartRequest::peer_closed`]). A run that fails
//! reports a stable reason code such as `asr_push_failed`. Its provider text goes only to the
//! in-process sink, never to the UCTP wire, and it is not scrubbed for secrets.
//!
//! Additive: the existing single-connection `Orchestrator::start_transcription`
//! and `AsrProvider`/`AsrStream` contract are unchanged.

use crate::error::RvoipError;
use crate::events::Event;
use crate::harness::{AsrConfig, AsrProvider, AsrResult, AsrStream};
use crate::ids::{BridgeId, ConnectionId, SessionId, TranscriptionId};
use crate::orchestrator::Orchestrator;
use crate::session::SessionState;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Weak;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Capacity of each per-leg media tap. Bounded so a slow provider cannot stall
/// the audio path; lost frames surface as `gap` events via RTP-timestamp
/// continuity, not as backpressure on the call.
const TAP_CAPACITY: usize = 64;

// ---------------------------------------------------------------------------
// Assignment seam
// ---------------------------------------------------------------------------

/// The media plane's current authoritative binding for one call.
#[derive(Clone, Debug)]
pub struct CurrentAssignment {
    pub assignment_id: String,
    pub customer: ConnectionId,
    pub agent: ConnectionId,
    /// Current bridge generation between the two legs.
    pub bridge_id: BridgeId,
}

/// The live Sessions that own each authorized leg, when the orchestrator binds
/// the leg to one. Both are `None` for the pre-Session/in-process adapter path,
/// which the bridge generation alone authorizes.
#[derive(Clone, Debug)]
struct ValidatedLegs {
    customer_session: Option<SessionId>,
    agent_session: Option<SessionId>,
}

/// Resolves the authoritative assignment for a call.
///
/// Implementations must return the **current** media-plane binding, not a
/// cached routing decision. Returning `None` means "no bridge / not assigned".
pub trait CallAssignmentSource: Send + Sync {
    fn current(&self, call_uuid: &str) -> Option<CurrentAssignment>;
}

/// Simple in-memory [`CallAssignmentSource`]. Useful for tests and for a
/// consumer that already owns the authoritative map.
#[derive(Default)]
pub struct MapAssignmentSource {
    inner: Mutex<HashMap<String, CurrentAssignment>>,
}

impl MapAssignmentSource {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn set(&self, call_uuid: impl Into<String>, assignment: CurrentAssignment) {
        self.inner
            .lock()
            .unwrap()
            .insert(call_uuid.into(), assignment);
    }

    pub fn clear(&self, call_uuid: &str) {
        self.inner.lock().unwrap().remove(call_uuid);
    }
}

impl CallAssignmentSource for MapAssignmentSource {
    fn current(&self, call_uuid: &str) -> Option<CurrentAssignment> {
        self.inner.lock().unwrap().get(call_uuid).cloned()
    }
}

// ---------------------------------------------------------------------------
// Requests / outcomes
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct StartRequest {
    pub call_uuid: String,
    pub assignment_id: String,
    /// Opaque provider/profile selector resolved by the consumer. Forwarded to
    /// [`AsrConfig::model`]; rvoip does not interpret it.
    pub profile_id: String,
    /// Idempotency key. Retries with the same key and identical parameters
    /// return the same `transcription_id`; different parameters are a conflict.
    pub idempotency_key: String,
    /// Cancelled when the peer that asked for this transcription disconnects.
    /// When set and the start is accepted, the new run is ended with reason
    /// `peer_closed` as soon as the token is cancelled, unless it ended first.
    /// The run is attached in the same step that creates it, so no run exists
    /// without this watcher. An idempotent retry (`Existing`) never attaches
    /// its token to the run it joins.
    pub peer_closed: Option<CancellationToken>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartErrorCode {
    /// The supplied `assignment_id` is not the current one.
    StaleAssignment,
    /// The call has no live two-leg bridge (yet, or any more).
    NoBridge,
    /// A transcription is already starting/running for this call.
    AlreadyActive,
    /// The idempotency key is reused with different parameters.
    Conflict,
    /// Invalid request (empty identifiers).
    InvalidRequest,
    /// The service is shutting down (see `Orchestrator::drain_transcriptions`)
    /// and refuses new starts.
    Draining,
}

#[derive(Clone, Debug)]
pub struct StartError {
    pub code: StartErrorCode,
    pub current: Option<TranscriptionId>,
    pub message: String,
}

impl StartError {
    pub fn new(code: StartErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            current: None,
            message: message.into(),
        }
    }

    pub fn with_current(mut self, current: TranscriptionId) -> Self {
        self.current = Some(current);
        self
    }

    /// Stable UCTP reason string.
    pub fn reason(&self) -> &'static str {
        match self.code {
            StartErrorCode::StaleAssignment => "stale_assignment",
            StartErrorCode::NoBridge => "no_bridge",
            StartErrorCode::AlreadyActive => "already_active",
            StartErrorCode::Conflict => "idempotency_conflict",
            StartErrorCode::InvalidRequest => "invalid_request",
            StartErrorCode::Draining => "draining",
        }
    }

    pub fn code_u16(&self) -> u16 {
        match self.code {
            StartErrorCode::InvalidRequest => 400,
            StartErrorCode::Draining => 503,
            StartErrorCode::StaleAssignment
            | StartErrorCode::NoBridge
            | StartErrorCode::AlreadyActive
            | StartErrorCode::Conflict => 409,
        }
    }
}

#[derive(Clone, Debug)]
pub enum StartOutcome {
    /// A new session was created; it is in `starting` until both ASRs are open.
    Accepted { transcription_id: TranscriptionId },
    /// Idempotent retry: the same session already exists for this key.
    Existing { transcription_id: TranscriptionId },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopError {
    NotFound,
    /// The id belongs to another/later session; it must not be touched.
    NotCurrent,
}

#[derive(Clone, Debug)]
pub struct StopOutcome {
    /// `true` when this call actually stopped the live session, `false` for an
    /// idempotent repeat of an already-terminal stop.
    pub stopped: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunState {
    Starting,
    Running,
    Stopping,
    Ended,
    Failed,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            RunState::Starting => "starting",
            RunState::Running => "running",
            RunState::Stopping => "stopping",
            RunState::Ended => "ended",
            RunState::Failed => "failed",
        }
    }

    fn is_terminal(self) -> bool {
        matches!(self, RunState::Ended | RunState::Failed)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct TranscriptionStatus {
    pub call_uuid: String,
    pub state: String,
    pub transcription_id: Option<String>,
    pub last_seq: u64,
    pub reason: Option<String>,
}

impl TranscriptionStatus {
    fn idle(call_uuid: &str) -> Self {
        Self {
            call_uuid: call_uuid.to_string(),
            state: "idle".into(),
            transcription_id: None,
            last_seq: 0,
            reason: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Speaker {
    Customer,
    Agent,
}

impl Speaker {
    pub fn as_str(self) -> &'static str {
        match self {
            Speaker::Customer => "customer",
            Speaker::Agent => "agent",
        }
    }

    fn index(self) -> usize {
        match self {
            Speaker::Customer => 0,
            Speaker::Agent => 1,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Timing {
    pub offset_ms: u64,
    /// Declared precision. This first slice measures event *arrival*, not the
    /// ASR engine's own word timestamps.
    pub precision: &'static str,
}

#[derive(Clone, Debug)]
pub struct TranscriptSegment {
    pub call_uuid: String,
    pub transcription_id: TranscriptionId,
    pub seq: u64,
    pub speaker: Speaker,
    pub segment_id: u64,
    pub revision: u64,
    pub text: String,
    pub timing: Option<Timing>,
}

#[derive(Clone, Debug, Serialize)]
pub struct GapInterval {
    pub from_offset_ms: u64,
    pub to_offset_ms: u64,
    /// Declared precision for the loss estimate (RTP timestamp continuity).
    pub precision: &'static str,
}

#[derive(Clone, Debug)]
pub struct GapEvent {
    pub call_uuid: String,
    pub transcription_id: TranscriptionId,
    pub seq: u64,
    pub speaker: Speaker,
    pub interval: GapInterval,
}

#[derive(Clone, Debug)]
pub enum TranscriptionEvent {
    Started {
        call_uuid: String,
        transcription_id: TranscriptionId,
        seq: u64,
    },
    Partial(TranscriptSegment),
    Final(TranscriptSegment),
    Gap(GapEvent),
    Ended {
        call_uuid: String,
        transcription_id: TranscriptionId,
        seq: u64,
        reason: String,
    },
    /// Terminal failure. `reason` is a stable code (for example
    /// `asr_push_failed`). `detail` is the provider's own error text, bounded
    /// and sanitized, for the in-process observer only: the UCTP wire payload
    /// never carries it.
    Failed {
        call_uuid: String,
        transcription_id: TranscriptionId,
        seq: u64,
        reason: String,
        detail: Option<String>,
    },
}

impl TranscriptionEvent {
    /// Dotted UCTP event name.
    pub fn kind(&self) -> &'static str {
        match self {
            TranscriptionEvent::Started { .. } => "media.transcription.started",
            TranscriptionEvent::Partial(_) => "media.transcription.partial",
            TranscriptionEvent::Final(_) => "media.transcription.final",
            TranscriptionEvent::Gap(_) => "media.transcription.gap",
            TranscriptionEvent::Ended { .. } => "media.transcription.ended",
            TranscriptionEvent::Failed { .. } => "media.transcription.failed",
        }
    }

    pub fn seq(&self) -> u64 {
        match self {
            TranscriptionEvent::Started { seq, .. }
            | TranscriptionEvent::Ended { seq, .. }
            | TranscriptionEvent::Failed { seq, .. } => *seq,
            TranscriptionEvent::Partial(s) | TranscriptionEvent::Final(s) => s.seq,
            TranscriptionEvent::Gap(g) => g.seq,
        }
    }

    pub fn call_uuid(&self) -> &str {
        match self {
            TranscriptionEvent::Started { call_uuid, .. }
            | TranscriptionEvent::Ended { call_uuid, .. }
            | TranscriptionEvent::Failed { call_uuid, .. } => call_uuid,
            TranscriptionEvent::Partial(s) | TranscriptionEvent::Final(s) => &s.call_uuid,
            TranscriptionEvent::Gap(g) => &g.call_uuid,
        }
    }

    pub fn transcription_id(&self) -> &TranscriptionId {
        match self {
            TranscriptionEvent::Started {
                transcription_id, ..
            }
            | TranscriptionEvent::Ended {
                transcription_id, ..
            }
            | TranscriptionEvent::Failed {
                transcription_id, ..
            } => transcription_id,
            TranscriptionEvent::Partial(s) | TranscriptionEvent::Final(s) => &s.transcription_id,
            TranscriptionEvent::Gap(g) => &g.transcription_id,
        }
    }

    /// Transport-neutral JSON payload used by the UCTP binding.
    pub fn wire_payload(&self) -> Value {
        match self {
            TranscriptionEvent::Started {
                call_uuid,
                transcription_id,
                seq,
            } => json!({
                "event": self.kind(),
                "call_uuid": call_uuid,
                "transcription_id": transcription_id.as_str(),
                "seq": seq,
                "state": "started",
            }),
            TranscriptionEvent::Partial(s) | TranscriptionEvent::Final(s) => {
                let mut value = json!({
                    "event": self.kind(),
                    "call_uuid": s.call_uuid,
                    "transcription_id": s.transcription_id.as_str(),
                    "seq": s.seq,
                    "speaker": s.speaker.as_str(),
                    "segment_id": s.segment_id,
                    "revision": s.revision,
                    "text": s.text,
                    "final": matches!(self, TranscriptionEvent::Final(_)),
                });
                if let Some(timing) = &s.timing {
                    value["timing"] = json!({
                        "offset_ms": timing.offset_ms,
                        "precision": timing.precision,
                    });
                }
                value
            }
            TranscriptionEvent::Gap(g) => json!({
                "event": self.kind(),
                "call_uuid": g.call_uuid,
                "transcription_id": g.transcription_id.as_str(),
                "seq": g.seq,
                "speaker": g.speaker.as_str(),
                "interval": {
                    "from_offset_ms": g.interval.from_offset_ms,
                    "to_offset_ms": g.interval.to_offset_ms,
                    "precision": g.interval.precision,
                },
            }),
            TranscriptionEvent::Ended {
                call_uuid,
                transcription_id,
                seq,
                reason,
            }
            | TranscriptionEvent::Failed {
                call_uuid,
                transcription_id,
                seq,
                reason,
                ..
            } => json!({
                "event": self.kind(),
                "call_uuid": call_uuid,
                "transcription_id": transcription_id.as_str(),
                "seq": seq,
                "reason": reason,
            }),
        }
    }
}

/// Non-blocking event sink. Implementations must not block the media/tap path
/// and should drop rather than wait when their own queue is full.
pub trait TranscriptionEventSink: Send + Sync {
    fn emit(&self, event: TranscriptionEvent);
}

// ---------------------------------------------------------------------------
// Internal registry
// ---------------------------------------------------------------------------

struct LastRun {
    tid: TranscriptionId,
    state: RunState,
    last_seq: u64,
    reason: Option<String>,
}

#[derive(Default)]
struct CallSlot {
    current: Option<TranscriptionId>,
    last: Option<LastRun>,
}

struct IdemRecord {
    fingerprint: String,
    tid: TranscriptionId,
}

#[derive(Default)]
struct Registry {
    calls: HashMap<String, CallSlot>,
    idem: HashMap<String, IdemRecord>,
    sessions: HashMap<TranscriptionId, Arc<SessionShared>>,
    /// Set by the shutdown drain; new starts are refused from then on.
    draining: bool,
}

#[derive(Default)]
struct SegmentState {
    current: Option<u64>,
    next: u64,
    revision: u64,
}

struct SessionShared {
    tid: TranscriptionId,
    call_uuid: String,
    customer_session: Option<SessionId>,
    agent_session: Option<SessionId>,
    bridge_id: BridgeId,
    customer: ConnectionId,
    agent: ConnectionId,
    profile_id: String,
    sink: Arc<dyn TranscriptionEventSink>,
    stop: CancellationToken,
    seq: AtomicU64,
    terminal: AtomicBool,
    emit_lock: Mutex<()>,
    run_state: Mutex<RunState>,
    reason: Mutex<Option<String>>,
    segments: [Mutex<SegmentState>; 2],
    started_at_utc: DateTime<Utc>,
    routes: Mutex<Vec<crate::orchestrator::MediaTapRoute>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    run_task: Mutex<Option<JoinHandle<()>>>,
    registry: Arc<Mutex<Registry>>,
}

impl SessionShared {
    #[allow(clippy::too_many_arguments)]
    fn new(
        tid: TranscriptionId,
        call_uuid: String,
        customer_session: Option<SessionId>,
        agent_session: Option<SessionId>,
        bridge_id: BridgeId,
        customer: ConnectionId,
        agent: ConnectionId,
        profile_id: String,
        sink: Arc<dyn TranscriptionEventSink>,
        registry: Arc<Mutex<Registry>>,
    ) -> Self {
        Self {
            tid,
            call_uuid,
            customer_session,
            agent_session,
            bridge_id,
            customer,
            agent,
            profile_id,
            sink,
            stop: CancellationToken::new(),
            seq: AtomicU64::new(0),
            terminal: AtomicBool::new(false),
            emit_lock: Mutex::new(()),
            run_state: Mutex::new(RunState::Starting),
            reason: Mutex::new(None),
            segments: [
                Mutex::new(SegmentState::default()),
                Mutex::new(SegmentState::default()),
            ],
            started_at_utc: Utc::now(),
            routes: Mutex::new(Vec::new()),
            tasks: Mutex::new(Vec::new()),
            run_task: Mutex::new(None),
            registry,
        }
    }

    fn state(&self) -> RunState {
        *self.run_state.lock().unwrap()
    }

    fn set_running(&self) {
        let mut state = self.run_state.lock().unwrap();
        if matches!(*state, RunState::Starting) {
            *state = RunState::Running;
        }
    }

    fn is_terminal(&self) -> bool {
        self.terminal.load(Ordering::Acquire) || self.state().is_terminal()
    }

    fn last_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    /// Emit an event unless the session is terminal. Serialized with `finish`
    /// so no event can follow the single terminal event.
    fn emit(&self, make: impl FnOnce(u64) -> TranscriptionEvent) {
        let _guard = self.emit_lock.lock().unwrap();
        if self.terminal.load(Ordering::Acquire) {
            return;
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.sink.emit(make(seq));
    }

    fn on_result(&self, speaker: Speaker, result: AsrResult) {
        let (segment_id, revision) = {
            let mut state = self.segments[speaker.index()].lock().unwrap();
            if result.is_final {
                let id = state.current.take().unwrap_or_else(|| {
                    state.next += 1;
                    state.next
                });
                // `revision` counts the partials already emitted for this
                // segment; the final closes it with the next number.
                let revision = state.revision;
                state.revision = 0;
                (id, revision)
            } else {
                if state.current.is_none() {
                    state.next += 1;
                    state.current = Some(state.next);
                    state.revision = 0;
                }
                let revision = state.revision;
                state.revision += 1;
                (state.current.unwrap(), revision)
            }
        };
        let offset_ms = (Utc::now() - self.started_at_utc).num_milliseconds().max(0) as u64;
        let segment = TranscriptSegment {
            call_uuid: self.call_uuid.clone(),
            transcription_id: self.tid.clone(),
            seq: 0,
            speaker,
            segment_id,
            revision,
            text: result.text,
            timing: Some(Timing {
                offset_ms,
                precision: "arrival",
            }),
        };
        if result.is_final {
            self.emit(|seq| {
                TranscriptionEvent::Final(TranscriptSegment {
                    seq,
                    ..segment.clone()
                })
            });
        } else {
            self.emit(|seq| {
                TranscriptionEvent::Partial(TranscriptSegment {
                    seq,
                    ..segment.clone()
                })
            });
        }
    }

    fn emit_gap(&self, speaker: Speaker, from_offset_ms: u64, to_offset_ms: u64) {
        self.emit(|seq| {
            TranscriptionEvent::Gap(GapEvent {
                call_uuid: self.call_uuid.clone(),
                transcription_id: self.tid.clone(),
                seq,
                speaker,
                interval: GapInterval {
                    from_offset_ms,
                    to_offset_ms,
                    precision: "rtp_timestamp",
                },
            })
        });
    }

    /// Single terminal transition. Returns `true` for the caller that won.
    fn finish(&self, terminal_state: RunState, reason: &str) -> bool {
        self.finish_with_detail(terminal_state, reason, None)
    }

    /// [`Self::finish`] that also hands the observer a bounded, sanitized
    /// provider detail on a failure. `detail` never reaches the UCTP wire.
    fn finish_with_detail(
        &self,
        terminal_state: RunState,
        reason: &str,
        detail: Option<String>,
    ) -> bool {
        debug_assert!(terminal_state.is_terminal());
        {
            let _guard = self.emit_lock.lock().unwrap();
            if self.terminal.swap(true, Ordering::AcqRel) {
                return false;
            }
            *self.run_state.lock().unwrap() = terminal_state;
            *self.reason.lock().unwrap() = Some(reason.to_string());
            self.stop.cancel();
            // Drop tap routes first: no more frames reach the pumps.
            let _ = self.routes.lock().unwrap().drain(..);
            let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
            let event = match terminal_state {
                RunState::Failed => TranscriptionEvent::Failed {
                    call_uuid: self.call_uuid.clone(),
                    transcription_id: self.tid.clone(),
                    seq,
                    reason: reason.to_string(),
                    detail,
                },
                _ => TranscriptionEvent::Ended {
                    call_uuid: self.call_uuid.clone(),
                    transcription_id: self.tid.clone(),
                    seq,
                    reason: reason.to_string(),
                },
            };
            self.sink.emit(event);
        }
        finalize(self);
        true
    }

    fn fail(&self, reason: &str) -> bool {
        self.finish(RunState::Failed, reason)
    }

    fn fail_with_detail(&self, reason: &str, detail: Option<String>) -> bool {
        self.finish_with_detail(RunState::Failed, reason, detail)
    }

    fn status(&self) -> TranscriptionStatus {
        TranscriptionStatus {
            call_uuid: self.call_uuid.clone(),
            state: self.state().as_str().to_string(),
            transcription_id: Some(self.tid.to_string()),
            last_seq: self.last_seq(),
            reason: self.reason.lock().unwrap().clone(),
        }
    }
}

fn finalize(session: &SessionShared) {
    let mut registry = session.registry.lock().unwrap();
    if let Some(slot) = registry.calls.get_mut(&session.call_uuid) {
        if slot.current.as_ref() == Some(&session.tid) {
            slot.current = None;
        }
        slot.last = Some(LastRun {
            tid: session.tid.clone(),
            state: session.state(),
            last_seq: session.last_seq(),
            reason: session.reason.lock().unwrap().clone(),
        });
    }
    registry.sessions.remove(&session.tid);
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

pub struct DualTranscriptionService {
    orch: Arc<Orchestrator>,
    source: Arc<dyn CallAssignmentSource>,
    provider: Arc<dyn AsrProvider>,
    registry: Arc<Mutex<Registry>>,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

impl DualTranscriptionService {
    /// Build the service. Spawns one supervisor that watches media-plane
    /// events so assignment changes / hangups close the live session.
    ///
    /// The service registers itself with `orchestrator` through a weak
    /// reference, so `Orchestrator::drain_transcriptions` stops its live runs
    /// and refuses new starts. Provider teardown is bounded by the
    /// orchestrator's [`Orchestrator::set_provider_teardown_timeout`]; this
    /// service has no separate knob.
    pub fn new(
        orchestrator: Arc<Orchestrator>,
        source: Arc<dyn CallAssignmentSource>,
        provider: Arc<dyn AsrProvider>,
    ) -> Arc<Self> {
        let registry = Arc::new(Mutex::new(Registry::default()));
        let supervisor = {
            let orch = Arc::clone(&orchestrator);
            let registry = Arc::clone(&registry);
            tokio::spawn(async move { supervisor_loop(orch, registry).await })
        };
        let service = Arc::new(Self {
            orch: Arc::clone(&orchestrator),
            source,
            provider,
            registry,
            supervisor: Mutex::new(Some(supervisor)),
        });
        let drain: Weak<dyn DualDrain> = Arc::downgrade(&service) as Weak<dyn DualDrain>;
        orchestrator.register_dual_drain(drain);
        service
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.registry.lock().unwrap()
    }

    /// Authorize a dual-leg pair for transcription.
    ///
    /// A transcription observes the two distinct legs of **one current bridge
    /// generation**. Each leg must be a live connection and, when the
    /// orchestrator binds it to a Session, a current member of that Session;
    /// the pair may live in one Session or in two (a gateway can bridge a SIP
    /// leg and a WebRTC leg that belong to separate Sessions). Both legs must
    /// name the same authoritative bridge generation, so a stale, reassigned or
    /// differently-bridged leg is never accepted even if it is still live.
    fn validate_assignment(
        &self,
        assignment: &CurrentAssignment,
    ) -> Result<ValidatedLegs, StartError> {
        if assignment.customer == assignment.agent {
            return Err(StartError::new(
                StartErrorCode::NoBridge,
                "customer and agent legs are the same connection",
            ));
        }
        if self
            .orch
            .connection_transport(&assignment.customer)
            .is_err()
            || self.orch.connection_transport(&assignment.agent).is_err()
        {
            return Err(StartError::new(
                StartErrorCode::NoBridge,
                "one or both legs are not live connections",
            ));
        }
        let customer_session = self.orch.session_for_connection(&assignment.customer);
        let agent_session = self.orch.session_for_connection(&assignment.agent);
        // Validate each leg against its own Session. A leg the orchestrator has
        // no Session for is tolerated only when neither leg is bound (the
        // pre-Session/in-process adapter path); a one-sided binding is
        // inconsistent and refused.
        match (&customer_session, &agent_session) {
            (Some(customer_session), Some(agent_session)) => {
                self.validate_live_leg(customer_session, &assignment.customer)?;
                self.validate_live_leg(agent_session, &assignment.agent)?;
            }
            (None, None) => {}
            _ => {
                return Err(StartError::new(
                    StartErrorCode::NoBridge,
                    "legs have an inconsistent session binding",
                ))
            }
        }
        let customer_bridge = self.orch.bridge_id_for_connection(&assignment.customer);
        let agent_bridge = self.orch.bridge_id_for_connection(&assignment.agent);
        if customer_bridge.as_ref() != Some(&assignment.bridge_id)
            || agent_bridge.as_ref() != Some(&assignment.bridge_id)
        {
            return Err(StartError::new(
                StartErrorCode::NoBridge,
                "legs are not bridged by the current assignment generation",
            ));
        }
        Ok(ValidatedLegs {
            customer_session,
            agent_session,
        })
    }

    /// Require `session_id` to exist, be live, and currently contain `leg`.
    fn validate_live_leg(
        &self,
        session_id: &SessionId,
        leg: &ConnectionId,
    ) -> Result<(), StartError> {
        let session = self
            .orch
            .session(session_id)
            .ok_or_else(|| StartError::new(StartErrorCode::NoBridge, "session not found"))?;
        let guard = session.read().expect("session lock poisoned");
        if matches!(guard.state, SessionState::Ended | SessionState::Failed) {
            return Err(StartError::new(
                StartErrorCode::NoBridge,
                "session is not active",
            ));
        }
        if !guard.connections.contains_key(leg) {
            return Err(StartError::new(
                StartErrorCode::NoBridge,
                "leg is not registered on the session",
            ));
        }
        Ok(())
    }

    /// Start a dual-leg transcription. Returns `starting` immediately; the
    /// `started` event follows once both ASR streams are open.
    pub async fn start(
        self: &Arc<Self>,
        req: StartRequest,
        sink: Arc<dyn TranscriptionEventSink>,
    ) -> Result<StartOutcome, StartError> {
        if req.call_uuid.is_empty()
            || req.assignment_id.is_empty()
            || req.idempotency_key.is_empty()
        {
            return Err(StartError::new(
                StartErrorCode::InvalidRequest,
                "call_uuid, assignment_id and idempotency_key are required",
            ));
        }
        let fingerprint = fingerprint(&req);
        let tid = {
            let mut registry = self.lock();
            if registry.draining {
                return Err(StartError::new(
                    StartErrorCode::Draining,
                    "transcription service is shutting down",
                ));
            }
            if let Some(existing) = registry.idem.get(&req.idempotency_key) {
                if existing.fingerprint != fingerprint {
                    return Err(StartError::new(
                        StartErrorCode::Conflict,
                        "idempotency key reused with different parameters",
                    )
                    .with_current(existing.tid.clone()));
                }
                return Ok(StartOutcome::Existing {
                    transcription_id: existing.tid.clone(),
                });
            }
            if let Some(slot) = registry.calls.get(&req.call_uuid) {
                if let Some(current) = &slot.current {
                    return Err(StartError::new(
                        StartErrorCode::AlreadyActive,
                        "a transcription is already starting/running for this call",
                    )
                    .with_current(current.clone()));
                }
            }
            let current = self.source.current(&req.call_uuid).ok_or_else(|| {
                StartError::new(StartErrorCode::NoBridge, "call has no current assignment")
            })?;
            if current.assignment_id != req.assignment_id {
                return Err(StartError::new(
                    StartErrorCode::StaleAssignment,
                    "assignment_id is not the current media-plane assignment",
                ));
            }
            let legs = self.validate_assignment(&current)?;
            let tid = TranscriptionId::new();
            let session = Arc::new(SessionShared::new(
                tid.clone(),
                req.call_uuid.clone(),
                legs.customer_session,
                legs.agent_session,
                current.bridge_id.clone(),
                current.customer.clone(),
                current.agent.clone(),
                req.profile_id.clone(),
                sink,
                Arc::clone(&self.registry),
            ));
            registry
                .calls
                .entry(req.call_uuid.clone())
                .or_default()
                .current = Some(tid.clone());
            registry.idem.insert(
                req.idempotency_key.clone(),
                IdemRecord {
                    fingerprint,
                    tid: tid.clone(),
                },
            );
            registry.sessions.insert(tid.clone(), Arc::clone(&session));
            // The peer-close watcher and the run task are attached in the same
            // locked step that creates the run, so a shutdown drain (which also
            // takes this lock) never sees a run without them.
            if let Some(closed) = req.peer_closed.clone() {
                spawn_peer_close_watch(Arc::clone(&session), closed);
            }
            let service = Arc::clone(self);
            let run_session = Arc::clone(&session);
            let task = tokio::spawn(async move {
                run_session_into(service, run_session).await;
            });
            *session.run_task.lock().unwrap() = Some(task);
            tid
        };
        Ok(StartOutcome::Accepted {
            transcription_id: tid,
        })
    }

    pub fn status(&self, call_uuid: &str) -> TranscriptionStatus {
        let registry = self.lock();
        if let Some(slot) = registry.calls.get(call_uuid) {
            if let Some(current) = &slot.current {
                if let Some(session) = registry.sessions.get(current) {
                    return session.status();
                }
            }
            if let Some(last) = &slot.last {
                return TranscriptionStatus {
                    call_uuid: call_uuid.to_string(),
                    state: last.state.as_str().to_string(),
                    transcription_id: Some(last.tid.to_string()),
                    last_seq: last.last_seq,
                    reason: last.reason.clone(),
                };
            }
        }
        TranscriptionStatus::idle(call_uuid)
    }

    /// Stop the current session for `call_uuid`. Idempotent for an
    /// already-terminal id; never touches a later session.
    pub async fn stop(
        self: &Arc<Self>,
        call_uuid: &str,
        transcription_id: &str,
    ) -> Result<StopOutcome, StopError> {
        let requested = TranscriptionId::from_string(transcription_id.to_string());
        let session = {
            let registry = self.lock();
            match registry.calls.get(call_uuid) {
                Some(slot) => {
                    if slot.current.as_ref() == Some(&requested) {
                        registry
                            .sessions
                            .get(&requested)
                            .cloned()
                            .ok_or(StopError::NotFound)?
                    } else if slot.last.as_ref().map(|l| &l.tid) == Some(&requested) {
                        return Ok(StopOutcome { stopped: false });
                    } else if registry.sessions.contains_key(&requested) {
                        return Err(StopError::NotCurrent);
                    } else {
                        return Err(StopError::NotFound);
                    }
                }
                None => {
                    if registry.sessions.contains_key(&requested) {
                        return Err(StopError::NotCurrent);
                    }
                    return Err(StopError::NotFound);
                }
            }
        };
        session.finish(RunState::Ended, "stopped");
        let run_task = session.run_task.lock().unwrap().take();
        let tasks: Vec<_> = session.tasks.lock().unwrap().drain(..).collect();
        let deadline = tokio::time::Instant::now() + self.orch.provider_teardown_timeout();
        if let Some(mut task) = run_task {
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                task.abort();
            }
        }
        for mut task in tasks {
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                task.abort();
            }
        }
        Ok(StopOutcome { stopped: true })
    }
}

/// Shutdown hook the orchestrator calls for each registered dual-leg service.
pub(crate) trait DualDrain: Send + Sync {
    /// Refuse new starts and end every live run with reason `shutdown`.
    /// Returns the run tasks, which the caller joins under its deadline.
    fn begin_drain(&self) -> Vec<JoinHandle<()>>;
}

impl DualDrain for DualTranscriptionService {
    fn begin_drain(&self) -> Vec<JoinHandle<()>> {
        // Take the handles and mark draining under one lock, so a start that
        // races the drain is either refused or fully attached before it.
        let (sessions, handles) = {
            let mut registry = self.lock();
            registry.draining = true;
            let sessions: Vec<Arc<SessionShared>> = registry.sessions.values().cloned().collect();
            let handles = sessions
                .iter()
                .filter_map(|session| session.run_task.lock().unwrap().take())
                .collect();
            (sessions, handles)
        };
        // Finish outside the registry lock: finishing takes it to finalize.
        for session in sessions {
            session.finish(RunState::Ended, "shutdown");
        }
        handles
    }
}

/// End a run when its peer closes, unless it ended first. Spawned in the step
/// that creates the run, so the run never exists without this watcher.
fn spawn_peer_close_watch(session: Arc<SessionShared>, closed: CancellationToken) {
    tokio::spawn(async move {
        tokio::select! {
            _ = closed.cancelled() => {
                session.finish(RunState::Ended, "peer_closed");
            }
            _ = session.stop.cancelled() => {}
        }
    });
}

impl Drop for DualTranscriptionService {
    fn drop(&mut self) {
        if let Some(task) = self.supervisor.lock().unwrap().take() {
            task.abort();
        }
    }
}

fn fingerprint(req: &StartRequest) -> String {
    format!(
        "{}\u{0}{}\u{0}{}",
        req.call_uuid, req.assignment_id, req.profile_id
    )
}

/// Re-read the media plane's authoritative assignment and require it to still
/// name the same two legs and bridge generation this session was started for.
fn assignment_still_current(service: &DualTranscriptionService, session: &SessionShared) -> bool {
    service
        .source
        .current(&session.call_uuid)
        .map(|current| {
            current.bridge_id == session.bridge_id
                && current.customer == session.customer
                && current.agent == session.agent
        })
        .unwrap_or(false)
}

/// Open one leg's ASR stream. The open is bounded by the provider teardown
/// timeout and ends early when the run stops (a stop, hangup, assignment
/// change or drain). It runs in its own task, so an open that is abandoned
/// still gets its stream closed if the provider answers later.
async fn open_leg(
    service: &DualTranscriptionService,
    session: &SessionShared,
    connection: ConnectionId,
    config: AsrConfig,
) -> Option<Box<dyn AsrStream>> {
    let limit = service.orch.provider_teardown_timeout();
    let provider = Arc::clone(&service.provider);
    let mut open = tokio::spawn(async move { provider.open_stream(connection, config).await });
    let joined = tokio::select! {
        _ = session.stop.cancelled() => None,
        joined = tokio::time::timeout(limit, &mut open) => Some(joined),
    };
    match joined {
        Some(Ok(Ok(Ok(stream)))) => Some(stream),
        // The provider refused the open, or the task failed.
        Some(Ok(_)) => None,
        // Timed out or stopped: the open is still pending. Close its stream
        // if it ever opens, and give up on it after the same bound.
        Some(Err(_)) | None => {
            tokio::spawn(async move {
                if let Ok(Ok(Ok(stream))) = tokio::time::timeout(limit, open).await {
                    let _ = tokio::time::timeout(limit, stream.close()).await;
                }
            });
            None
        }
    }
}

async fn run_session_into(service: Arc<DualTranscriptionService>, session: Arc<SessionShared>) {
    if session.is_terminal() {
        return;
    }
    // Close the obvious start/tap TOCTOU: the pair can be re-bridged between
    // `start`'s validation and this task. Do not open provider streams or taps
    // for an assignment generation that is already stale.
    if !assignment_still_current(&service, &session) {
        session.finish(RunState::Ended, "assignment_changed");
        return;
    }
    let config = AsrConfig {
        language: None,
        model: if session.profile_id.is_empty() {
            None
        } else {
            Some(session.profile_id.clone())
        },
        partial_results: true,
    };

    let Some(customer_stream) =
        open_leg(&service, &session, session.customer.clone(), config.clone()).await
    else {
        session.fail("asr_open_failed");
        return;
    };
    if session.is_terminal() {
        let _ = tokio::time::timeout(
            service.orch.provider_teardown_timeout(),
            customer_stream.close(),
        )
        .await;
        return;
    }
    let Some(agent_stream) = open_leg(&service, &session, session.agent.clone(), config).await
    else {
        let _ = tokio::time::timeout(
            service.orch.provider_teardown_timeout(),
            customer_stream.close(),
        )
        .await;
        session.fail("asr_open_failed");
        return;
    };
    if session.is_terminal() {
        let _ = tokio::time::timeout(
            service.orch.provider_teardown_timeout(),
            customer_stream.close(),
        )
        .await;
        let _ = tokio::time::timeout(
            service.orch.provider_teardown_timeout(),
            agent_stream.close(),
        )
        .await;
        return;
    }

    let (customer_route, customer_rx) = match service
        .orch
        .media_tap_for_connection(session.customer.clone(), TAP_CAPACITY)
        .await
    {
        Ok(tap) => tap,
        Err(_) => {
            let _ = tokio::time::timeout(
                service.orch.provider_teardown_timeout(),
                customer_stream.close(),
            )
            .await;
            let _ = tokio::time::timeout(
                service.orch.provider_teardown_timeout(),
                agent_stream.close(),
            )
            .await;
            session.fail("media_tap_failed");
            return;
        }
    };
    let (agent_route, agent_rx) = match service
        .orch
        .media_tap_for_connection(session.agent.clone(), TAP_CAPACITY)
        .await
    {
        Ok(tap) => tap,
        Err(_) => {
            drop(customer_route);
            let _ = tokio::time::timeout(
                service.orch.provider_teardown_timeout(),
                customer_stream.close(),
            )
            .await;
            let _ = tokio::time::timeout(
                service.orch.provider_teardown_timeout(),
                agent_stream.close(),
            )
            .await;
            session.fail("media_tap_failed");
            return;
        }
    };

    session
        .routes
        .lock()
        .unwrap()
        .extend([customer_route, agent_route]);
    if session.is_terminal() {
        return;
    }
    // Re-check after the taps are attached but before publishing the session as
    // running. If the assignment changed while streams/taps were opening, end
    // this session (which drops both taps) and close the provider streams; the
    // call itself is untouched.
    if !assignment_still_current(&service, &session) {
        let _ = tokio::time::timeout(
            service.orch.provider_teardown_timeout(),
            customer_stream.close(),
        )
        .await;
        let _ = tokio::time::timeout(
            service.orch.provider_teardown_timeout(),
            agent_stream.close(),
        )
        .await;
        session.finish(RunState::Ended, "assignment_changed");
        return;
    }
    session.set_running();
    session.emit(|seq| TranscriptionEvent::Started {
        call_uuid: session.call_uuid.clone(),
        transcription_id: session.tid.clone(),
        seq,
    });

    let customer_pump = spawn_pump(
        Arc::clone(&session),
        Speaker::Customer,
        customer_stream,
        customer_rx,
        service.orch.provider_teardown_timeout(),
    );
    let agent_pump = spawn_pump(
        Arc::clone(&session),
        Speaker::Agent,
        agent_stream,
        agent_rx,
        service.orch.provider_teardown_timeout(),
    );
    session
        .tasks
        .lock()
        .unwrap()
        .extend([customer_pump, agent_pump]);

    // If stop/assignment-change won the race while we were opening providers,
    // the pumps will see the cancelled token and close on their own; this task
    // owns their handles, so wait briefly to keep cleanup ordered.
    if session.is_terminal() {
        let tasks: Vec<_> = session.tasks.lock().unwrap().drain(..).collect();
        let deadline = tokio::time::Instant::now() + service.orch.provider_teardown_timeout();
        for mut task in tasks {
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                task.abort();
            }
        }
    }
}

/// Longest provider detail the observer receives, in characters.
const PROVIDER_DETAIL_MAX_CHARS: usize = 200;

/// The provider's own text for a failed push, for the in-process observer.
///
/// Only the variants that carry text are read: `Adapter(String)` and the
/// static-message variants. `Other` erases its message (it displays as
/// "erased error"), so it is reported by its class instead.
fn provider_detail(error: &RvoipError) -> Option<String> {
    let raw = match error {
        RvoipError::Adapter(message) => message.clone(),
        RvoipError::AdmissionRejected(message)
        | RvoipError::InvalidState(message)
        | RvoipError::NotImplemented(message) => (*message).to_string(),
        other => other.to_string(),
    };
    sanitize_detail(&raw)
}

/// Make provider text safe to hand to an observer: control characters and
/// whitespace runs collapse to single spaces, and the result is capped at
/// [`PROVIDER_DETAIL_MAX_CHARS`] characters with an ellipsis. Returns `None`
/// when nothing printable remains. This bounds size and strips terminal
/// control sequences; it does not scrub secrets.
fn sanitize_detail(raw: &str) -> Option<String> {
    let collapsed = raw
        .split(|ch: char| ch.is_whitespace() || ch.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(PROVIDER_DETAIL_MAX_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{head}…"))
    } else {
        Some(head)
    }
}

fn spawn_pump(
    session: Arc<SessionShared>,
    speaker: Speaker,
    stream: Box<dyn AsrStream>,
    mut frames: tokio::sync::mpsc::Receiver<crate::stream::MediaFrame>,
    teardown: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let stream: Arc<dyn AsrStream> = Arc::from(stream);
        let mut previous_timestamp: Option<u32> = None;
        let mut previous_at: Option<DateTime<Utc>> = None;
        let mut expected_delta: Option<u32> = None;
        loop {
            tokio::select! {
                biased;
                _ = session.stop.cancelled() => break,
                frame = frames.recv() => {
                    let Some(frame) = frame else {
                        session.fail("source_closed");
                        break;
                    };
                    // An empty payload carries no audio. Skip it before the
                    // gap bookkeeping and the push, so it neither reaches a
                    // strict provider nor looks like a timing gap.
                    if frame.payload.is_empty() {
                        continue;
                    }
                    let captured_at = frame.captured_at;
                    if let (Some(previous_ts), Some(previous_at_value)) =
                        (previous_timestamp, previous_at)
                    {
                        let delta = frame.timestamp_rtp.wrapping_sub(previous_ts);
                        if delta > 0 {
                            match expected_delta {
                                None => expected_delta = Some(delta),
                                Some(expected)
                                    if expected > 0
                                        && delta > expected.saturating_mul(3) / 2 =>
                                {
                                    let from = (previous_at_value - session.started_at_utc)
                                        .num_milliseconds()
                                        .max(0) as u64;
                                    let to = (captured_at - session.started_at_utc)
                                        .num_milliseconds()
                                        .max(0) as u64;
                                    session.emit_gap(speaker, from, to);
                                }
                                _ => {}
                            }
                        }
                    }
                    previous_timestamp = Some(frame.timestamp_rtp);
                    previous_at = Some(captured_at);
                    let pushed = tokio::select! {
                        _ = session.stop.cancelled() => break,
                        pushed = stream.push(frame) => pushed,
                    };
                    if let Err(error) = pushed {
                        session.fail_with_detail(
                            "asr_push_failed",
                            provider_detail(&error),
                        );
                        break;
                    }
                }
                result = stream.next() => {
                    match result {
                        Some(result) => session.on_result(speaker, result),
                        None => {
                            if !session.stop.is_cancelled() {
                                session.fail("asr_closed");
                            }
                            break;
                        }
                    }
                }
            }
        }
        let _ = tokio::time::timeout(teardown, stream.close()).await;
    })
}

// ---------------------------------------------------------------------------
// Assignment-change supervisor
// ---------------------------------------------------------------------------

async fn supervisor_loop(orch: Arc<Orchestrator>, registry: Arc<Mutex<Registry>>) {
    let mut events = orch.subscribe_events();
    loop {
        match events.recv().await {
            Ok(event) => handle_event(&orch, &registry, event),
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                revalidate_all(&orch, &registry)
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

fn handle_event(orch: &Arc<Orchestrator>, registry: &Arc<Mutex<Registry>>, event: Event) {
    match event {
        Event::ConnectionsUnbridged { bridge_id, .. } => finish_matching(
            registry,
            |session| session.bridge_id == bridge_id,
            "assignment_ended",
        ),
        Event::PeerHandoffCommitted {
            previous_bridge_id, ..
        } => finish_matching(
            registry,
            |session| session.bridge_id == previous_bridge_id,
            "assignment_changed",
        ),
        Event::ConnectionsBridged {
            bridge_id, a, b, ..
        } => finish_matching(
            registry,
            |session| {
                session.bridge_id != bridge_id
                    && (session.customer == a
                        || session.customer == b
                        || session.agent == a
                        || session.agent == b)
            },
            "assignment_changed",
        ),
        Event::ConnectionEnded { connection_id, .. }
        | Event::ConnectionFailed { connection_id, .. } => finish_matching(
            registry,
            |session| session.customer == connection_id || session.agent == connection_id,
            "hangup",
        ),
        Event::SessionEnded { session_id, .. } | Event::SessionFailed { session_id, .. } => {
            finish_matching(
                registry,
                |session| {
                    session.customer_session.as_ref() == Some(&session_id)
                        || session.agent_session.as_ref() == Some(&session_id)
                },
                "hangup",
            )
        }
        _ => {}
    }
    // The bridge map is the final authority for a lagged/racing event stream.
    revalidate_all(orch, registry);
}

fn finish_matching(
    registry: &Arc<Mutex<Registry>>,
    predicate: impl Fn(&SessionShared) -> bool,
    reason: &str,
) {
    let sessions: Vec<_> = {
        let registry = registry.lock().unwrap();
        registry
            .sessions
            .values()
            .filter(|session| predicate(session))
            .cloned()
            .collect()
    };
    for session in sessions {
        session.finish(RunState::Ended, reason);
    }
}

fn revalidate_all(orch: &Arc<Orchestrator>, registry: &Arc<Mutex<Registry>>) {
    let sessions: Vec<_> = {
        let registry = registry.lock().unwrap();
        registry.sessions.values().cloned().collect()
    };
    for session in sessions {
        if session.is_terminal() {
            continue;
        }
        let customer_bridge = orch.bridge_id_for_connection(&session.customer);
        let agent_bridge = orch.bridge_id_for_connection(&session.agent);
        let bridged = customer_bridge.as_ref() == Some(&session.bridge_id)
            && agent_bridge.as_ref() == Some(&session.bridge_id);
        let leg_alive = |session_id: &Option<SessionId>| match session_id {
            Some(session_id) => orch
                .session(session_id)
                .map(|session| {
                    !matches!(
                        session.read().expect("session lock poisoned").state,
                        SessionState::Ended | SessionState::Failed
                    )
                })
                .unwrap_or(false),
            None => true,
        };
        // Both legs' Sessions must stay live; on a cross-session bridge either
        // leg's Session ending (and taking its leg with it) ends the session.
        let session_alive =
            leg_alive(&session.customer_session) && leg_alive(&session.agent_session);
        if !bridged {
            session.finish(RunState::Ended, "assignment_changed");
        } else if !session_alive {
            session.finish(RunState::Ended, "hangup");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{provider_detail, sanitize_detail, PROVIDER_DETAIL_MAX_CHARS};
    use crate::error::RvoipError;

    #[test]
    fn empty_or_blank_provider_text_yields_no_detail() {
        assert_eq!(sanitize_detail(""), None);
        assert_eq!(sanitize_detail(" \t\r\n\u{1b}"), None);
    }

    #[test]
    fn control_characters_and_whitespace_runs_collapse_to_single_spaces() {
        assert_eq!(
            sanitize_detail("  rate\r\n limited\tby\u{0}provider  ").as_deref(),
            Some("rate limited by provider")
        );
    }

    #[test]
    fn long_provider_text_is_capped_with_an_ellipsis() {
        let long = "a".repeat(PROVIDER_DETAIL_MAX_CHARS + 50);
        let detail = sanitize_detail(&long).expect("detail");
        assert_eq!(detail.chars().count(), PROVIDER_DETAIL_MAX_CHARS + 1);
        assert!(detail.ends_with('…'));

        let exact = "b".repeat(PROVIDER_DETAIL_MAX_CHARS);
        assert_eq!(sanitize_detail(&exact).as_deref(), Some(exact.as_str()));
    }

    #[test]
    fn only_text_carrying_errors_expose_their_message() {
        assert_eq!(
            provider_detail(&RvoipError::Adapter("quota exceeded".into())).as_deref(),
            Some("quota exceeded")
        );
        assert_eq!(
            provider_detail(&RvoipError::AdmissionRejected("scripted")).as_deref(),
            Some("scripted")
        );
        // Class-only text, never a secret-bearing message.
        let class_only = provider_detail(&RvoipError::OutboundNotSent).expect("class");
        assert!(class_only.contains("class=outbound-not-sent"));
    }
}
