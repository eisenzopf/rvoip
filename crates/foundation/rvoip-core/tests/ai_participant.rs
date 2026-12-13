//! The legacy `attach_ai` path joins the AI to the Session as its own
//! Participant, so a human-plus-AI call yields a two-Party vCon.

#[path = "support/ai_providers.rs"]
mod ai_providers;

use ai_providers::RegisterAiProviders as _;
use rvoip_testkit::accepted_inbound_call;

use rvoip_core::adapter::EndReason;
use rvoip_core::commands::AttachmentRef;
use rvoip_core::events::Event;
use rvoip_core::participant::{ParticipantKind, ParticipantRole};
use std::collections::HashMap;
use std::time::Duration;

async fn next_matching(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    mut matches: impl FnMut(&Event) -> bool,
) -> Event {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Ok(event) if matches(&event) => return event,
                Ok(_) => continue,
                Err(error) => panic!("event channel failed: {error:?}"),
            }
        }
    })
    .await
    .expect("timed out waiting for a matching event")
}

#[tokio::test]
async fn attach_ai_joins_an_ai_participant_and_leaves_on_detach() {
    let call = accepted_inbound_call(None).await;
    call.register_ai_providers();
    let orch = &call.orch;
    let mut events = orch.subscribe_events();

    let aid = orch
        .attach_ai(call.connection_id.clone(), "test", HashMap::new())
        .await
        .unwrap();
    let ai = orch
        .ai_attachment_participant(&aid)
        .expect("the attachment joined a Participant");
    assert_ne!(ai, call.caller);
    let joined = next_matching(&mut events, |event| {
        matches!(event, Event::ParticipantJoined { participant_id, .. } if participant_id == &ai)
    })
    .await;
    assert!(matches!(
        joined,
        Event::ParticipantJoined { session_id, .. } if session_id == call.session_id
    ));

    let session = orch.session(&call.session_id).unwrap();
    assert!(session.read().unwrap().participants.contains(&ai));
    {
        let conversation = orch.conversation(&call.conversation_id).unwrap();
        let conversation = conversation.read().unwrap();
        let party = conversation
            .participants
            .iter()
            .find(|participant| participant.id == ai)
            .expect("the Conversation lists the AI");
        assert_eq!(party.kind, ParticipantKind::Ai);
        assert_eq!(party.role, ParticipantRole::Agent);
        assert!(party.left_at.is_none());
    }

    orch.detach(AttachmentRef::Ai(aid.clone())).await.unwrap();
    assert!(orch.ai_attachment_participant(&aid).is_none());
    next_matching(&mut events, |event| {
        matches!(event, Event::ParticipantLeft { participant_id, .. } if participant_id == &ai)
    })
    .await;
    assert!(!session.read().unwrap().participants.contains(&ai));
    let conversation = orch.conversation(&call.conversation_id).unwrap();
    let conversation = conversation.read().unwrap();
    let party = conversation
        .participants
        .iter()
        .find(|participant| participant.id == ai)
        .unwrap();
    assert!(party.left_at.is_some());
}

#[tokio::test]
async fn human_plus_legacy_ai_call_yields_a_two_party_vcon() {
    let call = accepted_inbound_call(None).await;
    call.register_ai_providers();
    let orch = &call.orch;
    orch.join_session(
        call.session_id.clone(),
        call.caller.clone(),
        ParticipantKind::Human,
        ParticipantRole::Customer,
    )
    .await
    .unwrap();
    let aid = orch
        .attach_ai(call.connection_id.clone(), "test", HashMap::new())
        .await
        .unwrap();
    let ai = orch.ai_attachment_participant(&aid).unwrap();
    let live = orch
        .session_vcon_handle(&call.session_id)
        .expect("live vCon");
    let parties: Vec<_> = live
        .snapshot()
        .parties
        .into_iter()
        .map(|party| party.participant_id)
        .collect();
    assert_eq!(parties, vec![call.caller.clone(), ai]);

    let mut events = orch.subscribe_events();
    orch.end_session(call.session_id.clone(), EndReason::Normal)
        .await
        .unwrap();
    let handle = match next_matching(&mut events, |event| {
        matches!(event, Event::VconReady { session_id, .. } if session_id == &call.session_id)
    })
    .await
    {
        Event::VconReady { handle, .. } => handle,
        _ => unreachable!(),
    };
    let bytes = orch
        .config
        .vcon_store
        .get(&handle)
        .await
        .unwrap()
        .expect("the vCon resolves");
    let document: rvoip_vcon::Vcon = serde_json::from_slice(&bytes).unwrap();
    document.validate().expect("valid vCon");
    assert_eq!(document.parties.len(), 2, "a human and an AI party");
}
