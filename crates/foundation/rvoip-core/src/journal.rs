//! In-process Conversation journals: an ordered, per-Conversation log of
//! entries that a client can read from a cursor and follow live, and resume
//! from where it stopped after a reconnect.
//!
//! An entry is a per-Conversation sequence number, a kind and a payload.
//! Sequence numbers start at 1 and have no gaps. The cursor is the sequence
//! number of the last entry a reader has seen ([`JournalCursor::START`] when
//! it has seen none), so resuming is "give me everything after this".
//!
//! This is the in-process contract only; subscribe and resume messages on
//! the UCTP wire need wire types of their own.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::mpsc;

use crate::error::{Result, RvoipError};
use crate::ids::ConversationId;

/// Position in one Conversation's journal: the sequence number of the last
/// entry seen.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct JournalCursor(u64);

impl JournalCursor {
    /// Before the first entry.
    pub const START: Self = Self(0);

    /// The cursor just past the entry with `sequence`.
    pub const fn after(sequence: u64) -> Self {
        Self(sequence)
    }

    /// Sequence number of the last entry seen (0 at the start).
    pub const fn sequence(self) -> u64 {
        self.0
    }
}

/// One journal entry.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct JournalEntry {
    pub conversation_id: ConversationId,
    /// Position in the Conversation's journal, from 1, without gaps.
    pub sequence: u64,
    /// What happened, for example `"message"` or `"participant.joined"`.
    pub kind: String,
    pub payload: serde_json::Value,
    pub recorded_at: DateTime<Utc>,
}

impl JournalEntry {
    /// The cursor a reader holds after seeing this entry.
    pub fn cursor(&self) -> JournalCursor {
        JournalCursor(self.sequence)
    }
}

/// A live follower of one Conversation's journal.
///
/// Yields every entry after the cursor it was opened at, in order and
/// without gaps: first the retained history, then new entries as they are
/// appended. [`Self::next`] returns `None` when the subscription ends (the
/// journal dropped it, for example because the reader fell too far behind);
/// to resume, subscribe again from [`Self::cursor`].
pub struct JournalSubscription {
    conversation_id: ConversationId,
    backlog: VecDeque<JournalEntry>,
    live: mpsc::Receiver<JournalEntry>,
    cursor: JournalCursor,
}

impl JournalSubscription {
    /// Build a subscription for a journal implementation: `backlog` holds the
    /// retained entries after `cursor`, `live` the entries appended after the
    /// backlog was taken.
    pub fn new(
        conversation_id: ConversationId,
        cursor: JournalCursor,
        backlog: Vec<JournalEntry>,
        live: mpsc::Receiver<JournalEntry>,
    ) -> Self {
        Self {
            conversation_id,
            backlog: backlog.into(),
            live,
            cursor,
        }
    }

    /// The Conversation this subscription follows.
    pub fn conversation_id(&self) -> &ConversationId {
        &self.conversation_id
    }

    /// The cursor after the last entry this subscription delivered.
    pub fn cursor(&self) -> JournalCursor {
        self.cursor
    }

    /// The next entry, or `None` once the subscription has ended.
    pub async fn next(&mut self) -> Option<JournalEntry> {
        loop {
            let entry = match self.backlog.pop_front() {
                Some(entry) => entry,
                None => self.live.recv().await?,
            };
            // Never deliver an entry twice, whatever an implementation hands
            // over at the backlog/live seam.
            if entry.sequence <= self.cursor.0 {
                continue;
            }
            self.cursor = entry.cursor();
            return Some(entry);
        }
    }
}

impl fmt::Debug for JournalSubscription {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JournalSubscription")
            .field("conversation_id", &self.conversation_id)
            .field("cursor", &self.cursor)
            .field("backlog", &self.backlog.len())
            .finish()
    }
}

/// An ordered, per-Conversation journal.
#[async_trait]
pub trait ConversationJournal: Send + Sync {
    /// Append an entry and return it with its assigned sequence number.
    async fn append(
        &self,
        conversation_id: &ConversationId,
        kind: String,
        payload: serde_json::Value,
    ) -> Result<JournalEntry>;

    /// Up to `limit` entries after `after`, in order.
    ///
    /// Fails when `after` is older than the retained history, so a reader
    /// never silently skips entries; it should start again from a snapshot.
    async fn read(
        &self,
        conversation_id: &ConversationId,
        after: JournalCursor,
        limit: usize,
    ) -> Result<Vec<JournalEntry>>;

    /// Follow the journal from `after`: retained history first, then live
    /// entries. Fails like [`Self::read`] when `after` is no longer retained.
    async fn subscribe(
        &self,
        conversation_id: &ConversationId,
        after: JournalCursor,
    ) -> Result<JournalSubscription>;

    /// The cursor after the latest entry ([`JournalCursor::START`] for an
    /// empty or unknown journal).
    async fn head(&self, conversation_id: &ConversationId) -> Result<JournalCursor>;
}

/// Live entries buffered per subscriber before it is dropped as too slow.
pub const DEFAULT_JOURNAL_SUBSCRIBER_CAPACITY: usize = 256;

/// Entries retained per Conversation by default.
pub const DEFAULT_JOURNAL_RETENTION: usize = 10_000;

/// Conversation logs a [`MemoryConversationJournal`] holds by default.
pub const DEFAULT_JOURNAL_MAX_CONVERSATIONS: usize = 10_000;

#[derive(Default)]
struct ConversationLog {
    entries: VecDeque<JournalEntry>,
    next_sequence: u64,
    subscribers: Vec<mpsc::Sender<JournalEntry>>,
}

impl ConversationLog {
    fn oldest_retained(&self) -> u64 {
        self.entries
            .front()
            .map_or(self.next_sequence.max(1), |entry| entry.sequence)
    }

    fn check_retained(&self, after: JournalCursor) -> Result<()> {
        if after.0 > self.next_sequence.saturating_sub(1) {
            return Err(RvoipError::InvalidState(
                "journal cursor is ahead of the journal",
            ));
        }
        if after.0 + 1 < self.oldest_retained() {
            return Err(RvoipError::InvalidState(
                "journal cursor is older than the retained history",
            ));
        }
        Ok(())
    }
}

/// In-process [`ConversationJournal`]: bounded history per Conversation,
/// bounded per-subscriber buffers and a bounded number of Conversation logs.
///
/// - Retention is per Conversation: the newest `retention` entries of each
///   log are kept.
/// - A subscriber that falls more than `subscriber_capacity` entries behind
///   is dropped and resumes from its cursor.
/// - At most `max_conversations` logs exist at once (see
///   [`Self::with_max_conversations`]). Appending to, or subscribing to, a
///   Conversation without a log creates one; when the limit is reached, logs
///   with no entries and no live subscriber are pruned first, and if none
///   can be, the call fails.
/// - Nothing removes a log with entries except [`Self::forget`]: call it
///   when a Conversation is released. Sequence numbers restart at 1 for a
///   Conversation journaled again after `forget`.
pub struct MemoryConversationJournal {
    logs: Mutex<HashMap<ConversationId, ConversationLog>>,
    retention: usize,
    subscriber_capacity: usize,
    max_conversations: usize,
}

impl Default for MemoryConversationJournal {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryConversationJournal {
    pub fn new() -> Self {
        Self::with_limits(
            DEFAULT_JOURNAL_RETENTION,
            DEFAULT_JOURNAL_SUBSCRIBER_CAPACITY,
        )
    }

    /// A journal that keeps the newest `retention` entries per Conversation
    /// and buffers `subscriber_capacity` live entries per subscriber (both at
    /// least 1).
    pub fn with_limits(retention: usize, subscriber_capacity: usize) -> Self {
        Self {
            logs: Mutex::new(HashMap::new()),
            retention: retention.max(1),
            subscriber_capacity: subscriber_capacity.max(1),
            max_conversations: DEFAULT_JOURNAL_MAX_CONVERSATIONS,
        }
    }

    /// Hold at most `max_conversations` Conversation logs (at least 1).
    pub fn with_max_conversations(mut self, max_conversations: usize) -> Self {
        self.max_conversations = max_conversations.max(1);
        self
    }

    /// Drop a Conversation's journal and end its subscriptions. A later
    /// append for the same Conversation starts again at sequence 1.
    pub fn forget(&self, conversation_id: &ConversationId) {
        self.logs().remove(conversation_id);
    }

    /// The Conversation's log, created if absent and the limit allows.
    fn log_mut<'a>(
        &self,
        logs: &'a mut HashMap<ConversationId, ConversationLog>,
        conversation_id: &ConversationId,
    ) -> Result<&'a mut ConversationLog> {
        if !logs.contains_key(conversation_id) && logs.len() >= self.max_conversations {
            logs.retain(|_, log| {
                !log.entries.is_empty()
                    || log
                        .subscribers
                        .iter()
                        .any(|subscriber| !subscriber.is_closed())
            });
            if logs.len() >= self.max_conversations {
                return Err(RvoipError::InvalidState(
                    "journal conversation limit reached",
                ));
            }
        }
        Ok(logs
            .entry(conversation_id.clone())
            .or_insert_with(|| ConversationLog {
                next_sequence: 1,
                ..ConversationLog::default()
            }))
    }

    fn logs(&self) -> std::sync::MutexGuard<'_, HashMap<ConversationId, ConversationLog>> {
        self.logs.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl fmt::Debug for MemoryConversationJournal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MemoryConversationJournal")
            .field("conversations", &self.logs().len())
            .field("retention", &self.retention)
            .field("subscriber_capacity", &self.subscriber_capacity)
            .field("max_conversations", &self.max_conversations)
            .finish()
    }
}

#[async_trait]
impl ConversationJournal for MemoryConversationJournal {
    async fn append(
        &self,
        conversation_id: &ConversationId,
        kind: String,
        payload: serde_json::Value,
    ) -> Result<JournalEntry> {
        let mut logs = self.logs();
        let log = self.log_mut(&mut logs, conversation_id)?;
        let entry = JournalEntry {
            conversation_id: conversation_id.clone(),
            sequence: log.next_sequence,
            kind,
            payload,
            recorded_at: Utc::now(),
        };
        log.next_sequence += 1;
        log.entries.push_back(entry.clone());
        while log.entries.len() > self.retention {
            log.entries.pop_front();
        }
        // Delivered under the lock, so subscribers see append order. A full
        // or closed subscriber is dropped; it resumes from its cursor.
        log.subscribers
            .retain(|subscriber| subscriber.try_send(entry.clone()).is_ok());
        Ok(entry)
    }

    async fn read(
        &self,
        conversation_id: &ConversationId,
        after: JournalCursor,
        limit: usize,
    ) -> Result<Vec<JournalEntry>> {
        let logs = self.logs();
        let Some(log) = logs.get(conversation_id) else {
            return if after == JournalCursor::START {
                Ok(Vec::new())
            } else {
                Err(RvoipError::InvalidState(
                    "journal cursor is ahead of the journal",
                ))
            };
        };
        log.check_retained(after)?;
        Ok(log
            .entries
            .iter()
            .filter(|entry| entry.sequence > after.0)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn subscribe(
        &self,
        conversation_id: &ConversationId,
        after: JournalCursor,
    ) -> Result<JournalSubscription> {
        let mut logs = self.logs();
        if after != JournalCursor::START && !logs.contains_key(conversation_id) {
            return Err(RvoipError::InvalidState(
                "journal cursor is ahead of the journal",
            ));
        }
        let log = self.log_mut(&mut logs, conversation_id)?;
        log.check_retained(after)?;
        // History and registration under one lock: no entry can fall between
        // the backlog and the live channel.
        let backlog = log
            .entries
            .iter()
            .filter(|entry| entry.sequence > after.0)
            .cloned()
            .collect();
        let (sender, live) = mpsc::channel(self.subscriber_capacity);
        log.subscribers.retain(|subscriber| !subscriber.is_closed());
        log.subscribers.push(sender);
        Ok(JournalSubscription::new(
            conversation_id.clone(),
            after,
            backlog,
            live,
        ))
    }

    async fn head(&self, conversation_id: &ConversationId) -> Result<JournalCursor> {
        Ok(self
            .logs()
            .get(conversation_id)
            .map_or(JournalCursor::START, |log| {
                JournalCursor(log.next_sequence.saturating_sub(1))
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn append(journal: &MemoryConversationJournal, id: &ConversationId, n: u64) {
        for i in 0..n {
            journal
                .append(id, "test".into(), json!({ "i": i }))
                .await
                .expect("append");
        }
    }

    #[tokio::test]
    async fn sequences_start_at_one_per_conversation_and_reads_page_from_a_cursor() {
        let journal = MemoryConversationJournal::new();
        let a = ConversationId::new();
        let b = ConversationId::new();
        append(&journal, &a, 3).await;
        let first_b = journal.append(&b, "x".into(), json!(null)).await.unwrap();
        assert_eq!(first_b.sequence, 1, "sequences are per Conversation");
        assert_eq!(journal.head(&a).await.unwrap(), JournalCursor::after(3));

        let page = journal.read(&a, JournalCursor::START, 2).await.unwrap();
        assert_eq!(page.iter().map(|e| e.sequence).collect::<Vec<_>>(), [1, 2]);
        let rest = journal.read(&a, page[1].cursor(), 10).await.unwrap();
        assert_eq!(rest.iter().map(|e| e.sequence).collect::<Vec<_>>(), [3]);
        assert!(journal
            .read(&a, JournalCursor::after(3), 10)
            .await
            .unwrap()
            .is_empty());
        assert!(journal.read(&a, JournalCursor::after(4), 10).await.is_err());
        assert!(journal
            .read(&ConversationId::new(), JournalCursor::START, 10)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn a_subscription_replays_history_then_follows_live_without_gaps() {
        let journal = MemoryConversationJournal::new();
        let id = ConversationId::new();
        append(&journal, &id, 3).await;
        let mut subscription = journal
            .subscribe(&id, JournalCursor::after(1))
            .await
            .unwrap();
        append(&journal, &id, 2).await;
        let mut seen = Vec::new();
        for _ in 0..4 {
            seen.push(subscription.next().await.expect("entry").sequence);
        }
        assert_eq!(seen, [2, 3, 4, 5]);
        assert_eq!(subscription.cursor(), JournalCursor::after(5));
    }

    #[tokio::test]
    async fn a_slow_subscriber_is_dropped_and_resumes_from_its_cursor() {
        let journal = MemoryConversationJournal::with_limits(100, 2);
        let id = ConversationId::new();
        let mut subscription = journal.subscribe(&id, JournalCursor::START).await.unwrap();
        append(&journal, &id, 5).await;
        let mut seen = Vec::new();
        while let Some(entry) = subscription.next().await {
            seen.push(entry.sequence);
        }
        assert_eq!(seen, [1, 2], "the buffer held two, then it was dropped");

        let mut resumed = journal.subscribe(&id, subscription.cursor()).await.unwrap();
        for expected in 3..=5 {
            assert_eq!(resumed.next().await.unwrap().sequence, expected);
        }
    }

    #[tokio::test]
    async fn a_cursor_older_than_retention_is_refused_rather_than_skipping() {
        let journal = MemoryConversationJournal::with_limits(3, 8);
        let id = ConversationId::new();
        append(&journal, &id, 5).await;
        assert!(journal.read(&id, JournalCursor::START, 10).await.is_err());
        assert!(journal
            .subscribe(&id, JournalCursor::after(1))
            .await
            .is_err());
        let retained = journal
            .read(&id, JournalCursor::after(2), 10)
            .await
            .unwrap();
        assert_eq!(
            retained.iter().map(|e| e.sequence).collect::<Vec<_>>(),
            [3, 4, 5]
        );
    }

    #[tokio::test]
    async fn the_number_of_logs_is_bounded() {
        let journal = MemoryConversationJournal::new().with_max_conversations(2);
        let (a, b, c) = (
            ConversationId::new(),
            ConversationId::new(),
            ConversationId::new(),
        );
        journal.append(&a, "k".into(), json!(1)).await.unwrap();
        // A subscription to an unknown id holds a log while it lives.
        let idle = journal.subscribe(&b, JournalCursor::START).await.unwrap();
        assert!(journal.append(&c, "k".into(), json!(1)).await.is_err());
        assert!(journal.subscribe(&c, JournalCursor::START).await.is_err());
        // Once that subscriber goes away its empty log is pruned for room.
        drop(idle);
        journal.append(&c, "k".into(), json!(1)).await.unwrap();
        // Appending to an existing log never hits the limit.
        journal.append(&a, "k".into(), json!(2)).await.unwrap();
        // Sequence numbers restart after forget.
        journal.forget(&a);
        let entry = journal.append(&a, "k".into(), json!(3)).await.unwrap();
        assert_eq!(entry.sequence, 1);
    }

    #[tokio::test]
    async fn forgetting_a_journal_ends_its_subscriptions() {
        let journal = MemoryConversationJournal::new();
        let id = ConversationId::new();
        let mut subscription = journal.subscribe(&id, JournalCursor::START).await.unwrap();
        journal.forget(&id);
        assert!(subscription.next().await.is_none());
        assert_eq!(journal.head(&id).await.unwrap(), JournalCursor::START);
    }
}
