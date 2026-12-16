//! P4 — message persistence and pagination for Conversation history.
//!
//! `MessageStore` is the trait consumers plug their durable store
//! against (Postgres, Redis, etc.). The in-memory `MemoryMessageStore`
//! is the v1 default for dev/tests.

use crate::error::{Result, RvoipError};
use crate::ids::{ConversationId, MessageId, ParticipantId};
use crate::message::{ContentType, Message};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::Arc;

/// Filter shape for `list_messages`. All fields optional; absent
/// means "don't constrain".
#[derive(Clone, Debug, Default)]
pub struct MessageFilter {
    pub from_participant: Option<ParticipantId>,
    pub content_types: Option<Vec<ContentType>>,
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
    pub page_size: Option<usize>,
}

/// Cursor into the sequence produced after applying [`MessageFilter`].
///
/// A cursor must be reused with the same Conversation and materially identical
/// filter. The memory store preserves insertion order and never removes
/// messages from a Conversation that the Orchestrator still holds. Matching messages appended after a page was read may therefore
/// appear on a later page. The public `offset` field is retained for wire and
/// source compatibility; callers should treat it as opaque.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PageCursor {
    pub offset: usize,
}

pub struct MessagePage {
    pub messages: Vec<Message>,
    pub next: Option<PageCursor>,
}

#[async_trait::async_trait]
pub trait MessageStore: Send + Sync {
    async fn put(&self, message: Message) -> Result<()>;

    async fn get(&self, id: &MessageId) -> Result<Option<Message>>;

    async fn list(
        &self,
        conversation_id: &ConversationId,
        filter: MessageFilter,
        cursor: Option<PageCursor>,
    ) -> Result<MessagePage>;

    /// Record a read receipt; the next `list` call should reflect it
    /// (consumer-defined: by side-band map, or by amending the
    /// Message itself). For the in-memory impl we keep a side-band
    /// `read_by` map keyed by message_id → Vec<participant_id>.
    async fn mark_read(&self, id: &MessageId, by: &ParticipantId) -> Result<()>;

    /// Delete every message of one Conversation, with its read receipts.
    /// Deleting an unknown Conversation succeeds.
    ///
    /// The Orchestrator calls this only from
    /// `Orchestrator::delete_conversation_messages`, so an application that
    /// wants to keep its history simply does not ask for it. The default keeps
    /// the messages.
    async fn delete_conversation(&self, conversation_id: &ConversationId) -> Result<()> {
        let _ = conversation_id;
        Ok(())
    }

    /// Delete one message, with its read receipts. Deleting an unknown
    /// message succeeds.
    ///
    /// The Orchestrator uses this to take back a message whose `put` finished
    /// after its Conversation was released. That message is not delivered, and
    /// no other message is touched. The default keeps it.
    async fn delete_message(&self, conversation_id: &ConversationId, id: &MessageId) -> Result<()> {
        let _ = (conversation_id, id);
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct MemoryMessageStore {
    /// Per-Conversation log, kept in insertion order.
    log: Arc<DashMap<ConversationId, Vec<Message>>>,
    /// Side-band read receipts.
    read_by: Arc<DashMap<MessageId, Vec<ParticipantId>>>,
}

impl fmt::Debug for MemoryMessageStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message_count = self
            .log
            .iter()
            .map(|entry| entry.value().len())
            .sum::<usize>();
        let receipt_count = self
            .read_by
            .iter()
            .map(|entry| entry.value().len())
            .sum::<usize>();
        formatter
            .debug_struct("MemoryMessageStore")
            .field("conversation_count", &self.log.len())
            .field("message_count", &message_count)
            .field("receipt_count", &receipt_count)
            .finish()
    }
}

impl MemoryMessageStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn read_receipts(&self, id: &MessageId) -> Vec<ParticipantId> {
        self.read_by
            .get(id)
            .map(|e| e.value().clone())
            .unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl MessageStore for MemoryMessageStore {
    async fn put(&self, message: Message) -> Result<()> {
        let cid = message.conversation_id.clone();
        self.log.entry(cid).or_default().push(message);
        Ok(())
    }

    async fn get(&self, id: &MessageId) -> Result<Option<Message>> {
        for entry in self.log.iter() {
            if let Some(m) = entry.value().iter().find(|m| &m.id == id) {
                return Ok(Some(m.clone()));
            }
        }
        Ok(None)
    }

    async fn list(
        &self,
        conversation_id: &ConversationId,
        filter: MessageFilter,
        cursor: Option<PageCursor>,
    ) -> Result<MessagePage> {
        let start = cursor.map(|c| c.offset).unwrap_or(0);
        let limit = filter.page_size.unwrap_or(50);
        if limit == 0 {
            return Err(RvoipError::InvalidState(
                "message page size must be greater than zero",
            ));
        }

        // The cursor and its successor are both expressed in filtered-result
        // coordinates. Taking one look-ahead item makes `next` exact, including
        // when the match count is an exact multiple of the page size.
        let log = self.log.get(conversation_id);
        let mut filtered: Vec<Message> = log
            .iter()
            .flat_map(|entry| entry.value())
            .filter(|m| {
                filter
                    .from_participant
                    .as_ref()
                    .map_or(true, |p| &m.from_participant == p)
                    && filter
                        .content_types
                        .as_ref()
                        .map_or(true, |cts| cts.contains(&m.content_type))
                    && filter.since.map_or(true, |t| m.timestamp >= t)
                    && filter.until.map_or(true, |t| m.timestamp <= t)
            })
            .skip(start)
            .take(limit.saturating_add(1))
            .cloned()
            .collect();
        drop(log);

        let has_more = filtered.len() > limit;
        if has_more {
            filtered.truncate(limit);
        }
        let next = if has_more {
            Some(PageCursor {
                offset: start + limit,
            })
        } else {
            None
        };

        Ok(MessagePage {
            messages: filtered,
            next,
        })
    }

    async fn mark_read(&self, id: &MessageId, by: &ParticipantId) -> Result<()> {
        let mut e = self.read_by.entry(id.clone()).or_default();
        if !e.contains(by) {
            e.push(by.clone());
        }
        Ok(())
    }

    async fn delete_conversation(&self, conversation_id: &ConversationId) -> Result<()> {
        if let Some((_, messages)) = self.log.remove(conversation_id) {
            for message in messages {
                self.read_by.remove(&message.id);
            }
        }
        Ok(())
    }

    async fn delete_message(&self, conversation_id: &ConversationId, id: &MessageId) -> Result<()> {
        if let Some(mut log) = self.log.get_mut(conversation_id) {
            // The message to take back is nearly always the newest.
            if let Some(index) = log.iter().rposition(|message| &message.id == id) {
                log.remove(index);
            }
        }
        self.log
            .remove_if(conversation_id, |_, messages| messages.is_empty());
        self.read_by.remove(id);
        Ok(())
    }
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;
    use crate::connection::Direction;
    use crate::message::{MessageOrigin, MessageRecipients};

    #[tokio::test]
    async fn memory_message_store_debug_is_aggregate_only() {
        const CANARY: &str = "message-store-canary\r\nAuthorization: exposed";
        let store = MemoryMessageStore::new();
        store
            .put(Message {
                id: MessageId::from_string(CANARY),
                conversation_id: ConversationId::from_string(CANARY),
                origin: MessageOrigin::System,
                from_participant: ParticipantId::from_string(CANARY),
                to: MessageRecipients::All,
                direction: Direction::Inbound,
                content_type: ContentType::Attachment(CANARY.into()),
                body: bytes::Bytes::from_static(b"message-store-canary\r\nAuthorization: exposed"),
                attachments: Vec::new(),
                in_reply_to: None,
                timestamp: Utc::now(),
            })
            .await
            .unwrap();
        let debug = format!("{store:?}");
        assert!(!debug.contains(CANARY));
        assert!(debug.contains("conversation_count: 1"));
        assert!(debug.contains("message_count: 1"));
    }
}
