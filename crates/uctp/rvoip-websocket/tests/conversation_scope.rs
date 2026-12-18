//! Conversation operations over WebSocket are scoped to the peer that created
//! them.

use std::sync::Arc;
use std::time::Duration;

use rvoip_auth_core::bearer_stub;
use rvoip_core::{Config, Orchestrator};
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::auth;
use rvoip_uctp::payloads::conversation::{
    ConversationCreate, ConversationOpened, ConversationPolicy,
};
use rvoip_uctp::types::MessageType;
use rvoip_websocket::{UctpWsAdapter, UctpWsClient as Client, UctpWsConfig};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use url::Url;

#[tokio::test]
async fn websocket_conversations_are_scoped_to_their_creator() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let server_addr = listener.local_addr().expect("local_addr");
    let orchestrator = Orchestrator::new(Config::default());
    let _adapter = UctpWsAdapter::new(
        UctpWsConfig::new(listener, bearer_stub()).with_orchestrator(Arc::clone(&orchestrator)),
    )
    .await
    .expect("adapter");
    let url = Url::parse(&format!("ws://{server_addr}")).expect("url");
    let alice = Client::connect(&url).await.expect("alice connect");
    let bob = Client::connect(&url).await.expect("bob connect");
    let mut alice_inbound = alice.take_inbound().expect("inbound");
    let mut bob_inbound = bob.take_inbound().expect("inbound");
    conversations_are_scoped_to_their_creator(&alice, &mut alice_inbound, &bob, &mut bob_inbound)
        .await;
}

async fn authenticate(client: &Client, inbound: &mut mpsc::Receiver<UctpEnvelope>) {
    let hello = UctpEnvelope::new(
        MessageType::AuthHello,
        serde_json::to_value(auth::AuthHello {
            device: auth::Device {
                id: "dev_scope".into(),
                kind: "desktop".into(),
                platform: "test".into(),
                sdk_version: "test/0.1".into(),
            },
            auth_methods: vec!["bearer".into()],
            capabilities: serde_json::Value::Object(Default::default()),
        })
        .unwrap(),
    );
    client.send(hello).await.expect("send auth.hello");
    let challenge = next(inbound).await;
    assert_eq!(challenge.msg_type, MessageType::AuthChallenge);
    let response = UctpEnvelope::new(
        MessageType::AuthResponse,
        serde_json::to_value(auth::AuthResponse {
            method: "bearer".into(),
            credential: format!("token-{}", challenge.id),
            actor_token: None,
        })
        .unwrap(),
    )
    .with_in_reply_to(challenge.id);
    client.send(response).await.expect("send auth.response");
    assert_eq!(next(inbound).await.msg_type, MessageType::AuthSession);
}

async fn next(inbound: &mut mpsc::Receiver<UctpEnvelope>) -> UctpEnvelope {
    tokio::time::timeout(Duration::from_secs(5), inbound.recv())
        .await
        .expect("reply timeout")
        .expect("inbound closed")
}

/// Send `request` and collect its replies, up to the one that ends it.
async fn ask(
    client: &Client,
    inbound: &mut mpsc::Receiver<UctpEnvelope>,
    request: UctpEnvelope,
) -> Vec<UctpEnvelope> {
    let id = request.id.clone();
    let lists = request.msg_type == MessageType::ConversationList;
    client.send(request).await.expect("send");
    let mut replies = Vec::new();
    loop {
        let reply = next(inbound).await;
        if reply.in_reply_to.as_deref() != Some(id.as_str()) {
            continue;
        }
        let ends = !(lists && reply.msg_type == MessageType::ConversationOpened);
        replies.push(reply);
        if ends {
            return replies;
        }
    }
}

fn create(tenant_id: &str, cid: Option<&str>) -> UctpEnvelope {
    let envelope = UctpEnvelope::new(
        MessageType::ConversationCreate,
        serde_json::to_value(ConversationCreate {
            tenant_id: tenant_id.into(),
            policy: ConversationPolicy::Persistent,
            idle_close_secs: None,
            metadata: serde_json::json!({}),
            initial_participants: vec![],
        })
        .unwrap(),
    );
    match cid {
        Some(cid) => envelope.with_cid(cid),
        None => envelope,
    }
}

fn list() -> UctpEnvelope {
    UctpEnvelope::new(MessageType::ConversationList, serde_json::json!({}))
}

fn close(cid: &str) -> UctpEnvelope {
    UctpEnvelope::new(MessageType::ConversationClose, serde_json::json!({})).with_cid(cid)
}

fn assert_error(replies: &[UctpEnvelope], code: u16, category: &str, reason: &str) {
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].msg_type, MessageType::Error);
    assert_eq!(replies[0].payload["code"], code);
    assert_eq!(replies[0].payload["category"], category);
    assert_eq!(replies[0].payload["reason"], reason);
}

/// Two peers of one tenant: each reaches only what it created.
async fn conversations_are_scoped_to_their_creator(
    alice: &Client,
    alice_inbound: &mut mpsc::Receiver<UctpEnvelope>,
    bob: &Client,
    bob_inbound: &mut mpsc::Receiver<UctpEnvelope>,
) {
    authenticate(alice, alice_inbound).await;
    authenticate(bob, bob_inbound).await;

    let opened = ask(alice, alice_inbound, create("", None)).await;
    assert_eq!(opened[0].msg_type, MessageType::ConversationOpened);
    let cid = opened[0].cid.clone().expect("cid");
    let payload: ConversationOpened = opened[0].decode_payload().expect("opened");
    assert_eq!(payload.tenant_id, "development", "the peer's own tenant");

    let refused = ask(alice, alice_inbound, create("another-tenant", None)).await;
    assert_error(&refused, 403, "auth", "tenant-mismatch");

    let listed = ask(bob, bob_inbound, list()).await;
    assert_eq!(listed.len(), 1, "only the closing ack");
    assert_eq!(listed[0].msg_type, MessageType::Ack);
    for request in [close(&cid), create("", Some(&cid)), close("conv_missing")] {
        let refused = ask(bob, bob_inbound, request).await;
        assert_error(&refused, 404, "not-found", "unknown-cid");
    }

    let listed = ask(alice, alice_inbound, list()).await;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].msg_type, MessageType::ConversationOpened);
    assert_eq!(listed[0].cid.as_deref(), Some(cid.as_str()));
    let again = ask(alice, alice_inbound, create("", Some(&cid))).await;
    assert_eq!(again[0].msg_type, MessageType::ConversationOpened);
    assert_eq!(again[0].cid.as_deref(), Some(cid.as_str()));
    let closed = ask(alice, alice_inbound, close(&cid)).await;
    assert_eq!(closed[0].msg_type, MessageType::ConversationClosed);
    assert_eq!(closed[0].cid.as_deref(), Some(cid.as_str()));
}
