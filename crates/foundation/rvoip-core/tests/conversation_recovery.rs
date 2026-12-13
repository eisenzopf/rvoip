//! Revisioned Conversation storage (compare-and-swap) and opt-in start-up
//! recovery: Conversations come back, previously live Sessions come back
//! failed, and no media is revived.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rvoip_core::adapter::EndReason;
use rvoip_core::conversation::{ConversationPolicy, ConversationState};
use rvoip_core::events::Event;
use rvoip_core::ids::{ParticipantId, TenantId};
use rvoip_core::participant::{ParticipantKind, ParticipantRole};
use rvoip_core::session::{SessionMedium, SessionState};
use rvoip_core::store::{
    CasOutcome, ConversationRecord, ConversationStore, MemoryConversationStore,
    MemoryVersionedConversationStore, RecordedSession, VersionedConversationStore,
    RECOVERED_SESSION_FAILURE_DETAIL,
};
use rvoip_core::{Config, Orchestrator};

#[tokio::test]
async fn compare_and_swap_refuses_stale_writers() {
    let orchestrator = Orchestrator::new(Config::default());
    let id = orchestrator
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let conversation = orchestrator
        .conversation(&id)
        .expect("conversation")
        .read()
        .unwrap()
        .clone();
    let store = MemoryVersionedConversationStore::new();

    assert!(store.load(&id).await.unwrap().is_none());
    let first = ConversationRecord::new(conversation.clone(), 0);
    assert_eq!(
        store.compare_and_swap(first.clone()).await.unwrap(),
        CasOutcome::Applied { revision: 1 }
    );
    assert_eq!(
        store.compare_and_swap(first).await.unwrap(),
        CasOutcome::Conflict { current: Some(1) },
        "a second creator loses"
    );
    let loaded = store.load(&id).await.unwrap().expect("stored");
    assert_eq!(loaded.revision, 1);
    assert_eq!(
        store.compare_and_swap(loaded.clone()).await.unwrap(),
        CasOutcome::Applied { revision: 2 }
    );
    assert_eq!(
        store.compare_and_swap(loaded).await.unwrap(),
        CasOutcome::Conflict { current: Some(2) },
        "a writer that read revision 1 cannot overwrite revision 2"
    );
    assert_eq!(
        store.compare_and_delete(&id, 1).await.unwrap(),
        CasOutcome::Conflict { current: Some(2) }
    );
    assert_eq!(
        store.compare_and_delete(&id, 2).await.unwrap(),
        CasOutcome::Applied { revision: 2 }
    );
    assert_eq!(
        store.compare_and_delete(&id, 2).await.unwrap(),
        CasOutcome::Conflict { current: None }
    );
    assert!(store.list_records().await.unwrap().is_empty());
}

#[tokio::test]
async fn recovery_restores_conversations_and_fails_previously_live_sessions() {
    // The process before the restart.
    let before = Orchestrator::new(Config::default());
    let open_id = before
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::Persistent,
            HashMap::new(),
        )
        .await
        .expect("open");
    let session = before
        .start_session(open_id.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("start session");
    let caller = ParticipantId::new();
    before
        .join_session(
            session.clone(),
            caller.clone(),
            ParticipantKind::Human,
            ParticipantRole::Customer,
        )
        .await
        .expect("join");
    let closed_id = before
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    before
        .close_conversation(closed_id.clone(), false)
        .await
        .expect("close");

    let store = MemoryVersionedConversationStore::new();
    let started_at = before.session(&session).unwrap().read().unwrap().started_at;
    for id in [&open_id, &closed_id] {
        let conversation = before.conversation(id).unwrap().read().unwrap().clone();
        let live = if *id == open_id {
            vec![RecordedSession::new(
                session.clone(),
                SessionMedium::Voice,
                started_at,
            )]
        } else {
            Vec::new()
        };
        let record = ConversationRecord::new(conversation, 0).with_live_sessions(live);
        assert!(matches!(
            store.compare_and_swap(record).await.unwrap(),
            CasOutcome::Applied { .. }
        ));
    }
    drop(before);

    // The process after the restart.
    let after = Orchestrator::new(Config::default());
    let mut events = after.subscribe_events();
    let recovery = after.recover_conversations(&store).await.expect("recover");
    let mut restored = recovery.restored.clone();
    restored.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut expected = vec![open_id.clone(), closed_id.clone()];
    expected.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    assert_eq!(restored, expected);
    assert!(recovery.skipped.is_empty());
    assert_eq!(recovery.failed_sessions, vec![session.clone()]);

    {
        let conversation = after.conversation(&open_id).expect("restored");
        let conversation = conversation.read().unwrap();
        assert_eq!(conversation.state, ConversationState::Open);
        assert_eq!(conversation.sessions, vec![session.clone()]);
        assert_eq!(conversation.participants.len(), 1);
        assert_eq!(conversation.participants[0].id, caller);
    }
    assert_eq!(
        after
            .conversation(&closed_id)
            .unwrap()
            .read()
            .unwrap()
            .state,
        ConversationState::Closed
    );
    {
        let restored_session = after.session(&session).expect("session restored");
        let restored_session = restored_session.read().unwrap();
        assert_eq!(restored_session.state, SessionState::Failed);
        assert!(restored_session.connections.is_empty(), "no media revived");
        assert!(matches!(
            &restored_session.end_reason,
            Some(EndReason::Failed { detail }) if detail == RECOVERED_SESSION_FAILURE_DETAIL
        ));
    }
    let failed = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Ok(Event::SessionFailed { session_id, .. }) = events.recv().await {
                return session_id;
            }
        }
    })
    .await
    .expect("SessionFailed emitted");
    assert_eq!(failed, session);

    // The restored Conversation is a normal one again.
    after
        .close_conversation(open_id.clone(), false)
        .await
        .expect("a recovered Conversation with only failed Sessions can close");

    // Recovering twice leaves what is already held alone.
    let again = after
        .recover_conversations(&store)
        .await
        .expect("recover again");
    assert!(again.restored.is_empty());
    assert_eq!(again.skipped.len(), 2);
    assert!(again.failed_sessions.is_empty());
}

#[tokio::test]
async fn recovery_is_refused_in_bounded_lifecycle_mode() {
    let orchestrator = Orchestrator::new(Config::default());
    orchestrator
        .configure_bounded_connection_lifecycles(8)
        .expect("bounded mode");
    let store = MemoryVersionedConversationStore::new();
    assert!(orchestrator.recover_conversations(&store).await.is_err());
}

#[tokio::test]
async fn recovered_conversations_are_written_to_the_mirror() {
    let before = Orchestrator::new(Config::default());
    let id = before
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::Persistent,
            HashMap::new(),
        )
        .await
        .expect("open");
    let conversation = before.conversation(&id).unwrap().read().unwrap().clone();
    let store = MemoryVersionedConversationStore::new();
    store
        .compare_and_swap(ConversationRecord::new(conversation, 0))
        .await
        .unwrap();

    let mirror = Arc::new(MemoryConversationStore::new());
    let after = Orchestrator::new(
        Config::default()
            .with_conversation_store(mirror.clone())
            .with_conversation_store_mirroring(true),
    );
    let recovery = after.recover_conversations(&store).await.expect("recover");
    assert_eq!(recovery.restored, vec![id.clone()]);
    let mirrored = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(conversation) = mirror.get(&id).await.unwrap() {
                return conversation;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the restored Conversation reaches the mirror store");
    assert_eq!(mirrored.id, id);
    assert_eq!(mirrored.state, ConversationState::Open);
    assert_eq!(after.conversation_store_failures(), 0);
}
