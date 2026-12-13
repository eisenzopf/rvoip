//! `Config::conversation_store_mirroring`: the Orchestrator writes each
//! Conversation change through to the configured `ConversationStore`, in
//! order, and a failing store never fails a call.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvoip_core::adapter::EndReason;
use rvoip_core::conversation::{Conversation, ConversationPolicy, ConversationState};
use rvoip_core::error::{Result, RvoipError};
use rvoip_core::ids::{ConversationId, ParticipantId, TenantId};
use rvoip_core::participant::{ParticipantKind, ParticipantRole};
use rvoip_core::session::SessionMedium;
use rvoip_core::store::ConversationStore;
use rvoip_core::{Config, Orchestrator};
use tokio::sync::Notify;

#[derive(Clone, Debug, PartialEq)]
enum Op {
    Put {
        id: ConversationId,
        state: ConversationState,
        sessions: usize,
        participants: usize,
        departed: usize,
        role: Option<ParticipantRole>,
    },
    Delete(ConversationId),
}

#[derive(Default)]
struct RecordingStore {
    ops: Mutex<Vec<Op>>,
    fail: bool,
}

impl RecordingStore {
    fn failing() -> Self {
        Self {
            fail: true,
            ..Self::default()
        }
    }

    fn ops(&self) -> Vec<Op> {
        self.ops.lock().unwrap().clone()
    }

    fn record(&self, op: Op) -> Result<()> {
        self.ops.lock().unwrap().push(op);
        if self.fail {
            Err(RvoipError::InvalidState("recording store refuses writes"))
        } else {
            Ok(())
        }
    }
}

#[async_trait::async_trait]
impl ConversationStore for RecordingStore {
    async fn put(&self, conversation: Conversation) -> Result<()> {
        self.record(Op::Put {
            id: conversation.id.clone(),
            state: conversation.state,
            sessions: conversation.sessions.len(),
            participants: conversation.participants.len(),
            departed: conversation
                .participants
                .iter()
                .filter(|participant| participant.left_at.is_some())
                .count(),
            role: conversation
                .participants
                .first()
                .map(|participant| participant.role.clone()),
        })
    }

    async fn get(&self, _: &ConversationId) -> Result<Option<Conversation>> {
        Ok(None)
    }

    async fn delete(&self, id: &ConversationId) -> Result<()> {
        self.record(Op::Delete(id.clone()))
    }

    async fn list_for_tenant(&self, _: &TenantId) -> Result<Vec<Conversation>> {
        Ok(Vec::new())
    }
}

fn mirrored(store: Arc<RecordingStore>) -> Arc<Orchestrator> {
    Orchestrator::new(
        Config::default()
            .with_conversation_store(store)
            .with_conversation_store_mirroring(true),
    )
}

async fn wait_for_ops(store: &RecordingStore, count: usize) -> Vec<Op> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let ops = store.ops();
            if ops.len() >= count {
                return ops;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {count} store writes, saw {:?}", store.ops()))
}

fn put(
    id: &ConversationId,
    state: ConversationState,
    sessions: usize,
    participants: usize,
    departed: usize,
    role: Option<ParticipantRole>,
) -> Op {
    Op::Put {
        id: id.clone(),
        state,
        sessions,
        participants,
        departed,
        role,
    }
}

#[tokio::test]
async fn mirroring_is_off_by_default() {
    let store = Arc::new(RecordingStore::default());
    let orchestrator = Orchestrator::new(Config::default().with_conversation_store(store.clone()));
    let configured: Arc<dyn ConversationStore> = store.clone();
    assert!(Arc::ptr_eq(&orchestrator.conversation_store(), &configured));

    let id = orchestrator
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    orchestrator
        .close_conversation(id, false)
        .await
        .expect("close");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(store.ops().is_empty());
    assert_eq!(orchestrator.conversation_store_failures(), 0);
}

#[tokio::test]
async fn lifecycle_changes_are_written_through_in_order() {
    let store = Arc::new(RecordingStore::default());
    let orchestrator = mirrored(store.clone());
    let id = orchestrator
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let session = orchestrator
        .start_session(id.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("start session");
    let caller = ParticipantId::new();
    orchestrator
        .join_session(
            session.clone(),
            caller.clone(),
            ParticipantKind::Human,
            ParticipantRole::Customer,
        )
        .await
        .expect("join");
    orchestrator
        .set_participant_role(caller.clone(), ParticipantRole::Agent)
        .await
        .expect("role change");
    orchestrator
        .leave_session(session, caller)
        .await
        .expect("leave");
    orchestrator
        .close_conversation(id.clone(), true)
        .await
        .expect("close");
    orchestrator
        .reopen_conversation(id.clone())
        .await
        .expect("reopen");

    use ConversationState::{Closed, Open};
    let expected = vec![
        put(&id, Open, 0, 0, 0, None),
        put(&id, Open, 1, 0, 0, None),
        put(&id, Open, 1, 1, 0, Some(ParticipantRole::Customer)),
        put(&id, Open, 1, 1, 0, Some(ParticipantRole::Agent)),
        put(&id, Open, 1, 1, 1, Some(ParticipantRole::Agent)),
        // Force-close ends the live Session first.
        put(&id, Open, 1, 1, 1, Some(ParticipantRole::Agent)),
        put(&id, Closed, 1, 1, 1, Some(ParticipantRole::Agent)),
        put(&id, Open, 1, 1, 1, Some(ParticipantRole::Agent)),
    ];
    assert_eq!(wait_for_ops(&store, expected.len()).await, expected);
    assert_eq!(orchestrator.conversation_store_failures(), 0);
}

#[tokio::test]
async fn releasing_closed_history_deletes_it_after_its_last_put() {
    let store = Arc::new(RecordingStore::default());
    let orchestrator = mirrored(store.clone());
    orchestrator
        .configure_bounded_connection_lifecycles(16)
        .expect("bounded mode");
    let id = orchestrator
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    orchestrator
        .close_conversation(id.clone(), false)
        .await
        .expect("close");
    assert!(orchestrator
        .release_closed_conversation(&id)
        .expect("release"));

    use ConversationState::{Closed, Open};
    let expected = vec![
        put(&id, Open, 0, 0, 0, None),
        put(&id, Closed, 0, 0, 0, None),
        Op::Delete(id.clone()),
    ];
    assert_eq!(wait_for_ops(&store, expected.len()).await, expected);
}

#[tokio::test]
async fn idle_close_is_mirrored() {
    let store = Arc::new(RecordingStore::default());
    let orchestrator = mirrored(store.clone());
    let id = orchestrator
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::Ephemeral { idle_close_secs: 0 },
            HashMap::new(),
        )
        .await
        .expect("open");
    orchestrator.spawn_idle_closer(Duration::from_millis(10));
    let ops = wait_for_ops(&store, 2).await;
    assert_eq!(
        ops,
        vec![
            put(&id, ConversationState::Open, 0, 0, 0, None),
            put(&id, ConversationState::Closed, 0, 0, 0, None),
        ]
    );
}

#[tokio::test]
async fn a_failing_store_is_counted_and_never_fails_a_call() {
    let store = Arc::new(RecordingStore::failing());
    let orchestrator = mirrored(store.clone());
    let id = orchestrator
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open succeeds although the store refuses");
    let session = orchestrator
        .start_session(id.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("start session succeeds");
    orchestrator
        .join_session(
            session,
            ParticipantId::new(),
            ParticipantKind::Ai,
            ParticipantRole::Agent,
        )
        .await
        .expect("join succeeds");
    orchestrator
        .close_conversation(id, true)
        .await
        .expect("close succeeds");

    // open, start, join, the forced Session end, close.
    wait_for_ops(&store, 5).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while orchestrator.conversation_store_failures() < 5 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("every refused write is counted");
    assert_eq!(orchestrator.conversation_store_failures(), 5);
}

#[tokio::test]
async fn session_end_activity_is_mirrored() {
    let store = Arc::new(RecordingStore::default());
    let orchestrator = mirrored(store.clone());
    let id = orchestrator
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let session = orchestrator
        .start_session(id.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("start session");
    orchestrator
        .end_session(session, EndReason::Normal)
        .await
        .expect("end session");

    use ConversationState::Open;
    let expected = vec![
        put(&id, Open, 0, 0, 0, None),
        put(&id, Open, 1, 0, 0, None),
        put(&id, Open, 1, 0, 0, None),
    ];
    assert_eq!(wait_for_ops(&store, expected.len()).await, expected);
    assert_eq!(orchestrator.conversation_store_failures(), 0);
}

/// Panics inside its first `put`, once released; later writes succeed.
#[derive(Default)]
struct PanickingStore {
    panicked: AtomicBool,
    release: Notify,
    inner: RecordingStore,
}

#[async_trait::async_trait]
impl ConversationStore for PanickingStore {
    async fn put(&self, conversation: Conversation) -> Result<()> {
        if !self.panicked.swap(true, Ordering::AcqRel) {
            self.release.notified().await;
            panic!("conversation store panicked inside put");
        }
        self.inner.put(conversation).await
    }

    async fn get(&self, _: &ConversationId) -> Result<Option<Conversation>> {
        Ok(None)
    }

    async fn delete(&self, id: &ConversationId) -> Result<()> {
        self.inner.delete(id).await
    }

    async fn list_for_tenant(&self, _: &TenantId) -> Result<Vec<Conversation>> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn writes_lost_to_a_panicking_store_are_counted() {
    let store = Arc::new(PanickingStore::default());
    let orchestrator = Orchestrator::new(
        Config::default()
            .with_conversation_store(store.clone())
            .with_conversation_store_mirroring(true),
    );
    let id = orchestrator
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let session = orchestrator
        .start_session(id.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("start session");
    orchestrator
        .join_session(
            session,
            ParticipantId::new(),
            ParticipantKind::Human,
            ParticipantRole::Customer,
        )
        .await
        .expect("join");

    // The open write panics; the two writes queued behind it are lost too.
    store.release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        while orchestrator.conversation_store_failures() < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the panicked write and the queued writes are counted");
    assert_eq!(orchestrator.conversation_store_failures(), 3);

    // The next change starts a new worker.
    orchestrator
        .close_conversation(id.clone(), true)
        .await
        .expect("close");
    use ConversationState::{Closed, Open};
    let role = Some(ParticipantRole::Customer);
    assert_eq!(
        wait_for_ops(&store.inner, 2).await,
        vec![
            put(&id, Open, 1, 1, 0, role.clone()),
            put(&id, Closed, 1, 1, 0, role),
        ]
    );
    assert_eq!(orchestrator.conversation_store_failures(), 3);
}

/// Never finishes a write.
#[derive(Default)]
struct StalledStore {
    started: AtomicBool,
}

#[async_trait::async_trait]
impl ConversationStore for StalledStore {
    async fn put(&self, _: Conversation) -> Result<()> {
        self.started.store(true, Ordering::Release);
        std::future::pending().await
    }

    async fn get(&self, _: &ConversationId) -> Result<Option<Conversation>> {
        Ok(None)
    }

    async fn delete(&self, _: &ConversationId) -> Result<()> {
        Ok(())
    }

    async fn list_for_tenant(&self, _: &TenantId) -> Result<Vec<Conversation>> {
        Ok(Vec::new())
    }
}

#[test]
fn runtime_shutdown_mid_write_is_not_a_store_failure() {
    let store = Arc::new(StalledStore::default());
    let orchestrator = Orchestrator::new(
        Config::default()
            .with_conversation_store(store.clone())
            .with_conversation_store_mirroring(true),
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        orchestrator
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::default(),
                HashMap::new(),
            )
            .await
            .expect("open");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !store.started.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the worker starts the write");
    });
    drop(runtime);
    assert_eq!(orchestrator.conversation_store_failures(), 0);
}
