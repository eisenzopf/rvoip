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
    pub end_reason: Option<EndReason>,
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
            .finish()
    }
}

/// How one Connection ended during
/// [`Orchestrator::end_session_bounded`](crate::orchestrator::Orchestrator::end_session_bounded).
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ConnectionShutdownOutcome {
    /// The adapter accepted the end request within the time bound, or the
    /// Connection had already gone away.
    Ended,
    /// The adapter did not answer within the per-Connection time bound. The
    /// end request was abandoned; the Session was finalized anyway.
    TimedOut,
    /// The adapter refused the end request.
    Failed {
        /// The adapter's error, rendered for logs.
        error: String,
    },
}

/// The outcome of
/// [`Orchestrator::end_session_bounded`](crate::orchestrator::Orchestrator::end_session_bounded).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SessionShutdownReport {
    /// The Session that was shut down.
    pub session_id: SessionId,
    /// One entry per Connection that was a member when shutdown began, in
    /// no particular order.
    pub connections: Vec<(ConnectionId, ConnectionShutdownOutcome)>,
    /// `true` when this call finalized the Session (emitted `SessionEnded`).
    /// `false` when the Session had already ended, or a concurrent
    /// `end_session` finalized it while the Connections were ending.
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
