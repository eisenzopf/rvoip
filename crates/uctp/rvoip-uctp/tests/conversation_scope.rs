//! Conversation operations are scoped to the peer that created them.

use std::collections::HashMap;
use std::sync::Arc;

use rvoip_auth_core::AuthenticatedPrincipal;
use rvoip_core::conversation::{ConversationPolicy as CorePolicy, ConversationState};
use rvoip_core::ids::{ConversationId, TenantId};
use rvoip_core::{Config, Orchestrator};
use rvoip_uctp::conversation_ops::{
    consume_conversation_event, set_conversation_visibility, ConversationRequester,
    ConversationVisibility,
};
use rvoip_uctp::payloads::conversation::ConversationPolicy;
use rvoip_uctp::state::{ConversationClosedReply, ConversationOpenedReply, UctpSessionEvent};
use rvoip_uctp::UctpError;
use tokio::sync::oneshot;

fn principal(tenant: Option<&str>) -> AuthenticatedPrincipal {
    let mut principal = AuthenticatedPrincipal::anonymous();
    principal.subject = format!("peer-{}", ConversationId::new());
    principal.tenant = tenant.map(ToOwned::to_owned);
    principal
}

async fn create_as(
    core: &Arc<Orchestrator>,
    requester: ConversationRequester<'_>,
    cid: Option<&str>,
    tenant_id: &str,
) -> Result<ConversationOpenedReply, UctpError> {
    let (reply, opened) = oneshot::channel();
    let event = UctpSessionEvent::ConversationCreate {
        env_id: "env_create".into(),
        cid: cid.map(ToOwned::to_owned),
        tenant_id: tenant_id.into(),
        policy: ConversationPolicy::Persistent,
        idle_close_secs: None,
        metadata: serde_json::Value::Null,
        initial_participants: Vec::new(),
        reply,
    };
    assert!(consume_conversation_event(Some(core), requester, event)
        .await
        .is_none());
    opened.await.expect("answered")
}

async fn create(
    core: &Arc<Orchestrator>,
    peer: &AuthenticatedPrincipal,
    cid: Option<&str>,
    tenant_id: &str,
) -> Result<ConversationOpenedReply, UctpError> {
    create_as(core, ConversationRequester::new(Some(peer)), cid, tenant_id).await
}

async fn list(core: &Arc<Orchestrator>, peer: &AuthenticatedPrincipal) -> Vec<String> {
    let (reply, listed) = oneshot::channel();
    let event = UctpSessionEvent::ConversationList {
        env_id: "env_list".into(),
        filter: serde_json::Value::Null,
        cursor: None,
        limit: None,
        reply,
    };
    consume_conversation_event(Some(core), ConversationRequester::new(Some(peer)), event).await;
    let mut cids: Vec<_> = listed
        .await
        .expect("answered")
        .expect("listed")
        .conversations
        .into_iter()
        .map(|opened| opened.cid)
        .collect();
    cids.sort();
    cids
}

async fn close(
    core: &Arc<Orchestrator>,
    peer: &AuthenticatedPrincipal,
    cid: &str,
) -> Result<ConversationClosedReply, UctpError> {
    let (reply, closed) = oneshot::channel();
    let event = UctpSessionEvent::ConversationClose {
        env_id: "env_close".into(),
        cid: Some(cid.into()),
        reason_code: None,
        reason: None,
        reply,
    };
    consume_conversation_event(Some(core), ConversationRequester::new(Some(peer)), event).await;
    closed.await.expect("answered")
}

fn is_open(core: &Orchestrator, cid: &str) -> bool {
    core.conversation(&ConversationId::from_string(cid.to_owned()))
        .is_some_and(|handle| handle.read().unwrap().state == ConversationState::Open)
}

fn not_found<T>(result: Result<T, UctpError>) -> bool {
    matches!(result, Err(UctpError::NotFound("unknown-cid")))
}

#[tokio::test]
async fn create_takes_the_peers_tenant_and_refuses_another() {
    let core = Orchestrator::new(Config::default());
    let alice = principal(Some("tenant-a"));

    let opened = create(&core, &alice, None, "").await.expect("opened");
    assert_eq!(opened.tenant_id, "tenant-a");
    let opened = create(&core, &alice, None, "tenant-a")
        .await
        .expect("opened");
    assert_eq!(opened.tenant_id, "tenant-a");
    assert!(matches!(
        create(&core, &alice, None, "tenant-b").await,
        Err(UctpError::Forbidden("tenant-mismatch"))
    ));
    assert_eq!(list(&core, &alice).await.len(), 2, "nothing opened for b");

    // A principal without a tenant names its own, as before.
    let tenantless = principal(None);
    let opened = create(&core, &tenantless, None, "tenant-c")
        .await
        .expect("opened");
    assert_eq!(opened.tenant_id, "tenant-c");
}

#[tokio::test]
async fn a_peer_reaches_only_its_own_conversations() {
    let core = Orchestrator::new(Config::default());
    let alice = principal(Some("tenant-a"));
    let bob = principal(Some("tenant-a"));
    let mallory = principal(Some("tenant-m"));

    let mine = create(&core, &alice, None, "").await.expect("opened").cid;
    let named = create(&core, &alice, Some("conv_named"), "")
        .await
        .expect("opened")
        .cid;
    assert_eq!(named, "conv_named");
    let bobs = create(&core, &bob, None, "").await.expect("opened").cid;

    let mut expected = vec![mine.clone(), named.clone()];
    expected.sort();
    assert_eq!(list(&core, &alice).await, expected);
    assert_eq!(list(&core, &bob).await, vec![bobs.clone()]);
    assert!(list(&core, &mallory).await.is_empty());

    // The owner may name its own cid again: the same Conversation.
    let again = create(&core, &alice, Some(&named), "")
        .await
        .expect("again");
    assert_eq!(again.cid, named);

    // Anyone else gets not-found, as for a cid that does not exist.
    for peer in [&bob, &mallory] {
        assert!(not_found(create(&core, peer, Some(&named), "").await));
        assert!(not_found(close(&core, peer, &mine).await));
    }
    assert!(not_found(close(&core, &alice, "conv_missing").await));
    assert!(is_open(&core, &mine));

    let closed = close(&core, &alice, &mine).await.expect("closed");
    assert_eq!(closed.cid, mine);
    assert!(!is_open(&core, &mine));
    assert_eq!(list(&core, &alice).await, vec![named.clone()]);
    assert!(
        not_found(close(&core, &alice, &mine).await),
        "already closed"
    );

    // No requester, no reach.
    let (reply, opened) = oneshot::channel();
    let event = UctpSessionEvent::ConversationCreate {
        env_id: "env_create".into(),
        cid: None,
        tenant_id: String::new(),
        policy: ConversationPolicy::Persistent,
        idle_close_secs: None,
        metadata: serde_json::Value::Null,
        initial_participants: Vec::new(),
        reply,
    };
    consume_conversation_event(Some(&core), ConversationRequester::new(None), event).await;
    assert!(not_found(opened.await.expect("answered")));
}

#[tokio::test]
async fn an_application_conversation_belongs_to_no_peer() {
    let core = Orchestrator::new(Config::default());
    let alice = principal(Some("tenant-a"));
    let app = core
        .open_conversation(
            TenantId::from_string("tenant-a".to_owned()),
            CorePolicy::Persistent,
            HashMap::new(),
        )
        .await
        .expect("open")
        .to_string();

    assert!(list(&core, &alice).await.is_empty());
    assert!(not_found(create(&core, &alice, Some(&app), "").await));
    assert!(not_found(close(&core, &alice, &app).await));

    // The application can hand the peer its cid, for example from a create hook.
    let joined = create_as(
        &core,
        ConversationRequester::new(Some(&alice)).with_app_chosen_cid(),
        Some(&app),
        "",
    )
    .await
    .expect("joined");
    assert_eq!(joined.cid, app);
    assert!(
        not_found(close(&core, &alice, &app).await),
        "still the app's"
    );
    assert!(is_open(&core, &app));
}

#[tokio::test]
async fn tenant_visibility_reaches_the_tenant_and_no_further() {
    let core = Orchestrator::new(Config::default());
    set_conversation_visibility(&core, ConversationVisibility::Tenant);
    let alice = principal(Some("tenant-a"));
    let bob = principal(Some("tenant-a"));
    let mut other_issuer = principal(Some("tenant-a"));
    other_issuer.issuer = Some("https://issuer.example.invalid".into());
    let mallory = principal(Some("tenant-m"));
    let tenantless = principal(None);
    let other_tenantless = principal(None);

    let shared = create(&core, &alice, None, "").await.expect("opened").cid;
    let own = create(&core, &tenantless, None, "")
        .await
        .expect("opened")
        .cid;

    assert_eq!(list(&core, &bob).await, vec![shared.clone()]);
    for peer in [&other_issuer, &mallory] {
        assert!(list(&core, peer).await.is_empty());
        assert!(not_found(close(&core, peer, &shared).await));
    }
    assert!(list(&core, &other_tenantless).await.is_empty());
    assert!(not_found(close(&core, &other_tenantless, &own).await));

    let again = create(&core, &bob, Some(&shared), "")
        .await
        .expect("joined");
    assert_eq!(again.cid, shared);
    close(&core, &bob, &shared).await.expect("closed");
    assert!(!is_open(&core, &shared));

    // Each Orchestrator keeps its own setting.
    let other = Orchestrator::new(Config::default());
    let opened = create(&other, &alice, None, "").await.expect("opened").cid;
    assert!(list(&other, &bob).await.is_empty());
    assert!(not_found(close(&other, &bob, &opened).await));
}
