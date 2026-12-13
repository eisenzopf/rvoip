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
//! Each queued change holds a full clone of the Conversation, so the cost
//! of a change (a message included) grows with the Conversation's length.
//!
//! This is a mirror, not a recovery contract: it carries no revisions, and a
//! dropped write is not retried. A later change to the same Conversation
//! writes its full snapshot again. A store call that panics ends the worker:
//! the write in flight and every write still queued behind it are counted as
//! failures, and the next change starts a new worker.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use tracing::{debug, warn};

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
    /// queue order matches the change order. With mirroring off this is one
    /// branch on a bool set at construction: no clone, lock or allocation.
    #[inline]
    pub(crate) fn put(&self, conversation: &Conversation) {
        if self.enabled {
            self.enqueue(MirrorOp::Put(Box::new(conversation.clone())));
        }
    }

    /// Queue removal of a Conversation the Orchestrator no longer holds.
    #[inline]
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
        match sender.try_send(op) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.record_failure("conversation store mirror queue is full");
            }
            Err(mpsc::error::TrySendError::Closed(op)) => {
                // The worker panicked after the check above. Replace it once.
                *queue = self.start_worker();
                let delivered = queue
                    .as_ref()
                    .is_some_and(|sender| sender.try_send(op).is_ok());
                if !delivered {
                    self.record_failure("conversation store mirror worker stopped");
                }
            }
        }
    }

    fn start_worker(&self) -> Option<mpsc::Sender<MirrorOp>> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let (sender, receiver) = mpsc::channel(DEFAULT_CONVERSATION_MIRROR_QUEUE_CAPACITY);
        let store = Arc::clone(&self.store);
        let failures = Arc::clone(&self.failures);
        runtime.spawn(async move {
            let mut worker = MirrorWorker {
                receiver,
                failures,
                in_flight: false,
            };
            while let Some(op) = worker.receiver.recv().await {
                worker.in_flight = true;
                let (result, action) = match op {
                    MirrorOp::Put(conversation) => (store.put(*conversation).await, "put"),
                    MirrorOp::Delete(id) => (store.delete(&id).await, "delete"),
                };
                worker.in_flight = false;
                if let Err(error) = result {
                    count_failures(&worker.failures, 1);
                    warn!(%error, action, "conversation store mirror write failed");
                }
            }
        });
        Some(sender)
    }

    fn record_failure(&self, reason: &'static str) {
        count_failures(&self.failures, 1);
        warn!(reason, "conversation store mirror write dropped");
    }
}

fn count_failures(failures: &AtomicU64, lost: u64) {
    failures.fetch_add(lost, Ordering::Relaxed);
    metrics::counter!("rvoip_core_conversation_store_failures_total").increment(lost);
}

/// The worker's queue end. If a store call panics, unwinding drops this
/// while `in_flight` is set: the write in flight and everything still queued
/// are lost and counted. A worker dropped mid-write without a panic (the
/// runtime shutting down) is not a store failure and is not counted.
struct MirrorWorker {
    receiver: mpsc::Receiver<MirrorOp>,
    failures: Arc<AtomicU64>,
    in_flight: bool,
}

impl Drop for MirrorWorker {
    fn drop(&mut self) {
        if !self.in_flight {
            return;
        }
        if !std::thread::panicking() {
            debug!("conversation store mirror worker stopped mid-write");
            return;
        }
        // Refuse further sends so the count below is final; senders that
        // see the closed queue start a new worker.
        self.receiver.close();
        let mut lost = 1;
        while self.receiver.try_recv().is_ok() {
            lost += 1;
        }
        count_failures(&self.failures, lost);
        warn!(
            lost,
            "conversation store mirror worker panicked; writes lost"
        );
    }
}
