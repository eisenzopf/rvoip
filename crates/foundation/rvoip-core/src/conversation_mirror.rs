//! Best-effort, ordered mirror of the Orchestrator's live Conversations into
//! the configured [`ConversationStore`].
//!
//! Enabled by [`Config::conversation_store_mirroring`](crate::Config::conversation_store_mirroring).
//! Every lifecycle change the Orchestrator makes to a Conversation enqueues a
//! snapshot while that Conversation's lock is still held, so the queue order
//! matches the order of the changes. One worker applies the queue to the
//! store in that order. Store work never runs on the caller's path: a slow or
//! failing store cannot delay or fail a call. Writes that fail, or that do
//! not fit in the bounded queue, are logged and counted
//! ([`Orchestrator::conversation_store_failures`](crate::Orchestrator::conversation_store_failures)).
//!
//! This is a mirror, not a recovery contract: it carries no revisions, and a
//! dropped write is not retried. A later change to the same Conversation
//! writes its full snapshot again.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use tracing::warn;

use crate::conversation::Conversation;
use crate::ids::ConversationId;
use crate::store::ConversationStore;

/// Mirror operations queued per Orchestrator before further writes are
/// dropped (and counted).
pub const DEFAULT_CONVERSATION_MIRROR_QUEUE_CAPACITY: usize = 4096;

enum MirrorOp {
    Put(Box<Conversation>),
    Delete(ConversationId),
}

pub(crate) struct ConversationMirror {
    store: Arc<dyn ConversationStore>,
    enabled: bool,
    failures: Arc<AtomicU64>,
    /// Lazily started worker. `Orchestrator::new` may run outside a Tokio
    /// runtime; every mirrored change happens inside one.
    queue: Mutex<Option<mpsc::Sender<MirrorOp>>>,
}

impl ConversationMirror {
    pub(crate) fn new(store: Arc<dyn ConversationStore>, enabled: bool) -> Self {
        Self {
            store,
            enabled,
            failures: Arc::new(AtomicU64::new(0)),
            queue: Mutex::new(None),
        }
    }

    pub(crate) fn store(&self) -> Arc<dyn ConversationStore> {
        Arc::clone(&self.store)
    }

    pub(crate) fn failures(&self) -> u64 {
        self.failures.load(Ordering::Relaxed)
    }

    /// Queue a snapshot. Call while holding the Conversation's lock so the
    /// queue order matches the change order.
    pub(crate) fn put(&self, conversation: &Conversation) {
        if self.enabled {
            self.enqueue(MirrorOp::Put(Box::new(conversation.clone())));
        }
    }

    /// Queue removal of a Conversation the Orchestrator no longer holds.
    pub(crate) fn delete(&self, id: &ConversationId) {
        if self.enabled {
            self.enqueue(MirrorOp::Delete(id.clone()));
        }
    }

    fn enqueue(&self, op: MirrorOp) {
        let mut queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        if queue.as_ref().is_none_or(mpsc::Sender::is_closed) {
            // A worker that ended (it only ends by panicking inside a store
            // call) is replaced, so one bad write does not stop the mirror.
            *queue = self.start_worker();
        }
        let Some(sender) = queue.as_ref() else {
            self.record_failure("no Tokio runtime to run the conversation store mirror");
            return;
        };
        if sender.try_send(op).is_err() {
            self.record_failure("conversation store mirror queue is full");
        }
    }

    fn start_worker(&self) -> Option<mpsc::Sender<MirrorOp>> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let (sender, mut receiver) = mpsc::channel(DEFAULT_CONVERSATION_MIRROR_QUEUE_CAPACITY);
        let store = Arc::clone(&self.store);
        let failures = Arc::clone(&self.failures);
        runtime.spawn(async move {
            while let Some(op) = receiver.recv().await {
                let (result, action) = match op {
                    MirrorOp::Put(conversation) => (store.put(*conversation).await, "put"),
                    MirrorOp::Delete(id) => (store.delete(&id).await, "delete"),
                };
                if let Err(error) = result {
                    failures.fetch_add(1, Ordering::Relaxed);
                    metrics::counter!("rvoip_core_conversation_store_failures_total").increment(1);
                    warn!(%error, action, "conversation store mirror write failed");
                }
            }
        });
        Some(sender)
    }

    fn record_failure(&self, reason: &'static str) {
        self.failures.fetch_add(1, Ordering::Relaxed);
        metrics::counter!("rvoip_core_conversation_store_failures_total").increment(1);
        warn!(reason, "conversation store mirror write dropped");
    }
}
