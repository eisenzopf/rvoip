//! Starting a recording must not hold the Session while it waits for the
//! Conversation. Closing a Conversation reads its Sessions in the other order.

use rvoip_core::commands::RecordingTarget;
use rvoip_core::config::Config;
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::error::RvoipError;
use rvoip_core::harness::{RecordingArtifact, RecordingSink};
use rvoip_core::ids::{ConversationId, SessionId, TenantId};
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::session::SessionMedium;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

struct NoRecording;
#[async_trait::async_trait]
impl RecordingSink for NoRecording {
    async fn write(&self, _: rvoip_core::stream::MediaFrame) -> rvoip_core::Result<()> {
        unreachable!("nothing is recorded")
    }
    fn try_write_now(
        &self,
        _: rvoip_core::stream::MediaFrame,
    ) -> rvoip_core::harness::RecordingWrite {
        unreachable!("nothing is recorded")
    }
    async fn close(&self) -> rvoip_core::Result<RecordingArtifact> {
        unreachable!("nothing is recorded")
    }
}

async fn call() -> (Arc<Orchestrator>, ConversationId, SessionId) {
    let orch = Orchestrator::new(Config::default());
    orch.register_recording_sink("fixture", Arc::new(NoRecording));
    let conversation = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .unwrap();
    let session = orch
        .start_session(conversation.clone(), SessionMedium::Voice, vec![])
        .await
        .unwrap();
    (orch, conversation, session)
}

#[tokio::test]
async fn a_recording_that_waits_for_the_conversation_leaves_the_session_free() {
    let (orch, conversation, session) = call().await;
    let conversation = orch.conversation(&conversation).unwrap();
    let held = orch.session(&session).unwrap();
    let runtime = tokio::runtime::Handle::current();
    let (free, recording) = std::thread::scope(|scope| {
        let change = conversation.write().unwrap();
        let recording = scope.spawn(|| {
            runtime.block_on(orch.start_recording(RecordingTarget::Session(session), "fixture"))
        });
        // Long enough for the recording to reach the Conversation.
        std::thread::sleep(Duration::from_millis(200));
        assert!(!recording.is_finished(), "never asked for the Conversation");
        let free = held.try_write().is_ok();
        // Let it go in every case, so that a failure ends and does not hang.
        drop(change);
        (free, recording.join().unwrap())
    });
    assert!(free, "the recording kept the Session while it waited");
    // The tenant was found; the Session simply has nobody to record.
    assert!(matches!(recording, Err(RvoipError::AdmissionRejected(_))));
}
