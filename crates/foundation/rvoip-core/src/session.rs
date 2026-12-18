use crate::adapter::EndReason;
use crate::capability::CapabilityIntersection;
use crate::ids::{ConnectionId, ConversationId, ParticipantId, SessionId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SessionState {
    Initiating,
    Active,
    Ending,
    Ended,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SessionMedium {
    Voice,
    Video,
    VoiceVideo,
    ScreenShare,
    TextChat,
    Mixed,
}

#[derive(Clone)]
pub struct ConnectionRef {
    pub id: ConnectionId,
    pub participant_id: ParticipantId,
}

impl fmt::Debug for ConnectionRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ConnectionRef")
    }
}

#[derive(Clone)]
pub struct Session {
    pub id: SessionId,
    pub conversation_id: ConversationId,
    pub state: SessionState,
    pub medium: SessionMedium,
    pub participants: HashSet<ParticipantId>,
    pub connections: HashMap<ConnectionId, ConnectionRef>,
    pub negotiated_capabilities: CapabilityIntersection,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    /// Why the Session ended. Set as soon as an explicit end begins, so it is
    /// already present while the Session is [`SessionState::Ending`].
    pub end_reason: Option<EndReason>,
    /// The Connections that ending this Session hung up: those still up when
    /// [`Orchestrator::end_session`](crate::orchestrator::Orchestrator::end_session)
    /// (or a bounded end, a forced Conversation close or a drain) began.
    ///
    /// A Connection that had already left, hung up by the far end or by
    /// `end_connection`, is never listed. The list is filled before the first
    /// Connection is asked to end and then kept, so whoever handles a
    /// `ConnectionEnded` event, however late, can tell which side ended the
    /// call. Empty when the Session ended because its last Connection left,
    /// or through
    /// [`Orchestrator::end_session_keep_connections`](crate::orchestrator::Orchestrator::end_session_keep_connections).
    pub hung_up: HashSet<ConnectionId>,
}

impl fmt::Debug for Session {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Session")
            .field("state", &self.state)
            .field("medium", &self.medium)
            .field("participant_count", &self.participants.len())
            .field("connection_count", &self.connections.len())
            .field("started_at", &self.started_at)
            .field("ended_at", &self.ended_at)
            .field("end_reason_present", &self.end_reason.is_some())
            .field("hung_up_count", &self.hung_up.len())
            .finish()
    }
}

/// How one Connection ended while its Session was being ended; see
/// [`Orchestrator::end_session`](crate::orchestrator::Orchestrator::end_session).
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ConnectionShutdownOutcome {
    /// The adapter accepted the end request within the time bound, or the
    /// Connection had already gone away.
    Ended,
    /// The adapter did not confirm within the per-Connection time bound, or
    /// an earlier `end_connection` for it was given up on. The Session was
    /// finalized anyway. The request may still have reached the far end (a
    /// SIP peer that never answers the BYE, for example); `ConnectionEnded`
    /// follows when the adapter gives the Connection up.
    TimedOut,
    /// The adapter refused the end request.
    Failed {
        /// The adapter's error, rendered for logs.
        error: String,
    },
}

/// The outcome of
/// [`Orchestrator::end_session`](crate::orchestrator::Orchestrator::end_session)
/// and
/// [`Orchestrator::end_session_bounded`](crate::orchestrator::Orchestrator::end_session_bounded).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SessionShutdownReport {
    /// The Session that was shut down.
    pub session_id: SessionId,
    /// One entry per Connection that was a member when the end began, in no
    /// particular order. Empty when the Session had already ended or another
    /// caller was already ending it.
    pub connections: Vec<(ConnectionId, ConnectionShutdownOutcome)>,
    /// `true` when this call finalized the Session (emitted `SessionEnded`).
    /// `false` when the Session had already ended, or another caller
    /// finalized it. Either way the Session has ended.
    pub finalized: bool,
}

impl SessionShutdownReport {
    /// Connections that did not answer within the time bound.
    pub fn timed_out(&self) -> impl Iterator<Item = &ConnectionId> {
        self.connections
            .iter()
            .filter(|(_, outcome)| *outcome == ConnectionShutdownOutcome::TimedOut)
            .map(|(id, _)| id)
    }

    /// `true` when every Connection ended within the time bound.
    pub fn all_connections_ended(&self) -> bool {
        self.connections
            .iter()
            .all(|(_, outcome)| *outcome == ConnectionShutdownOutcome::Ended)
    }
}

/// The outcome of
/// [`Orchestrator::drain_sessions`](crate::orchestrator::Orchestrator::drain_sessions).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SessionDrainReport {
    /// One bounded-shutdown report per Session the drain ended.
    pub sessions: Vec<SessionShutdownReport>,
    /// Sessions whose bounded shutdown did not finish inside the budget (or
    /// that another shutdown was already ending). They were finalized
    /// directly, without waiting for their Connections.
    pub sessions_forced: Vec<SessionId>,
    /// Recordings the drain stopped.
    pub recordings_stopped: usize,
    /// Recordings still held when the budget ran out.
    pub recordings_remaining: usize,
    /// AI-attachment and transcription teardowns still running at the end.
    pub ai_teardowns_remaining: usize,
    /// Tenants that still hold any quota slot after the drain, with their
    /// usage. Empty when every slot returned.
    pub tenants_in_use: Vec<(crate::ids::TenantId, crate::config::TenantQuotaUsage)>,
}

impl SessionDrainReport {
    /// `true` when every Session ended in bounds, every recording and AI
    /// teardown finished, and no tenant holds a quota slot.
    ///
    /// It does not look at individual Connections: a Session whose bounded
    /// shutdown returned in time counts as ended in bounds even if some of
    /// its Connections timed out or failed. Check
    /// [`SessionShutdownReport::timed_out`] on each of
    /// [`Self::sessions`] for those.
    pub fn completed(&self) -> bool {
        self.sessions_forced.is_empty()
            && self.recordings_remaining == 0
            && self.ai_teardowns_remaining == 0
            && self.tenants_in_use.is_empty()
    }
}
