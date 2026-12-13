//! Revisioned Conversation storage with compare-and-swap, and the record
//! start-up recovery reads.
//!
//! [`Conversation`] cannot take new fields in 0.5.x, so revisions live in
//! [`ConversationRecord`] beside it. A writer reads a record, changes it, and
//! writes it back with [`VersionedConversationStore::compare_and_swap`]
//! naming the revision it read; a concurrent writer's change makes the swap
//! report a [`CasOutcome::Conflict`] instead of being overwritten.
//!
//! [`Orchestrator::recover_conversations`](crate::Orchestrator::recover_conversations)
//! restores the stored Conversations after a restart and marks the Sessions
//! a record lists as live as failed. Media is never revived.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::conversation::Conversation;
use crate::error::Result;
use crate::ids::{ConversationId, SessionId};
use crate::session::SessionMedium;

/// A Session that was live when its Conversation's record was written.
///
/// Recovery cannot revive its media, so it restores the Session as failed.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct RecordedSession {
    pub id: SessionId,
    pub medium: SessionMedium,
    pub started_at: DateTime<Utc>,
}

impl RecordedSession {
    pub fn new(id: SessionId, medium: SessionMedium, started_at: DateTime<Utc>) -> Self {
        Self {
            id,
            medium,
            started_at,
        }
    }
}

/// One stored Conversation and its revision.
///
/// Revisions start at 1 for the first write and grow by one per successful
/// swap. When passed to [`VersionedConversationStore::compare_and_swap`],
/// `revision` is the revision the caller last read (0 when it expects no
/// record).
#[derive(Clone)]
#[non_exhaustive]
pub struct ConversationRecord {
    pub conversation: Conversation,
    pub revision: u64,
    /// Sessions that were live (not ended or failed) at this revision.
    pub live_sessions: Vec<RecordedSession>,
}

impl ConversationRecord {
    pub fn new(conversation: Conversation, revision: u64) -> Self {
        Self {
            conversation,
            revision,
            live_sessions: Vec::new(),
        }
    }

    /// Set [`Self::live_sessions`].
    pub fn with_live_sessions(mut self, live_sessions: Vec<RecordedSession>) -> Self {
        self.live_sessions = live_sessions;
        self
    }
}

impl fmt::Debug for ConversationRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConversationRecord")
            .field("conversation", &self.conversation)
            .field("revision", &self.revision)
            .field("live_session_count", &self.live_sessions.len())
            .finish()
    }
}

/// Result of a compare-and-swap or compare-and-delete.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CasOutcome {
    /// The write applied. For a swap, `revision` is the new stored revision;
    /// for a delete, the revision that was removed.
    Applied { revision: u64 },
    /// The stored revision was not the expected one; nothing changed.
    /// `current` is the stored revision, `None` when there is no record.
    Conflict { current: Option<u64> },
}

/// Conversation storage with revisions and atomic compare-and-swap.
#[async_trait]
pub trait VersionedConversationStore: Send + Sync {
    /// The stored record, if any.
    async fn load(&self, id: &ConversationId) -> Result<Option<ConversationRecord>>;

    /// Store `record` if the stored revision equals `record.revision` (0
    /// meaning "no record yet"). On success the stored revision becomes
    /// `record.revision + 1`.
    async fn compare_and_swap(&self, record: ConversationRecord) -> Result<CasOutcome>;

    /// Delete the record if its stored revision equals `expected_revision`.
    async fn compare_and_delete(
        &self,
        id: &ConversationId,
        expected_revision: u64,
    ) -> Result<CasOutcome>;

    /// Every stored record, for start-up recovery.
    async fn list_records(&self) -> Result<Vec<ConversationRecord>>;
}

/// In-process [`VersionedConversationStore`]. Survives nothing but is the
/// reference for the compare-and-swap rules and useful in tests.
#[derive(Default)]
pub struct MemoryVersionedConversationStore {
    records: Mutex<HashMap<ConversationId, ConversationRecord>>,
}

impl MemoryVersionedConversationStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn records(&self) -> std::sync::MutexGuard<'_, HashMap<ConversationId, ConversationRecord>> {
        self.records.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl fmt::Debug for MemoryVersionedConversationStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MemoryVersionedConversationStore")
            .field("records", &self.records().len())
            .finish()
    }
}

#[async_trait]
impl VersionedConversationStore for MemoryVersionedConversationStore {
    async fn load(&self, id: &ConversationId) -> Result<Option<ConversationRecord>> {
        Ok(self.records().get(id).cloned())
    }

    async fn compare_and_swap(&self, mut record: ConversationRecord) -> Result<CasOutcome> {
        let mut records = self.records();
        let current = records
            .get(&record.conversation.id)
            .map(|stored| stored.revision);
        if current.unwrap_or(0) != record.revision {
            return Ok(CasOutcome::Conflict { current });
        }
        record.revision += 1;
        let revision = record.revision;
        records.insert(record.conversation.id.clone(), record);
        Ok(CasOutcome::Applied { revision })
    }

    async fn compare_and_delete(
        &self,
        id: &ConversationId,
        expected_revision: u64,
    ) -> Result<CasOutcome> {
        let mut records = self.records();
        let current = records.get(id).map(|stored| stored.revision);
        if current != Some(expected_revision) {
            return Ok(CasOutcome::Conflict { current });
        }
        records.remove(id);
        Ok(CasOutcome::Applied {
            revision: expected_revision,
        })
    }

    async fn list_records(&self) -> Result<Vec<ConversationRecord>> {
        Ok(self.records().values().cloned().collect())
    }
}

/// What [`Orchestrator::recover_conversations`](crate::Orchestrator::recover_conversations)
/// did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct ConversationRecovery {
    /// Conversations restored from the store.
    pub restored: Vec<ConversationId>,
    /// Stored Conversations left alone because this Orchestrator already
    /// holds a Conversation with that id.
    pub skipped: Vec<ConversationId>,
    /// Sessions the store listed as live, restored in the `Failed` state.
    pub failed_sessions: Vec<SessionId>,
}

/// Detail recorded on Sessions recovery marks failed.
pub const RECOVERED_SESSION_FAILURE_DETAIL: &str = "process restarted; media was not revived";
