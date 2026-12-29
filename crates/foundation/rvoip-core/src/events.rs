use crate::adapter::{EndReason, TransferStatus, TransferTarget};
use crate::identity::{AuthenticatedPrincipal, IdentityAssurance};
use crate::ids::{
    AiAttachmentId, BridgeId, ConnectionId, ConversationId, IdentityId, ListenerId, MessageId,
    ParticipantId, RecordingId, SessionId, StreamId, TenantId, TranscriptionId,
};
use crate::participant::ParticipantRole;
use crate::store::VconHandle;
use crate::stream::QualitySnapshot;
use crate::transcript::{TranscriptSegment, TranscriptionEndReason};
use crate::vcon::VconRef;
use crate::DataMessage;
use chrono::{DateTime, Utc};
use rvoip_infra_common::events::cross_crate::{RvoipCoreCrossCrateEvent, RvoipCrossCrateEvent};
use std::fmt;

/// Why bounded provider teardown for an attachment did not finish cleanly.
/// Carries no provider content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProviderTeardownFailure {
    /// The provider did not finish within the configured teardown timeout
    /// (see `Orchestrator::set_provider_teardown_timeout`); its task was
    /// aborted.
    TimedOut,
    /// `AsrStream::close` returned an error.
    CloseFailed,
    /// The attachment task ended abnormally (for example, it panicked).
    TaskFailed,
}

impl ProviderTeardownFailure {
    /// Stable lowercase name, used by the cross-crate projection.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TimedOut => "timed_out",
            Self::CloseFailed => "close_failed",
            Self::TaskFailed => "task_failed",
        }
    }
}

pub use rvoip_core_traits::harness::{
    AiTerminalFailure, AiTerminalOutcome, ToolFailure, ToolOutcomeKind,
};

/// Why a recording lost or could not finish its output. Carries no media,
/// sink error text or other content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecordingFailure {
    /// `RecordingSink::write` returned an error. The Connection whose frame
    /// failed stops feeding the recording; other Connections in the same
    /// recording keep offering their frames to the sink. Reported once per
    /// recording.
    SinkWriteFailed,
    /// `RecordingSink::close` returned an error, so no artifact was produced
    /// and no [`Event::RecordingComplete`] follows.
    SinkCloseFailed,
}

impl RecordingFailure {
    /// Stable lowercase name, used by the cross-crate projection.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SinkWriteFailed => "sink_write_failed",
            Self::SinkCloseFailed => "sink_close_failed",
        }
    }
}

/// Why a transcription lost audio or did not shut down cleanly. Carries no
/// transcript text, audio or provider error text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TranscriptionFailure {
    /// `AsrStream::push` returned an error. The transcription stops taking
    /// audio for that stream.
    PushFailed,
    /// `AsrStream::close` returned an error.
    CloseFailed,
    /// The provider did not finish within the provider teardown timeout
    /// (see `Orchestrator::set_provider_teardown_timeout`); its task was
    /// aborted.
    TeardownTimedOut,
    /// The transcription task ended abnormally (for example, it panicked).
    TaskFailed,
    /// The leg's ASR stream did not open: the provider failed, or did not
    /// open it within the provider teardown timeout. Reported on the leg of
    /// a Session member or a handoff target, which never ran.
    OpenFailed,
}

impl TranscriptionFailure {
    /// Stable lowercase name, used by the cross-crate projection.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PushFailed => "push_failed",
            Self::CloseFailed => "close_failed",
            Self::TeardownTimedOut => "teardown_timed_out",
            Self::TaskFailed => "task_failed",
            Self::OpenFailed => "open_failed",
        }
    }
}

/// Why a Session's vCon was not produced. Carries no vCon content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum VconFailure {
    /// Converting, validating or serializing the Session's vCon failed.
    EncodeFailed,
    /// `VconStore::put` returned an error.
    StoreFailed,
}

impl VconFailure {
    /// Stable lowercase name, used by the cross-crate projection.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EncodeFailed => "encode_failed",
            Self::StoreFailed => "store_failed",
        }
    }
}

/// Why a prepared peer handoff did not commit. Carries no media or
/// content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PeerHandoffFailure {
    /// The prepared handoff was abandoned or dropped before commit.
    Abandoned,
    /// The retiring peer's transport deliveries did not drain within the
    /// commit timeout; the original bridge is undisturbed.
    TimedOut,
    /// A non-suspending commit found a transport delivery in flight.
    DeliveryInFlight,
    /// A concurrent replacement retired the bridge generation first.
    Superseded,
    /// The commit was refused for another reason: an endpoint or the
    /// bridge's data route ended, or the handoff belongs to another
    /// Orchestrator.
    Rejected,
}

impl PeerHandoffFailure {
    /// Stable lowercase name, used by the cross-crate projection.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Abandoned => "abandoned",
            Self::TimedOut => "timed_out",
            Self::DeliveryInFlight => "delivery_in_flight",
            Self::Superseded => "superseded",
            Self::Rejected => "rejected",
        }
    }
}

/// Normalized event vocabulary emitted by rvoip-core. Adapters produce
/// `AdapterEvent`s, which are translated into these by the orchestrator.
///
/// In step 4 these will be wired through `infra-common`'s
/// `RvoipCrossCrateEvent::Core(RvoipCoreCrossCrateEvent)` variant. Steps 1-2
/// keep them as a plain enum so the surface is reviewable in isolation.
///
/// All variants carry timestamps; routing-relevant identifiers
/// (`tenant_id`/`conversation_id`/`session_id`/`connection_id`/`correlation_id`)
/// are added by the cross-crate envelope wrapper at publish time, per
/// INTERFACE_DESIGN §5.
#[derive(Clone)]
#[non_exhaustive]
pub enum Event {
    // --- Conversation lifecycle ---
    ConversationOpened {
        conversation_id: ConversationId,
        at: DateTime<Utc>,
    },
    ConversationClosed {
        conversation_id: ConversationId,
        at: DateTime<Utc>,
    },

    // --- Session lifecycle ---
    SessionStarted {
        session_id: SessionId,
        conversation_id: ConversationId,
        at: DateTime<Utc>,
    },
    SessionEnded {
        session_id: SessionId,
        /// P9 — quality / accounting payload aggregated over the
        /// Session's lifetime. `None` when no quality samples landed
        /// (e.g. message-only Session).
        report: Option<SessionQualityReport>,
        at: DateTime<Utc>,
    },
    /// A Session lost its last Connection and, because
    /// `Config::session_grace_period` is set, stays open until `expires_at`
    /// for a Connection to rejoin it.
    SessionGraceStarted {
        session_id: SessionId,
        expires_at: DateTime<Utc>,
        at: DateTime<Utc>,
    },
    /// A Connection joined a Session during its grace window; the Session
    /// carries on.
    SessionGraceRejoined {
        session_id: SessionId,
        connection_id: ConnectionId,
        at: DateTime<Utc>,
    },
    /// A Session's grace window passed with no Connection rejoining. The
    /// Session ends next (`SessionEnded` follows).
    SessionGraceExpired {
        session_id: SessionId,
        at: DateTime<Utc>,
    },
    SessionFailed {
        session_id: SessionId,
        detail: String,
        at: DateTime<Utc>,
    },

    // --- Connection lifecycle ---
    ConnectionInbound {
        connection_id: ConnectionId,
        at: DateTime<Utc>,
    },
    ConnectionOutbound {
        connection_id: ConnectionId,
        at: DateTime<Utc>,
    },
    ConnectionConnected {
        connection_id: ConnectionId,
        at: DateTime<Utc>,
    },
    /// A peer completed the UCTP auth handshake on this Connection.
    /// Fires immediately after `ConnectionInbound` for UCTP-family
    /// substrates; absent for substrates that don't model peer-level
    /// auth (SIP, WebRTC). The `participant_id` is the peer's claimed
    /// identifier from `auth.session`; `identity_id` is the
    /// server-issued binding. Plan §7 G1 / A3.
    ConnectionAuthenticated {
        connection_id: ConnectionId,
        identity_id: String,
        participant_id: String,
        assurance: IdentityAssurance,
        at: DateTime<Utc>,
    },
    /// Complete principal retained alongside the legacy authentication event.
    /// Authorization decisions should compare `principal.ownership_key()`.
    ConnectionPrincipalAuthenticated {
        connection_id: ConnectionId,
        participant_id: String,
        principal: AuthenticatedPrincipal,
        at: DateTime<Utc>,
    },
    /// Early states (per INTERFACE_DESIGN §5).
    ConnectionProgress {
        connection_id: ConnectionId,
        kind: ConnectionProgressKind,
        at: DateTime<Utc>,
    },
    ConnectionEnded {
        connection_id: ConnectionId,
        reason: EndReason,
        at: DateTime<Utc>,
    },
    ConnectionFailed {
        connection_id: ConnectionId,
        detail: String,
        at: DateTime<Utc>,
    },

    // --- Bridge lifecycle ---
    ConnectionsBridged {
        bridge_id: BridgeId,
        a: ConnectionId,
        b: ConnectionId,
        at: DateTime<Utc>,
    },
    ConnectionsUnbridged {
        bridge_id: BridgeId,
        at: DateTime<Utc>,
    },
    /// A peer handoff was prepared: the replacement routes for `target` are
    /// installed but silent, and the bridge still forwards to `source`. It
    /// is followed by exactly one [`Self::PeerHandoffCommitted`] or
    /// [`Self::PeerHandoffFailed`] for the same `previous_bridge_id` and
    /// `target`.
    PeerHandoffStarted {
        previous_bridge_id: BridgeId,
        retained: ConnectionId,
        source: ConnectionId,
        target: ConnectionId,
        at: DateTime<Utc>,
    },
    /// A prepared peer handoff was rolled back; the bridge keeps forwarding
    /// to its original peer.
    PeerHandoffFailed {
        previous_bridge_id: BridgeId,
        target: ConnectionId,
        reason: PeerHandoffFailure,
        at: DateTime<Utc>,
    },
    /// Published after ownership commit, before compatibility bridge events.
    /// Identifies one peer replacement, not a retained-connection termination.
    PeerHandoffCommitted {
        previous_bridge_id: BridgeId,
        bridge_id: BridgeId,
        retained: ConnectionId,
        source: ConnectionId,
        target: ConnectionId,
        at: DateTime<Utc>,
    },

    // --- Transfer ---
    /// Legacy compatibility event indicating that an adapter accepted the
    /// transfer command for submission. It is not a final transfer outcome;
    /// use [`Self::ConnectionTransferStatus`] for authoritative completion.
    ConnectionTransferred {
        connection_id: ConnectionId,
        target: TransferTarget,
        at: DateTime<Utc>,
    },
    /// Protocol-authoritative asynchronous transfer progress or completion.
    ConnectionTransferStatus {
        connection_id: ConnectionId,
        status: TransferStatus,
        at: DateTime<Utc>,
    },

    // --- Participant lifecycle (per-Session) ---
    ParticipantJoined {
        session_id: SessionId,
        participant_id: ParticipantId,
        at: DateTime<Utc>,
    },
    ParticipantLeft {
        session_id: SessionId,
        participant_id: ParticipantId,
        at: DateTime<Utc>,
    },
    /// A Participant's voip-3 role changed. `session_id` is set when the
    /// Participant is in exactly one Active Session; otherwise `None`.
    ParticipantRoleChanged {
        conversation_id: ConversationId,
        session_id: Option<SessionId>,
        participant_id: ParticipantId,
        from: ParticipantRole,
        to: ParticipantRole,
        at: DateTime<Utc>,
    },

    // --- AI / listener attach ---
    /// An AI agent was attached to a Connection.
    #[non_exhaustive]
    AiAttached {
        connection_id: ConnectionId,
        attachment_id: AiAttachmentId,
        /// The Participant the agent joined the Connection's Session as.
        /// `None` when the Connection is not bound to a Session.
        participant_id: Option<ParticipantId>,
        /// The agent's name: `AiAttachOptions::agent`.
        provider_ref: String,
        /// `AiAttachOptions::agent_version`, as the application gave it.
        agent_version: Option<String>,
        at: DateTime<Utc>,
    },
    AiDetached {
        attachment_id: AiAttachmentId,
        at: DateTime<Utc>,
    },
    /// How an AI attachment ended. Emitted once per attachment, right before
    /// its [`Self::AiDetached`] (and after any [`Self::AiTeardownFailed`]).
    /// The outcome describes why the attachment ended; a teardown problem is
    /// reported separately by `AiTeardownFailed`.
    AiTerminated {
        attachment_id: AiAttachmentId,
        outcome: AiTerminalOutcome,
        at: DateTime<Utc>,
    },
    /// Bounded provider cleanup for an AI attachment did not finish cleanly.
    /// Emitted before the attachment's [`Self::AiDetached`]; local routes and
    /// the admission permit have already been released.
    AiTeardownFailed {
        attachment_id: AiAttachmentId,
        reason: ProviderTeardownFailure,
        at: DateTime<Utc>,
    },
    ListenerAttached {
        listener_id: ListenerId,
        at: DateTime<Utc>,
    },
    ListenerDetached {
        listener_id: ListenerId,
        at: DateTime<Utc>,
    },

    // --- Messaging ---
    MessageReceived {
        message_id: MessageId,
        conversation_id: ConversationId,
        at: DateTime<Utc>,
    },
    DataMessageReceived {
        connection_id: ConnectionId,
        message: DataMessage,
        at: DateTime<Utc>,
    },
    MessageSent {
        message_id: MessageId,
        conversation_id: ConversationId,
        at: DateTime<Utc>,
    },
    MessageDelivered {
        message_id: MessageId,
        at: DateTime<Utc>,
    },
    MessageRead {
        message_id: MessageId,
        at: DateTime<Utc>,
    },

    // --- DTMF ---
    DtmfReceived {
        connection_id: ConnectionId,
        digits: String,
        at: DateTime<Utc>,
    },

    // --- Transcription / recording ---
    TranscriptTurn {
        stream_id: StreamId,
        speaker: Option<ParticipantId>,
        text: String,
        confidence: f32,
        is_final: bool,
        assigned_provider: Option<String>,
        at: DateTime<Utc>,
    },
    /// One segment of a run started with
    /// [`Orchestrator::start_transcription_with`](crate::Orchestrator::start_transcription_with).
    /// Such a run emits only these, never `TranscriptTurn`. Boxed so that
    /// every event does not pay for its size.
    TranscriptSegment(Box<TranscriptSegment>),
    /// A run started with `start_transcription_with` is running. It precedes
    /// the run's first segment and leg event.
    TranscriptionStarted {
        transcription_id: TranscriptionId,
        at: DateTime<Utc>,
    },
    /// One leg of a per-segment run ended. Each leg that ran emits this once,
    /// after its last segment; the run's other legs may continue. A leg whose
    /// stream never opened emits this with `Failed(OpenFailed)` and no
    /// segments, and it counts as nothing else.
    TranscriptionLegEnded {
        transcription_id: TranscriptionId,
        participant_id: ParticipantId,
        connection_id: ConnectionId,
        reason: TranscriptionEndReason,
        at: DateTime<Utc>,
    },
    /// A per-segment run ended. It is the run's last event, emitted once,
    /// after every leg's end. `reason` is why the run was stopped, drained
    /// or ended: a stop or a drain, the audio of its only leg ending, or the
    /// failure of the current leg of a Connection run, including a leg closed
    /// out at teardown. A leg retired by a handoff does not decide it, and a
    /// failure of one leg of a Session run does not decide the reason. `last_seq`
    /// is the highest segment `seq` emitted, or 0 when none was.
    TranscriptionEnded {
        transcription_id: TranscriptionId,
        reason: TranscriptionEndReason,
        last_seq: u64,
        at: DateTime<Utc>,
    },
    RecordingStarted {
        recording_id: RecordingId,
        at: DateTime<Utc>,
    },
    RecordingStopped {
        recording_id: RecordingId,
        at: DateTime<Utc>,
    },
    RecordingComplete {
        recording_id: RecordingId,
        sink: String,
        /// The vCon this recording will belong to:
        /// `VconRef::Local { uuid }` with the uuid of its Session's vCon,
        /// fixed when the recording started.
        ///
        /// It is a reference, not a finished vCon. The vCon is written when
        /// the Session ends, so it may not exist yet, and it may never exist:
        /// if the vCon store write fails (announced by [`Self::VconFailed`])
        /// or the process stops before the Session ends, no vCon with this
        /// uuid is ever stored. [`Self::VconReady`] and
        /// [`Self::RecordingVconLinked`] carry the same uuid once it is
        /// stored; a store can also look it up with
        /// [`VconStore::get_by_uuid`](crate::store::VconStore::get_by_uuid).
        ///
        /// `None` when the `vcon` feature is off, when
        /// `Config::capture_session_vcon` is off, or when the recording was
        /// not part of a Session.
        vcon_ref: Option<VconRef>,
        at: DateTime<Utc>,
    },
    /// A recording lost audio or could not produce its artifact. Emitted at
    /// most once per reason for a recording; see [`RecordingFailure`].
    RecordingFailed {
        recording_id: RecordingId,
        reason: RecordingFailure,
        at: DateTime<Utc>,
    },
    /// A transcription lost audio or did not shut down cleanly; see
    /// [`TranscriptionFailure`].
    TranscriptionFailed {
        transcription_id: TranscriptionId,
        reason: TranscriptionFailure,
        at: DateTime<Utc>,
    },

    // --- vCon ---
    /// A Session's vCon was stored.
    #[non_exhaustive]
    VconReady {
        session_id: SessionId,
        handle: VconHandle,
        /// The stored vCon's uuid, as carried by its recordings'
        /// [`Self::RecordingComplete`] `vcon_ref`.
        uuid: uuid::Uuid,
        at: DateTime<Utc>,
    },
    /// A recording started under a Session belongs to that Session's
    /// finalized vCon. Emitted once per recording, right after the Session's
    /// [`Self::VconReady`], with the same `handle`. `connection_ids` are the
    /// Connections the recording tapped. Use it to correlate a
    /// [`Self::RecordingComplete`] with the vCon without keeping a
    /// Recording-to-Session index.
    #[non_exhaustive]
    RecordingVconLinked {
        recording_id: RecordingId,
        session_id: SessionId,
        connection_ids: Vec<ConnectionId>,
        handle: VconHandle,
        /// The vCon's uuid, the same as in [`Self::VconReady`].
        uuid: uuid::Uuid,
        at: DateTime<Utc>,
    },
    /// Who a recording heard, and through which Connection, for one
    /// stretch of time. Follows the recording's [`Self::RecordingVconLinked`]
    /// with the same `handle`: one event per Connection the recording
    /// tapped, attributed to that Connection's participant. A participant
    /// who changed Connection during the recording has one event per
    /// Connection. `ended_at` is `None` if the recording was still running
    /// when the vCon was finalized.
    RecordingParticipantProvenance {
        recording_id: RecordingId,
        session_id: SessionId,
        handle: VconHandle,
        participant_id: ParticipantId,
        connection_id: ConnectionId,
        started_at: DateTime<Utc>,
        ended_at: Option<DateTime<Utc>>,
        at: DateTime<Utc>,
    },
    VconRedacted {
        session_id: SessionId,
        old: VconHandle,
        new: VconHandle,
        at: DateTime<Utc>,
    },
    /// The Session ended but its vCon was not produced, so no
    /// [`Self::VconReady`] (and no [`Self::RecordingVconLinked`]) follows.
    VconFailed {
        session_id: SessionId,
        reason: VconFailure,
        at: DateTime<Utc>,
    },

    // --- Identity ---
    IdentityAssuranceChanged {
        connection_id: ConnectionId,
        identity_id: Option<IdentityId>,
        at: DateTime<Utc>,
    },

    /// P12.6 — emitted after `Orchestrator::request_step_up` has
    /// pushed an `identity.step-up-request` to the peer's adapter. The
    /// consumer can use this as a positive signal that the request
    /// reached the wire. Carries the requested assurance for context.
    IdentityStepUpRequested {
        connection_id: ConnectionId,
        required: crate::capability::IdentityAssuranceRequirement,
        at: DateTime<Utc>,
    },

    /// P12.6 — peer sent an `identity.step-up-response`. Consumer
    /// resolves the `(method, credential)` pair to a
    /// [`crate::identity::Credential`] and calls
    /// [`crate::Orchestrator::complete_step_up`] to finish the
    /// round-trip (which emits `IdentityAssuranceChanged` on success).
    IdentityStepUpResponseReceived {
        connection_id: ConnectionId,
        method: String,
        credential: String,
        at: DateTime<Utc>,
    },

    // --- Registration (emitted by adapters that include a registrar) ---
    RegistrationChanged {
        aor: String,
        at: DateTime<Utc>,
    },
    RegistrationHeartbeat {
        aor: String,
        at: DateTime<Utc>,
    },

    // --- Observability ---
    CapacityReport {
        tenant_id: Option<TenantId>,
        active_connections: u64,
        active_bridges: u64,
        admission_in_use: u64,
        at: DateTime<Utc>,
    },
    UsageRecord {
        tenant_id: TenantId,
        kind: UsageKind,
        units: u64,
        at: DateTime<Utc>,
    },
    Anomaly {
        kind: AnomalyKind,
        connection_id: Option<ConnectionId>,
        detail: String,
        at: DateTime<Utc>,
    },
    MediaQuality {
        connection_id: ConnectionId,
        snapshot: QualitySnapshot,
        at: DateTime<Utc>,
    },

    /// P5 — fired when ASR detects speech while a TTS playback is
    /// in flight. The orchestrator's AI loop cancels the current
    /// playback before firing this; downstream consumers can use it
    /// for analytics (barge-in count is one of the AI-quality
    /// signals PRD §11 calls out).
    BargeInDetected {
        connection_id: ConnectionId,
        ai_attachment_id: AiAttachmentId,
        at: DateTime<Utc>,
    },

    /// P8 — active-speaker advisory per CONVERSATION_PROTOCOL §6
    /// `stream.active-speaker`. Emitted (optionally) by the UCTP
    /// coordinator when audio-level extension data identifies a new
    /// dominant speaker. Pure advisory — subscribers may use it to
    /// drive UI focus; no media routing decisions are made off it.
    ActiveSpeakerChanged {
        session_id: SessionId,
        connection_id: ConnectionId,
        audio_level_dbov: i8,
        at: DateTime<Utc>,
    },

    // --- AI activity (reported by AI providers) ---
    /// An AI provider heard `participant_id` start speaking (the agent itself
    /// or the person on the call). `connection_id` is the AI provider's
    /// Connection. See [`crate::Orchestrator::report_ai_activity`].
    #[non_exhaustive]
    AiSpeechStarted {
        session_id: SessionId,
        participant_id: ParticipantId,
        connection_id: ConnectionId,
        at: DateTime<Utc>,
    },
    /// An AI provider heard `participant_id` stop speaking.
    #[non_exhaustive]
    AiSpeechStopped {
        session_id: SessionId,
        participant_id: ParticipantId,
        connection_id: ConnectionId,
        at: DateTime<Utc>,
    },
    /// An AI provider's partial or final transcript of `participant_id`.
    /// `text` is `None` unless the application opted in with
    /// [`crate::Orchestrator::set_ai_activity_content`].
    #[non_exhaustive]
    AiTranscript {
        session_id: SessionId,
        participant_id: ParticipantId,
        connection_id: ConnectionId,
        is_final: bool,
        text: Option<String>,
        at: DateTime<Utc>,
    },
    /// The AI agent `participant_id` asked for a tool. `tool_name` is set
    /// when the provider named a plain identifier; `arguments` is `None`
    /// unless the application opted in with
    /// [`crate::Orchestrator::set_ai_activity_content`].
    ///
    /// Also sent for each tool call of an in-process agent, and of an
    /// `attach_ai` agent's
    /// [`DialogAction::CallTools`](crate::harness::DialogAction::CallTools),
    /// when its Connection is in a Session. `connection_id` is an in-process
    /// agent's own Connection, or the one an `attach_ai` agent is attached to.
    /// `call_id` is set when the call's ID is a plain identifier, and
    /// `tool_name` needs the same opt-in as `arguments`.
    #[non_exhaustive]
    AiToolIntent {
        session_id: SessionId,
        participant_id: ParticipantId,
        connection_id: ConnectionId,
        call_id: Option<String>,
        tool_name: Option<String>,
        arguments: Option<String>,
        at: DateTime<Utc>,
    },
    /// A tool call announced by [`Self::AiToolIntent`] ended. Sent once for
    /// each call rvoip ran or refused, also when the agent's session ended first
    /// (as `Cancelled`). `duration_ms` counts from the start of the action.
    /// The result itself is never in an event.
    #[non_exhaustive]
    AiToolCompleted {
        session_id: SessionId,
        participant_id: ParticipantId,
        connection_id: ConnectionId,
        call_id: Option<String>,
        /// `None` unless the application opted in with
        /// [`crate::Orchestrator::set_ai_activity_content`].
        tool_name: Option<String>,
        outcome: ToolOutcomeKind,
        duration_ms: u64,
        at: DateTime<Utc>,
    },
}

impl fmt::Debug for Event {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConversationOpened { .. } => formatter.write_str("ConversationOpened"),
            Self::ConversationClosed { .. } => formatter.write_str("ConversationClosed"),
            Self::SessionStarted { .. } => formatter.write_str("SessionStarted"),
            Self::SessionEnded { report, .. } => formatter
                .debug_struct("SessionEnded")
                .field("quality_report_present", &report.is_some())
                .finish(),
            Self::SessionGraceStarted { .. } => formatter.write_str("SessionGraceStarted"),
            Self::SessionGraceRejoined { .. } => formatter.write_str("SessionGraceRejoined"),
            Self::SessionGraceExpired { .. } => formatter.write_str("SessionGraceExpired"),
            Self::SessionFailed { detail, .. } => formatter
                .debug_struct("SessionFailed")
                .field("detail_present", &!detail.is_empty())
                .field("detail_bytes", &detail.len())
                .finish(),
            Self::ConnectionInbound { .. } => formatter.write_str("ConnectionInbound"),
            Self::ConnectionOutbound { .. } => formatter.write_str("ConnectionOutbound"),
            Self::ConnectionConnected { .. } => formatter.write_str("ConnectionConnected"),
            Self::ConnectionAuthenticated { .. } => formatter.write_str("ConnectionAuthenticated"),
            Self::ConnectionPrincipalAuthenticated { .. } => {
                formatter.write_str("ConnectionPrincipalAuthenticated")
            }
            Self::ConnectionProgress { kind, .. } => formatter
                .debug_struct("ConnectionProgress")
                .field("kind", kind)
                .finish(),
            Self::ConnectionEnded { .. } => formatter.write_str("ConnectionEnded"),
            Self::ConnectionFailed { detail, .. } => formatter
                .debug_struct("ConnectionFailed")
                .field("detail_present", &!detail.is_empty())
                .field("detail_bytes", &detail.len())
                .finish(),
            Self::ConnectionsBridged { .. } => formatter.write_str("ConnectionsBridged"),
            Self::ConnectionsUnbridged { .. } => formatter.write_str("ConnectionsUnbridged"),
            Self::PeerHandoffStarted { .. } => formatter.write_str("PeerHandoffStarted"),
            Self::PeerHandoffFailed { reason, .. } => formatter
                .debug_struct("PeerHandoffFailed")
                .field("reason", reason)
                .finish(),
            Self::PeerHandoffCommitted { .. } => formatter.write_str("PeerHandoffCommitted"),
            Self::ConnectionTransferred { .. } => formatter.write_str("ConnectionTransferred"),
            Self::ConnectionTransferStatus { status, .. } => formatter
                .debug_struct("ConnectionTransferStatus")
                .field("status", status)
                .finish(),
            Self::ParticipantJoined { .. } => formatter.write_str("ParticipantJoined"),
            Self::ParticipantLeft { .. } => formatter.write_str("ParticipantLeft"),
            Self::ParticipantRoleChanged { from, to, .. } => formatter
                .debug_struct("ParticipantRoleChanged")
                .field("from", from)
                .field("to", to)
                .finish(),
            Self::AiAttached {
                provider_ref,
                participant_id,
                agent_version,
                ..
            } => formatter
                .debug_struct("AiAttached")
                .field("participant_present", &participant_id.is_some())
                .field("provider_ref_present", &!provider_ref.is_empty())
                .field("provider_ref_bytes", &provider_ref.len())
                .field("agent_version_present", &agent_version.is_some())
                .finish(),
            Self::AiDetached { .. } => formatter.write_str("AiDetached"),
            Self::AiTerminated { outcome, .. } => formatter
                .debug_struct("AiTerminated")
                .field("outcome", outcome)
                .finish(),
            Self::AiTeardownFailed { reason, .. } => formatter
                .debug_struct("AiTeardownFailed")
                .field("reason", reason)
                .finish(),
            Self::ListenerAttached { .. } => formatter.write_str("ListenerAttached"),
            Self::ListenerDetached { .. } => formatter.write_str("ListenerDetached"),
            Self::MessageReceived { .. } => formatter.write_str("MessageReceived"),
            Self::DataMessageReceived { message, .. } => formatter
                .debug_struct("DataMessageReceived")
                .field("body_bytes", &message.bytes.len())
                .finish(),
            Self::MessageSent { .. } => formatter.write_str("MessageSent"),
            Self::MessageDelivered { .. } => formatter.write_str("MessageDelivered"),
            Self::MessageRead { .. } => formatter.write_str("MessageRead"),
            Self::DtmfReceived { digits, .. } => formatter
                .debug_struct("DtmfReceived")
                .field("digit_count", &digits.chars().count())
                .finish(),
            Self::TranscriptTurn {
                text,
                speaker,
                confidence,
                is_final,
                assigned_provider,
                ..
            } => formatter
                .debug_struct("TranscriptTurn")
                .field("speaker_present", &speaker.is_some())
                .field("text_bytes", &text.len())
                .field("confidence", confidence)
                .field("is_final", is_final)
                .field("assigned_provider_present", &assigned_provider.is_some())
                .finish(),
            Self::TranscriptSegment(segment) => formatter
                .debug_tuple("TranscriptSegment")
                .field(segment)
                .finish(),
            Self::TranscriptionStarted { .. } => formatter.write_str("TranscriptionStarted"),
            Self::TranscriptionLegEnded { reason, .. } => formatter
                .debug_struct("TranscriptionLegEnded")
                .field("reason", reason)
                .finish(),
            Self::TranscriptionEnded {
                reason, last_seq, ..
            } => formatter
                .debug_struct("TranscriptionEnded")
                .field("reason", reason)
                .field("last_seq", last_seq)
                .finish(),
            Self::RecordingStarted { .. } => formatter.write_str("RecordingStarted"),
            Self::RecordingStopped { .. } => formatter.write_str("RecordingStopped"),
            Self::RecordingComplete { sink, vcon_ref, .. } => formatter
                .debug_struct("RecordingComplete")
                .field("sink_present", &!sink.is_empty())
                .field("sink_bytes", &sink.len())
                .field("vcon_ref_present", &vcon_ref.is_some())
                .finish(),
            Self::RecordingFailed { reason, .. } => formatter
                .debug_struct("RecordingFailed")
                .field("reason", reason)
                .finish(),
            Self::TranscriptionFailed { reason, .. } => formatter
                .debug_struct("TranscriptionFailed")
                .field("reason", reason)
                .finish(),
            Self::VconReady { .. } => formatter.write_str("VconReady"),
            Self::RecordingVconLinked { connection_ids, .. } => formatter
                .debug_struct("RecordingVconLinked")
                .field("connections", &connection_ids.len())
                .finish(),
            Self::RecordingParticipantProvenance { .. } => {
                formatter.write_str("RecordingParticipantProvenance")
            }
            Self::VconRedacted { .. } => formatter.write_str("VconRedacted"),
            Self::VconFailed { reason, .. } => formatter
                .debug_struct("VconFailed")
                .field("reason", reason)
                .finish(),
            Self::IdentityAssuranceChanged { identity_id, .. } => formatter
                .debug_struct("IdentityAssuranceChanged")
                .field("identity_present", &identity_id.is_some())
                .finish(),
            Self::IdentityStepUpRequested { .. } => formatter.write_str("IdentityStepUpRequested"),
            Self::IdentityStepUpResponseReceived {
                method, credential, ..
            } => formatter
                .debug_struct("IdentityStepUpResponseReceived")
                .field("method_present", &!method.is_empty())
                .field("method_bytes", &method.len())
                .field("credential_present", &!credential.is_empty())
                .field("credential_bytes", &credential.len())
                .finish(),
            Self::RegistrationChanged { .. } => formatter.write_str("RegistrationChanged"),
            Self::RegistrationHeartbeat { .. } => formatter.write_str("RegistrationHeartbeat"),
            Self::CapacityReport {
                tenant_id,
                active_connections,
                active_bridges,
                admission_in_use,
                ..
            } => formatter
                .debug_struct("CapacityReport")
                .field("tenant_present", &tenant_id.is_some())
                .field("active_connections", active_connections)
                .field("active_bridges", active_bridges)
                .field("admission_in_use", admission_in_use)
                .finish(),
            Self::UsageRecord { kind, units, .. } => formatter
                .debug_struct("UsageRecord")
                .field("kind", kind)
                .field("units", units)
                .finish(),
            Self::Anomaly {
                kind,
                connection_id,
                detail,
                ..
            } => formatter
                .debug_struct("Anomaly")
                .field("kind", kind)
                .field("connection_present", &connection_id.is_some())
                .field("detail_present", &!detail.is_empty())
                .field("detail_bytes", &detail.len())
                .finish(),
            Self::MediaQuality { .. } => formatter.write_str("MediaQuality"),
            Self::BargeInDetected { .. } => formatter.write_str("BargeInDetected"),
            Self::ActiveSpeakerChanged {
                audio_level_dbov, ..
            } => formatter
                .debug_struct("ActiveSpeakerChanged")
                .field("audio_level_dbov", audio_level_dbov)
                .finish(),
            Self::AiSpeechStarted { .. } => formatter.write_str("AiSpeechStarted"),
            Self::AiSpeechStopped { .. } => formatter.write_str("AiSpeechStopped"),
            Self::AiTranscript { is_final, text, .. } => formatter
                .debug_struct("AiTranscript")
                .field("is_final", is_final)
                .field("text_present", &text.is_some())
                .field("text_bytes", &text.as_ref().map_or(0, String::len))
                .finish(),
            Self::AiToolIntent {
                tool_name,
                arguments,
                ..
            } => formatter
                .debug_struct("AiToolIntent")
                .field("tool_name_present", &tool_name.is_some())
                .field("arguments_present", &arguments.is_some())
                .field(
                    "arguments_bytes",
                    &arguments.as_ref().map_or(0, String::len),
                )
                .finish(),
            Self::AiToolCompleted {
                tool_name,
                outcome,
                duration_ms,
                ..
            } => formatter
                .debug_struct("AiToolCompleted")
                .field("tool_name_present", &tool_name.is_some())
                .field("outcome", outcome)
                .field("duration_ms", duration_ms)
                .finish(),
        }
    }
}

/// P9 — per-Session quality + accounting report carried on
/// `Event::SessionEnded`. Mirrors PRD §10.2.
#[derive(Clone, Default)]
pub struct SessionQualityReport {
    pub mos: Option<f32>,
    pub packet_loss_pct: f32,
    pub jitter_ms: f32,
    pub rtt_ms: Option<f32>,
    pub codec: Option<String>,
    pub bitrate_bps: Option<u32>,
    pub talk_pct: Option<f32>,
    pub silence_pct: Option<f32>,
    pub pdd_ms: Option<u32>,
    pub ring_time_ms: Option<u32>,
    pub setup_time_ms: Option<u32>,
    pub hangup_reason: Option<String>,
}

impl fmt::Debug for SessionQualityReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionQualityReport")
            .field("mos", &self.mos)
            .field("packet_loss_pct", &self.packet_loss_pct)
            .field("jitter_ms", &self.jitter_ms)
            .field("rtt_ms", &self.rtt_ms)
            .field("codec_present", &self.codec.is_some())
            .field("codec_bytes", &self.codec.as_ref().map_or(0, String::len))
            .field("bitrate_bps", &self.bitrate_bps)
            .field("talk_pct", &self.talk_pct)
            .field("silence_pct", &self.silence_pct)
            .field("pdd_ms", &self.pdd_ms)
            .field("ring_time_ms", &self.ring_time_ms)
            .field("setup_time_ms", &self.setup_time_ms)
            .field("hangup_reason_present", &self.hangup_reason.is_some())
            .field(
                "hangup_reason_bytes",
                &self.hangup_reason.as_ref().map_or(0, String::len),
            )
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnectionProgressKind {
    Trying,
    Ringing,
    EarlyMedia,
    Busy,
    NoAnswer,
    AnsweringMachine,
    HumanAnswered,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UsageKind {
    SessionSeconds,
    RecordingSeconds,
    TranscriptionSeconds,
    BridgedMinutes,
    MessagesSent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnomalyKind {
    QualityDrop,
    PossibleFraud,
    UnexpectedTeardown,
    AssuranceMismatch,
}

impl Event {
    /// Translate the rich in-process event to the primitive-payload wire form
    /// published through `infra-common::GlobalEventCoordinator`. The
    /// `RvoipCrossCrateEvent::Core` variant lives in infra-common per the
    /// CARVE_PLAN events.rs commitment. The match below intentionally has no
    /// wildcard: adding a core event is a compile-time request to review and
    /// declare its cross-crate export and redaction policy.
    pub fn to_cross_crate(&self) -> RvoipCrossCrateEvent {
        use Event::*;
        let inner = match self {
            ConversationOpened {
                conversation_id, ..
            } => RvoipCoreCrossCrateEvent::ConversationOpened {
                conversation_id: conversation_id.to_string(),
            },
            ConversationClosed {
                conversation_id, ..
            } => RvoipCoreCrossCrateEvent::ConversationClosed {
                conversation_id: conversation_id.to_string(),
            },
            SessionStarted {
                session_id,
                conversation_id,
                ..
            } => RvoipCoreCrossCrateEvent::SessionStarted {
                session_id: session_id.to_string(),
                conversation_id: conversation_id.to_string(),
            },
            SessionEnded { session_id, .. } => RvoipCoreCrossCrateEvent::SessionEnded {
                session_id: session_id.to_string(),
            },
            SessionGraceStarted { session_id, .. } => {
                RvoipCoreCrossCrateEvent::SessionGraceStarted {
                    session_id: session_id.to_string(),
                }
            }
            SessionGraceRejoined {
                session_id,
                connection_id,
                ..
            } => RvoipCoreCrossCrateEvent::SessionGraceRejoined {
                session_id: session_id.to_string(),
                connection_id: connection_id.to_string(),
            },
            SessionGraceExpired { session_id, .. } => {
                RvoipCoreCrossCrateEvent::SessionGraceExpired {
                    session_id: session_id.to_string(),
                }
            }
            SessionFailed {
                session_id, detail, ..
            } => RvoipCoreCrossCrateEvent::SessionFailed {
                session_id: session_id.to_string(),
                detail: detail.clone(),
            },
            ConnectionInbound { connection_id, .. } => {
                RvoipCoreCrossCrateEvent::ConnectionInbound {
                    connection_id: connection_id.to_string(),
                }
            }
            ConnectionOutbound { connection_id, .. } => {
                RvoipCoreCrossCrateEvent::ConnectionOutbound {
                    connection_id: connection_id.to_string(),
                }
            }
            ConnectionConnected { connection_id, .. } => {
                RvoipCoreCrossCrateEvent::ConnectionConnected {
                    connection_id: connection_id.to_string(),
                }
            }
            ConnectionAuthenticated { connection_id, .. } => {
                // Authentication context is tenant-sensitive. The global
                // cross-crate bus receives only the correctly typed lifecycle
                // marker; rich identity stays on the in-process event.
                RvoipCoreCrossCrateEvent::ConnectionAuthenticated {
                    connection_id: connection_id.to_string(),
                }
            }
            ConnectionPrincipalAuthenticated { connection_id, .. } => {
                RvoipCoreCrossCrateEvent::ConnectionPrincipalAuthenticated {
                    connection_id: connection_id.to_string(),
                }
            }
            ConnectionProgress {
                connection_id,
                kind,
                ..
            } => RvoipCoreCrossCrateEvent::ConnectionProgress {
                connection_id: connection_id.to_string(),
                kind: format!("{:?}", kind),
            },
            ConnectionEnded {
                connection_id,
                reason,
                ..
            } => RvoipCoreCrossCrateEvent::ConnectionEnded {
                connection_id: connection_id.to_string(),
                reason: format!("{:?}", reason),
            },
            ConnectionFailed {
                connection_id,
                detail,
                ..
            } => RvoipCoreCrossCrateEvent::ConnectionFailed {
                connection_id: connection_id.to_string(),
                detail: detail.clone(),
            },
            ConnectionsBridged {
                bridge_id, a, b, ..
            } => RvoipCoreCrossCrateEvent::ConnectionsBridged {
                bridge_id: bridge_id.to_string(),
                a: a.to_string(),
                b: b.to_string(),
            },
            ConnectionsUnbridged { bridge_id, .. } => {
                RvoipCoreCrossCrateEvent::ConnectionsUnbridged {
                    bridge_id: bridge_id.to_string(),
                }
            }
            PeerHandoffStarted {
                previous_bridge_id,
                retained,
                source,
                target,
                ..
            } => RvoipCoreCrossCrateEvent::PeerHandoffStarted {
                previous_bridge_id: previous_bridge_id.to_string(),
                retained: retained.to_string(),
                source: source.to_string(),
                target: target.to_string(),
            },
            PeerHandoffFailed {
                previous_bridge_id,
                target,
                reason,
                ..
            } => RvoipCoreCrossCrateEvent::PeerHandoffFailed {
                previous_bridge_id: previous_bridge_id.to_string(),
                target: target.to_string(),
                reason: reason.as_str().to_string(),
            },
            PeerHandoffCommitted {
                previous_bridge_id,
                bridge_id,
                retained,
                source,
                target,
                ..
            } => RvoipCoreCrossCrateEvent::PeerHandoffCommitted {
                previous_bridge_id: previous_bridge_id.to_string(),
                bridge_id: bridge_id.to_string(),
                retained: retained.to_string(),
                source: source.to_string(),
                target: target.to_string(),
            },
            ConnectionTransferred {
                connection_id,
                target,
                ..
            } => RvoipCoreCrossCrateEvent::ConnectionTransferred {
                connection_id: connection_id.to_string(),
                target: format!("{:?}", target),
            },
            ConnectionTransferStatus {
                connection_id,
                status,
                ..
            } => RvoipCoreCrossCrateEvent::ConnectionTransferStatus {
                connection_id: connection_id.to_string(),
                status: format!("{status:?}"),
            },
            ParticipantJoined {
                session_id,
                participant_id,
                ..
            } => RvoipCoreCrossCrateEvent::ParticipantJoined {
                session_id: session_id.to_string(),
                participant_id: participant_id.to_string(),
            },
            ParticipantLeft {
                session_id,
                participant_id,
                ..
            } => RvoipCoreCrossCrateEvent::ParticipantLeft {
                session_id: session_id.to_string(),
                participant_id: participant_id.to_string(),
            },
            ParticipantRoleChanged {
                conversation_id,
                session_id,
                participant_id,
                from,
                to,
                ..
            } => RvoipCoreCrossCrateEvent::ParticipantRoleChanged {
                conversation_id: conversation_id.to_string(),
                session_id: session_id.as_ref().map(ToString::to_string),
                participant_id: participant_id.to_string(),
                from: format!("{from:?}"),
                to: format!("{to:?}"),
            },
            AiAttached {
                connection_id,
                attachment_id,
                participant_id,
                provider_ref,
                agent_version,
                ..
            } => RvoipCoreCrossCrateEvent::AiAttached {
                connection_id: connection_id.to_string(),
                attachment_id: attachment_id.to_string(),
                participant_id: participant_id.as_ref().map(ToString::to_string),
                provider_ref: provider_ref.clone(),
                agent_version: agent_version.clone(),
            },
            AiDetached { attachment_id, .. } => RvoipCoreCrossCrateEvent::AiDetached {
                attachment_id: attachment_id.to_string(),
            },
            AiTerminated {
                attachment_id,
                outcome,
                ..
            } => RvoipCoreCrossCrateEvent::AiTerminated {
                attachment_id: attachment_id.to_string(),
                outcome: outcome.as_str().to_string(),
                failure: outcome
                    .failure()
                    .map(|failure| failure.as_str().to_string()),
            },
            AiTeardownFailed {
                attachment_id,
                reason,
                ..
            } => RvoipCoreCrossCrateEvent::AiTeardownFailed {
                attachment_id: attachment_id.to_string(),
                reason: reason.as_str().to_string(),
            },
            ListenerAttached { listener_id, .. } => RvoipCoreCrossCrateEvent::ListenerAttached {
                listener_id: listener_id.to_string(),
            },
            ListenerDetached { listener_id, .. } => RvoipCoreCrossCrateEvent::ListenerDetached {
                listener_id: listener_id.to_string(),
            },
            MessageReceived {
                message_id,
                conversation_id,
                ..
            } => RvoipCoreCrossCrateEvent::MessageReceived {
                message_id: message_id.to_string(),
                conversation_id: conversation_id.to_string(),
            },
            DataMessageReceived {
                connection_id,
                message,
                ..
            } => RvoipCoreCrossCrateEvent::DataMessageReceived {
                connection_id: connection_id.to_string(),
                body_size: message.bytes.len(),
                reliability: format!("{:?}", message.reliability),
            },
            MessageSent {
                message_id,
                conversation_id,
                ..
            } => RvoipCoreCrossCrateEvent::MessageSent {
                message_id: message_id.to_string(),
                conversation_id: conversation_id.to_string(),
            },
            MessageDelivered { message_id, .. } => RvoipCoreCrossCrateEvent::MessageDelivered {
                message_id: message_id.to_string(),
            },
            MessageRead { message_id, .. } => RvoipCoreCrossCrateEvent::MessageRead {
                message_id: message_id.to_string(),
            },
            DtmfReceived {
                connection_id,
                digits,
                ..
            } => RvoipCoreCrossCrateEvent::DtmfReceived {
                connection_id: connection_id.to_string(),
                digits: digits.clone(),
            },
            TranscriptTurn {
                stream_id,
                speaker,
                text,
                confidence,
                is_final,
                assigned_provider,
                ..
            } => RvoipCoreCrossCrateEvent::TranscriptTurn {
                stream_id: stream_id.to_string(),
                speaker: speaker.as_ref().map(|p| p.to_string()),
                text: text.clone(),
                confidence: *confidence,
                is_final: *is_final,
                assigned_provider: assigned_provider.clone(),
            },
            TranscriptSegment(segment) => RvoipCoreCrossCrateEvent::TranscriptSegment {
                transcription_id: segment.transcription_id.to_string(),
                seq: segment.seq,
                segment_id: segment.segment_id,
                revision: segment.revision,
                is_final: segment.is_final,
                participant_id: segment.participant_id.to_string(),
                role: segment.role.map(|role| role.as_str().to_string()),
                session_id: segment.session_id.as_ref().map(|id| id.to_string()),
                connection_id: segment.connection_id.to_string(),
                stream_id: segment.stream_id.to_string(),
                text: segment.text.clone(),
                confidence: segment.confidence,
                started_at: segment.started_at.to_rfc3339(),
                start_is_estimated: segment.start_is_estimated,
                duration_ms: segment
                    .duration
                    .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
                language: segment.language.clone(),
                provider: segment.provider.clone(),
                model: segment.model.clone(),
            },
            TranscriptionStarted {
                transcription_id, ..
            } => RvoipCoreCrossCrateEvent::TranscriptionStarted {
                transcription_id: transcription_id.to_string(),
            },
            TranscriptionLegEnded {
                transcription_id,
                participant_id,
                connection_id,
                reason,
                ..
            } => RvoipCoreCrossCrateEvent::TranscriptionLegEnded {
                transcription_id: transcription_id.to_string(),
                participant_id: participant_id.to_string(),
                connection_id: connection_id.to_string(),
                reason: reason.as_str().to_string(),
            },
            TranscriptionEnded {
                transcription_id,
                reason,
                last_seq,
                ..
            } => RvoipCoreCrossCrateEvent::TranscriptionEnded {
                transcription_id: transcription_id.to_string(),
                reason: reason.as_str().to_string(),
                last_seq: *last_seq,
            },
            RecordingStarted { recording_id, .. } => RvoipCoreCrossCrateEvent::RecordingStarted {
                recording_id: recording_id.to_string(),
            },
            RecordingStopped { recording_id, .. } => RvoipCoreCrossCrateEvent::RecordingStopped {
                recording_id: recording_id.to_string(),
            },
            RecordingComplete {
                recording_id,
                sink,
                vcon_ref,
                ..
            } => RvoipCoreCrossCrateEvent::RecordingComplete {
                recording_id: recording_id.to_string(),
                sink: sink.clone(),
                vcon_uuid: match vcon_ref {
                    Some(VconRef::Local { uuid }) => Some(uuid.to_string()),
                    _ => None,
                },
            },
            RecordingFailed {
                recording_id,
                reason,
                ..
            } => RvoipCoreCrossCrateEvent::RecordingFailed {
                recording_id: recording_id.to_string(),
                reason: reason.as_str().to_string(),
            },
            TranscriptionFailed {
                transcription_id,
                reason,
                ..
            } => RvoipCoreCrossCrateEvent::TranscriptionFailed {
                transcription_id: transcription_id.to_string(),
                reason: reason.as_str().to_string(),
            },
            VconFailed {
                session_id, reason, ..
            } => RvoipCoreCrossCrateEvent::VconFailed {
                session_id: session_id.to_string(),
                reason: reason.as_str().to_string(),
            },
            VconReady {
                session_id,
                handle,
                uuid,
                ..
            } => RvoipCoreCrossCrateEvent::VconReady {
                session_id: session_id.to_string(),
                handle_url: handle.url.clone(),
                content_hash: handle.content_hash.clone(),
                vcon_uuid: uuid.to_string(),
            },
            RecordingVconLinked {
                recording_id,
                session_id,
                connection_ids,
                handle,
                uuid,
                ..
            } => RvoipCoreCrossCrateEvent::RecordingVconLinked {
                recording_id: recording_id.to_string(),
                session_id: session_id.to_string(),
                connection_ids: connection_ids.iter().map(ToString::to_string).collect(),
                handle_url: handle.url.clone(),
                content_hash: handle.content_hash.clone(),
                vcon_uuid: uuid.to_string(),
            },
            RecordingParticipantProvenance {
                recording_id,
                session_id,
                handle,
                participant_id,
                connection_id,
                started_at,
                ended_at,
                ..
            } => RvoipCoreCrossCrateEvent::RecordingParticipantProvenance {
                recording_id: recording_id.to_string(),
                session_id: session_id.to_string(),
                handle_url: handle.url.clone(),
                content_hash: handle.content_hash.clone(),
                participant_id: participant_id.to_string(),
                connection_id: connection_id.to_string(),
                started_at: started_at.to_rfc3339(),
                ended_at: ended_at.map(|at| at.to_rfc3339()),
            },
            VconRedacted {
                session_id,
                old,
                new,
                ..
            } => RvoipCoreCrossCrateEvent::VconRedacted {
                session_id: session_id.to_string(),
                old_url: old.url.clone(),
                new_url: new.url.clone(),
            },
            IdentityAssuranceChanged {
                connection_id,
                identity_id,
                ..
            } => RvoipCoreCrossCrateEvent::IdentityAssuranceChanged {
                connection_id: connection_id.to_string(),
                identity_id: identity_id.as_ref().map(|i| i.to_string()),
            },
            RegistrationChanged { aor, .. } => {
                RvoipCoreCrossCrateEvent::RegistrationChanged { aor: aor.clone() }
            }
            RegistrationHeartbeat { aor, .. } => {
                RvoipCoreCrossCrateEvent::RegistrationHeartbeat { aor: aor.clone() }
            }
            CapacityReport {
                tenant_id,
                active_connections,
                active_bridges,
                admission_in_use,
                ..
            } => RvoipCoreCrossCrateEvent::CapacityReport {
                tenant_id: tenant_id.as_ref().map(|t| t.to_string()),
                active_connections: *active_connections,
                active_bridges: *active_bridges,
                admission_in_use: *admission_in_use,
            },
            UsageRecord {
                tenant_id,
                kind,
                units,
                ..
            } => RvoipCoreCrossCrateEvent::UsageRecord {
                tenant_id: tenant_id.to_string(),
                kind: format!("{:?}", kind),
                units: *units,
            },
            Anomaly {
                kind,
                connection_id,
                detail,
                ..
            } => RvoipCoreCrossCrateEvent::Anomaly {
                kind: format!("{:?}", kind),
                connection_id: connection_id.as_ref().map(|c| c.to_string()),
                detail: detail.clone(),
            },
            MediaQuality {
                connection_id,
                snapshot,
                ..
            } => RvoipCoreCrossCrateEvent::MediaQuality {
                connection_id: connection_id.to_string(),
                jitter_ms: snapshot.jitter_ms,
                packet_loss_pct: snapshot.packet_loss_pct,
                mos: snapshot.mos,
            },
            BargeInDetected {
                connection_id,
                ai_attachment_id,
                ..
            } => RvoipCoreCrossCrateEvent::BargeInDetected {
                connection_id: connection_id.to_string(),
                ai_attachment_id: ai_attachment_id.to_string(),
            },
            ActiveSpeakerChanged {
                session_id,
                connection_id,
                audio_level_dbov,
                ..
            } => RvoipCoreCrossCrateEvent::ActiveSpeakerChanged {
                session_id: session_id.to_string(),
                connection_id: connection_id.to_string(),
                audio_level_dbov: *audio_level_dbov,
            },
            // Content (transcript text, tool arguments) stays on the
            // in-process event; the process-wide bus gets attribution only.
            AiSpeechStarted {
                session_id,
                participant_id,
                connection_id,
                ..
            } => RvoipCoreCrossCrateEvent::AiSpeechStarted {
                session_id: session_id.to_string(),
                participant_id: participant_id.to_string(),
                connection_id: connection_id.to_string(),
            },
            AiSpeechStopped {
                session_id,
                participant_id,
                connection_id,
                ..
            } => RvoipCoreCrossCrateEvent::AiSpeechStopped {
                session_id: session_id.to_string(),
                participant_id: participant_id.to_string(),
                connection_id: connection_id.to_string(),
            },
            AiTranscript {
                session_id,
                participant_id,
                connection_id,
                is_final,
                ..
            } => RvoipCoreCrossCrateEvent::AiTranscript {
                session_id: session_id.to_string(),
                participant_id: participant_id.to_string(),
                connection_id: connection_id.to_string(),
                is_final: *is_final,
            },
            AiToolIntent {
                session_id,
                participant_id,
                connection_id,
                call_id,
                tool_name,
                ..
            } => RvoipCoreCrossCrateEvent::AiToolIntent {
                session_id: session_id.to_string(),
                participant_id: participant_id.to_string(),
                connection_id: connection_id.to_string(),
                call_id: call_id.clone(),
                tool_name: tool_name.clone(),
            },
            AiToolCompleted {
                session_id,
                participant_id,
                connection_id,
                call_id,
                tool_name,
                outcome,
                duration_ms,
                ..
            } => RvoipCoreCrossCrateEvent::AiToolCompleted {
                session_id: session_id.to_string(),
                participant_id: participant_id.to_string(),
                connection_id: connection_id.to_string(),
                call_id: call_id.clone(),
                tool_name: tool_name.clone(),
                outcome: outcome.as_str().to_string(),
                failure: outcome
                    .failure()
                    .map(|failure| failure.as_str().to_string()),
                duration_ms: *duration_ms,
            },
            IdentityStepUpRequested {
                connection_id,
                required,
                ..
            } => RvoipCoreCrossCrateEvent::IdentityStepUpRequested {
                connection_id: connection_id.to_string(),
                required: format!("{required:?}"),
            },
            IdentityStepUpResponseReceived {
                connection_id,
                method,
                credential: _,
                ..
            } => {
                // The credential is intentionally absent from both the wire
                // payload and its Debug representation.
                RvoipCoreCrossCrateEvent::IdentityStepUpResponseReceived {
                    connection_id: connection_id.to_string(),
                    method: method.clone(),
                }
            }
        };
        RvoipCrossCrateEvent::Core(inner)
    }
}

#[cfg(test)]
mod credential_diagnostic_tests {
    use super::*;

    #[test]
    fn handoff_projection_preserves_exact_bridge_and_peer_identity() {
        let previous = BridgeId::new();
        let replacement = BridgeId::new();
        let retained = ConnectionId::new();
        let source = ConnectionId::new();
        let target = ConnectionId::new();
        let event = Event::PeerHandoffCommitted {
            previous_bridge_id: previous.clone(),
            bridge_id: replacement.clone(),
            retained: retained.clone(),
            source: source.clone(),
            target: target.clone(),
            at: Utc::now(),
        };
        match projected_core(event) {
            RvoipCoreCrossCrateEvent::PeerHandoffCommitted {
                previous_bridge_id,
                bridge_id,
                retained: r,
                source: s,
                target: t,
            } => {
                assert_eq!(previous_bridge_id, previous.to_string());
                assert_eq!(bridge_id, replacement.to_string());
                assert_eq!(
                    (r, s, t),
                    (retained.to_string(), source.to_string(), target.to_string())
                );
            }
            other => panic!("handoff must retain its semantics: {other:?}"),
        }
    }

    #[test]
    fn failure_events_project_stable_reasons_without_content() {
        let recording_id = RecordingId::new();
        match projected_core(Event::RecordingFailed {
            recording_id: recording_id.clone(),
            reason: RecordingFailure::SinkCloseFailed,
            at: Utc::now(),
        }) {
            RvoipCoreCrossCrateEvent::RecordingFailed {
                recording_id: id,
                reason,
            } => {
                assert_eq!(id, recording_id.to_string());
                assert_eq!(reason, "sink_close_failed");
            }
            other => panic!("unexpected projection: {other:?}"),
        }
        let transcription_id = TranscriptionId::new();
        match projected_core(Event::TranscriptionFailed {
            transcription_id: transcription_id.clone(),
            reason: TranscriptionFailure::TeardownTimedOut,
            at: Utc::now(),
        }) {
            RvoipCoreCrossCrateEvent::TranscriptionFailed {
                transcription_id: id,
                reason,
            } => {
                assert_eq!(id, transcription_id.to_string());
                assert_eq!(reason, "teardown_timed_out");
            }
            other => panic!("unexpected projection: {other:?}"),
        }
        let session_id = SessionId::new();
        match projected_core(Event::VconFailed {
            session_id: session_id.clone(),
            reason: VconFailure::EncodeFailed,
            at: Utc::now(),
        }) {
            RvoipCoreCrossCrateEvent::VconFailed {
                session_id: id,
                reason,
            } => {
                assert_eq!(id, session_id.to_string());
                assert_eq!(reason, "encode_failed");
            }
            other => panic!("unexpected projection: {other:?}"),
        }
    }

    #[test]
    fn handoff_start_and_failure_project_exact_identity_and_reason() {
        let previous = BridgeId::new();
        let retained = ConnectionId::new();
        let source = ConnectionId::new();
        let target = ConnectionId::new();
        match projected_core(Event::PeerHandoffStarted {
            previous_bridge_id: previous.clone(),
            retained: retained.clone(),
            source: source.clone(),
            target: target.clone(),
            at: Utc::now(),
        }) {
            RvoipCoreCrossCrateEvent::PeerHandoffStarted {
                previous_bridge_id,
                retained: r,
                source: s,
                target: t,
            } => {
                assert_eq!(previous_bridge_id, previous.to_string());
                assert_eq!(
                    (r, s, t),
                    (retained.to_string(), source.to_string(), target.to_string())
                );
            }
            other => panic!("unexpected projection: {other:?}"),
        }
        match projected_core(Event::PeerHandoffFailed {
            previous_bridge_id: previous.clone(),
            target: target.clone(),
            reason: PeerHandoffFailure::Superseded,
            at: Utc::now(),
        }) {
            RvoipCoreCrossCrateEvent::PeerHandoffFailed {
                previous_bridge_id,
                target: t,
                reason,
            } => {
                assert_eq!(previous_bridge_id, previous.to_string());
                assert_eq!(t, target.to_string());
                assert_eq!(reason, "superseded");
            }
            other => panic!("unexpected projection: {other:?}"),
        }
    }

    fn projected_core(event: Event) -> RvoipCoreCrossCrateEvent {
        let RvoipCrossCrateEvent::Core(inner) = event.to_cross_crate() else {
            panic!("core event projected outside the core namespace");
        };
        inner
    }

    #[test]
    fn transcript_segments_project_their_fields_and_no_text_in_debug() {
        use crate::ids::{ConnectionId, ParticipantId, StreamId, TranscriptionId};
        use crate::transcript::{SpeakerRole, TranscriptSegment};
        let transcription_id = TranscriptionId::new();
        let segment = TranscriptSegment {
            transcription_id: transcription_id.clone(),
            seq: 7,
            segment_id: 3,
            revision: 2,
            is_final: true,
            participant_id: ParticipantId::new(),
            role: Some(SpeakerRole::Caller),
            session_id: None,
            connection_id: ConnectionId::new(),
            stream_id: StreamId::new(),
            text: "projected words".into(),
            started_at: Utc::now(),
            start_is_estimated: true,
            duration: Some(std::time::Duration::from_millis(1500)),
            confidence: 0.25,
            language: Some("it".into()),
            provider: None,
            model: None,
        };
        let debug = format!("{:?}", Event::TranscriptSegment(Box::new(segment.clone())));
        assert!(!debug.contains("projected"), "text in Debug: {debug}");
        match projected_core(Event::TranscriptSegment(Box::new(segment))) {
            RvoipCoreCrossCrateEvent::TranscriptSegment {
                transcription_id: id,
                seq,
                segment_id,
                revision,
                is_final,
                session_id,
                role,
                text,
                duration_ms,
                language,
                provider,
                model,
                ..
            } => {
                assert_eq!(id, transcription_id.to_string());
                assert_eq!((seq, segment_id, revision, is_final), (7, 3, 2, true));
                assert_eq!(role.as_deref(), Some("caller"), "the role's stable name");
                assert_eq!(session_id, None);
                assert_eq!(text, "projected words");
                assert_eq!(duration_ms, Some(1500));
                assert_eq!(language.as_deref(), Some("it"));
                assert_eq!(provider, None, "an absent provider stays absent");
                assert_eq!(model, None);
            }
            other => panic!("unexpected projection: {other:?}"),
        }
    }

    #[test]
    fn ai_terminated_projects_fixed_strings() {
        for (outcome, expected_outcome, expected_failure) in [
            (AiTerminalOutcome::Ended, "ended", None),
            (AiTerminalOutcome::Cancelled, "cancelled", None),
            (AiTerminalOutcome::TimedOut, "timed_out", None),
            (
                AiTerminalOutcome::Failed(AiTerminalFailure::Provider),
                "failed",
                Some("provider"),
            ),
            (
                AiTerminalOutcome::Failed(AiTerminalFailure::Media),
                "failed",
                Some("media"),
            ),
        ] {
            let aid = AiAttachmentId::new();
            let projected = projected_core(Event::AiTerminated {
                attachment_id: aid.clone(),
                outcome,
                at: Utc::now(),
            });
            assert_eq!(projected.event_type(), "rvoip_core.ai_terminated");
            match projected {
                RvoipCoreCrossCrateEvent::AiTerminated {
                    attachment_id,
                    outcome,
                    failure,
                } => {
                    assert_eq!(attachment_id, aid.to_string());
                    assert_eq!(outcome, expected_outcome);
                    assert_eq!(failure.as_deref(), expected_failure);
                }
                other => panic!("unexpected projection {other:?}"),
            }
        }
    }

    #[test]
    fn ai_attached_projects_participant_and_version_and_redacts_debug() {
        for bound in [true, false] {
            let participant_id = bound.then(ParticipantId::new);
            let agent_version = bound.then(|| "version-canary".to_string());
            let event = Event::AiAttached {
                connection_id: ConnectionId::new(),
                attachment_id: AiAttachmentId::new(),
                participant_id: participant_id.clone(),
                provider_ref: "agent-canary".into(),
                agent_version: agent_version.clone(),
                at: Utc::now(),
            };
            assert!(!format!("{event:?}").contains("canary"));
            match projected_core(event) {
                RvoipCoreCrossCrateEvent::AiAttached {
                    participant_id: projected,
                    provider_ref,
                    agent_version: version,
                    ..
                } => {
                    assert_eq!(projected, participant_id.map(|id| id.to_string()));
                    assert_eq!(provider_ref, "agent-canary");
                    assert_eq!(version, agent_version);
                }
                other => panic!("unexpected projection {other:?}"),
            }
        }
    }

    #[test]
    fn ai_activity_projects_attribution_without_content() {
        let session_id = SessionId::new();
        let participant_id = ParticipantId::new();
        let connection_id = ConnectionId::new();
        let transcript = projected_core(Event::AiTranscript {
            session_id: session_id.clone(),
            participant_id: participant_id.clone(),
            connection_id: connection_id.clone(),
            is_final: false,
            text: Some("text-canary".into()),
            at: Utc::now(),
        });
        assert_eq!(transcript.event_type(), "rvoip_core.ai_transcript");
        let encoded = serde_json::to_string(&transcript).unwrap();
        assert!(!encoded.contains("text-canary"));
        assert!(encoded.contains(&participant_id.to_string()));
        assert!(matches!(
            transcript,
            RvoipCoreCrossCrateEvent::AiTranscript {
                is_final: false,
                ..
            }
        ));

        let completed = Event::AiToolCompleted {
            session_id: session_id.clone(),
            participant_id: participant_id.clone(),
            connection_id: connection_id.clone(),
            call_id: Some("call-canary".into()),
            tool_name: Some("name-canary".into()),
            outcome: ToolOutcomeKind::Failed(ToolFailure::TooManyCalls),
            duration_ms: 7,
            at: Utc::now(),
        };
        assert!(!format!("{completed:?}").contains("canary"));
        let completed = projected_core(completed);
        assert_eq!(completed.event_type(), "rvoip_core.ai_tool_completed");
        assert!(matches!(
            completed,
            RvoipCoreCrossCrateEvent::AiToolCompleted {
                call_id: Some(id),
                outcome,
                failure: Some(failure),
                duration_ms: 7,
                ..
            } if id == "call-canary" && outcome == "failed" && failure == "too_many_calls"
        ));

        let intent = projected_core(Event::AiToolIntent {
            session_id,
            participant_id,
            connection_id,
            call_id: Some("call_1".into()),
            tool_name: Some("lookup_order".into()),
            arguments: Some("args-canary".into()),
            at: Utc::now(),
        });
        assert_eq!(intent.event_type(), "rvoip_core.ai_tool_intent");
        let encoded = serde_json::to_string(&intent).unwrap();
        assert!(!encoded.contains("args-canary"));
        assert!(encoded.contains("lookup_order"));
    }

    #[test]
    fn unsupported_aliases_have_dedicated_semantic_projections() {
        let connection_id = ConnectionId::new();
        let session_id = SessionId::new();
        let ai_attachment_id = AiAttachmentId::new();

        let barge = projected_core(Event::BargeInDetected {
            connection_id: connection_id.clone(),
            ai_attachment_id: ai_attachment_id.clone(),
            at: Utc::now(),
        });
        assert!(matches!(
            barge,
            RvoipCoreCrossCrateEvent::BargeInDetected { .. }
        ));

        let speaker = projected_core(Event::ActiveSpeakerChanged {
            session_id,
            connection_id: connection_id.clone(),
            audio_level_dbov: -17,
            at: Utc::now(),
        });
        assert!(matches!(
            speaker,
            RvoipCoreCrossCrateEvent::ActiveSpeakerChanged {
                audio_level_dbov: -17,
                ..
            }
        ));

        let requested = projected_core(Event::IdentityStepUpRequested {
            connection_id: connection_id.clone(),
            required: crate::capability::IdentityAssuranceRequirement::UserAuthorized,
            at: Utc::now(),
        });
        assert!(matches!(
            requested,
            RvoipCoreCrossCrateEvent::IdentityStepUpRequested { .. }
        ));

        const CREDENTIAL: &str = "step-up-secret-canary";
        let response = projected_core(Event::IdentityStepUpResponseReceived {
            connection_id,
            method: "bearer".into(),
            credential: CREDENTIAL.into(),
            at: Utc::now(),
        });
        assert!(matches!(
            &response,
            RvoipCoreCrossCrateEvent::IdentityStepUpResponseReceived { .. }
        ));
        assert!(!serde_json::to_string(&response)
            .expect("serialize redacted response")
            .contains(CREDENTIAL));
    }

    #[test]
    fn enclosing_step_up_event_redacts_credential_and_keeps_live_value() {
        const CANARY: &str = "core-event-credential-canary\r\nAuthorization: exposed";
        let event = Event::IdentityStepUpResponseReceived {
            connection_id: ConnectionId::new(),
            method: "bearer".into(),
            credential: CANARY.into(),
            at: Utc::now(),
        };
        let rendered = format!("{event:?}");
        assert!(!rendered.contains(CANARY), "credential leaked: {rendered}");
        match event {
            Event::IdentityStepUpResponseReceived { credential, .. } => {
                assert_eq!(credential, CANARY)
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn quality_report_debug_redacts_codec_and_hangup_text() {
        const CANARY: &str = "quality-report-canary\r\nAuthorization: exposed";
        let report = SessionQualityReport {
            codec: Some(CANARY.into()),
            hangup_reason: Some(CANARY.into()),
            ..SessionQualityReport::default()
        };
        let debug = format!("{report:?}");
        assert!(!debug.contains(CANARY));
        assert!(debug.contains("codec_present: true"));
        assert!(debug.contains("hangup_reason_present: true"));
    }
}
