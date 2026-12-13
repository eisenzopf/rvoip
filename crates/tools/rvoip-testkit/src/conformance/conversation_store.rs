use super::run_tag;
use chrono::{DateTime, Duration, TimeZone, Utc};
use rvoip_core::conversation::{Conversation, ConversationPolicy, ConversationState};
use rvoip_core::ids::{ConversationId, IdentityId, ParticipantId, TenantId};
use rvoip_core::participant::{Participant, ParticipantKind, ParticipantRole};
use rvoip_core::store::{ConversationFilter, ConversationStore};
use std::collections::{BTreeSet, HashMap};

fn base_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
        .single()
        .expect("valid fixture timestamp")
}

fn participant(
    conversation_id: &ConversationId,
    id: &ParticipantId,
    identity: Option<&IdentityId>,
) -> Participant {
    Participant {
        id: id.clone(),
        conversation_id: conversation_id.clone(),
        identity_ref: identity.cloned(),
        kind: ParticipantKind::Human,
        role: ParticipantRole::Customer,
        display_name: None,
        joined_at: base_time(),
        left_at: None,
    }
}

fn conversation(
    tenant: &TenantId,
    id: &ConversationId,
    state: ConversationState,
    opened_second: i64,
    participants: Vec<Participant>,
) -> Conversation {
    let opened_at = base_time() + Duration::seconds(opened_second);
    Conversation {
        id: id.clone(),
        tenant_id: tenant.clone(),
        state,
        policy: ConversationPolicy::Persistent,
        participants,
        sessions: Vec::new(),
        messages: Vec::new(),
        opened_at,
        closed_at: None,
        last_activity_at: opened_at,
        metadata: HashMap::from([("conformance".to_owned(), id.to_string())]),
    }
}

fn ids(conversations: Vec<Conversation>) -> BTreeSet<String> {
    conversations
        .into_iter()
        .map(|conversation| conversation.id.to_string())
        .collect()
}

async fn list<S: ConversationStore + ?Sized>(
    store: &S,
    filter: ConversationFilter,
) -> BTreeSet<String> {
    ids(store
        .list(filter)
        .await
        .expect("conforming store lists conversations"))
}

/// The [`ConversationStore`] contract.
///
/// Checks that a stored Conversation reads back unchanged and an unknown id
/// reads back as `None`; that `put` on an existing id replaces it; that
/// `list_for_tenant` and `list` return only the requested tenant's
/// Conversations; that `list` applies the state, participant, identity and
/// opened-time filters, inclusive at both time bounds; and that `delete`
/// removes a Conversation and succeeds for an unknown id.
///
/// # Panics
///
/// When the store breaks one of these rules.
pub async fn conversation_store<S: ConversationStore + ?Sized>(store: &S) {
    let tag = run_tag("conversation-store");
    let tenant = TenantId::from_string(format!("{tag}-tenant"));
    let other_tenant = TenantId::from_string(format!("{tag}-other-tenant"));
    let first_id = ConversationId::from_string(format!("{tag}-first"));
    let second_id = ConversationId::from_string(format!("{tag}-second"));
    let third_id = ConversationId::from_string(format!("{tag}-third"));
    let foreign_id = ConversationId::from_string(format!("{tag}-foreign"));
    let alice = ParticipantId::from_string(format!("{tag}-alice"));
    let bob = ParticipantId::from_string(format!("{tag}-bob"));
    let alice_identity = IdentityId::from_string(format!("{tag}-alice-identity"));

    // Unknown ids read back as absent.
    assert!(
        store
            .get(&first_id)
            .await
            .expect("get of an unknown id succeeds")
            .is_none(),
        "an unknown Conversation id must read back as None"
    );
    assert!(
        store
            .list_for_tenant(&tenant)
            .await
            .expect("list of an empty tenant succeeds")
            .is_empty(),
        "a tenant with no Conversations lists none"
    );

    // Round trip.
    let first = conversation(
        &tenant,
        &first_id,
        ConversationState::Open,
        0,
        vec![participant(&first_id, &alice, Some(&alice_identity))],
    );
    store.put(first.clone()).await.expect("put first");
    let read = store
        .get(&first_id)
        .await
        .expect("get first")
        .expect("a stored Conversation must read back");
    assert_eq!(read.id, first.id);
    assert_eq!(read.tenant_id, first.tenant_id);
    assert_eq!(read.state, first.state);
    assert_eq!(read.opened_at, first.opened_at);
    assert_eq!(read.metadata, first.metadata);
    assert_eq!(read.participants.len(), 1);
    assert_eq!(read.participants[0].id, alice);
    assert_eq!(
        read.participants[0].identity_ref.as_ref(),
        Some(&alice_identity)
    );

    // A second put replaces the first.
    let mut closed = first.clone();
    closed.state = ConversationState::Closed;
    closed.closed_at = Some(base_time() + Duration::seconds(5));
    store.put(closed).await.expect("replace first");
    let read = store
        .get(&first_id)
        .await
        .expect("get replaced first")
        .expect("a replaced Conversation must read back");
    assert_eq!(read.state, ConversationState::Closed, "put must replace");
    assert_eq!(
        store
            .list_for_tenant(&tenant)
            .await
            .expect("list after replace")
            .len(),
        1,
        "replacing a Conversation must not duplicate it"
    );

    store
        .put(conversation(
            &tenant,
            &second_id,
            ConversationState::Open,
            10,
            vec![participant(&second_id, &bob, None)],
        ))
        .await
        .expect("put second");
    store
        .put(conversation(
            &tenant,
            &third_id,
            ConversationState::Open,
            20,
            vec![
                participant(&third_id, &alice, Some(&alice_identity)),
                participant(&third_id, &bob, None),
            ],
        ))
        .await
        .expect("put third");
    store
        .put(conversation(
            &other_tenant,
            &foreign_id,
            ConversationState::Open,
            10,
            vec![participant(&foreign_id, &alice, Some(&alice_identity))],
        ))
        .await
        .expect("put foreign");

    let first_s = first_id.to_string();
    let second_s = second_id.to_string();
    let third_s = third_id.to_string();
    let set = |items: &[&String]| items.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();

    // Tenant isolation.
    assert_eq!(
        ids(store.list_for_tenant(&tenant).await.expect("list tenant")),
        set(&[&first_s, &second_s, &third_s]),
        "list_for_tenant returns exactly the tenant's Conversations"
    );
    let for_tenant = |filter: ConversationFilter| ConversationFilter {
        tenant: Some(tenant.clone()),
        ..filter
    };
    assert_eq!(
        list(store, for_tenant(ConversationFilter::default())).await,
        set(&[&first_s, &second_s, &third_s]),
        "list filters by tenant"
    );

    // Field filters.
    assert_eq!(
        list(
            store,
            for_tenant(ConversationFilter {
                state: Some(ConversationState::Open),
                ..ConversationFilter::default()
            })
        )
        .await,
        set(&[&second_s, &third_s]),
        "list filters by state"
    );
    assert_eq!(
        list(
            store,
            for_tenant(ConversationFilter {
                participant: Some(bob.clone()),
                ..ConversationFilter::default()
            })
        )
        .await,
        set(&[&second_s, &third_s]),
        "list filters by participant"
    );
    assert_eq!(
        list(
            store,
            for_tenant(ConversationFilter {
                identity: Some(alice_identity.clone()),
                ..ConversationFilter::default()
            })
        )
        .await,
        set(&[&first_s, &third_s]),
        "list filters by participant identity"
    );
    assert_eq!(
        list(
            store,
            for_tenant(ConversationFilter {
                opened_since: Some(base_time() + Duration::seconds(10)),
                opened_until: Some(base_time() + Duration::seconds(20)),
                ..ConversationFilter::default()
            })
        )
        .await,
        set(&[&second_s, &third_s]),
        "list filters by opened time, inclusive at both bounds"
    );
    assert_eq!(
        list(
            store,
            for_tenant(ConversationFilter {
                opened_until: Some(base_time() + Duration::seconds(10)),
                participant: Some(alice.clone()),
                ..ConversationFilter::default()
            })
        )
        .await,
        set(&[&first_s]),
        "list applies every filter field together"
    );

    // Delete.
    store.delete(&second_id).await.expect("delete second");
    assert!(
        store.get(&second_id).await.expect("get deleted").is_none(),
        "a deleted Conversation must read back as None"
    );
    assert_eq!(
        ids(store
            .list_for_tenant(&tenant)
            .await
            .expect("list after delete")),
        set(&[&first_s, &third_s]),
        "a deleted Conversation is no longer listed"
    );
    store
        .delete(&second_id)
        .await
        .expect("deleting an unknown Conversation succeeds");
    assert!(
        store.get(&foreign_id).await.expect("get foreign").is_some(),
        "deleting in one tenant leaves other tenants' Conversations"
    );

    for id in [&first_id, &third_id, &foreign_id] {
        store.delete(id).await.expect("clean up");
    }
}
