//! `auth.keepalive` and reachability over WebSocket
//! (CONVERSATION_PROTOCOL.md §5.2).

use std::time::Duration;

use rvoip_auth_core::bearer_stub;
use rvoip_core::adapter::{AdapterEvent, ConnectionAdapter};
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::auth;
use rvoip_uctp::state::UctpCoordinatorCaps;
use rvoip_uctp::types::MessageType;
use rvoip_websocket::{UctpWsAdapter, UctpWsClient, UctpWsConfig};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use url::Url;

async fn recv_type(inbound: &mut mpsc::Receiver<UctpEnvelope>, ty: MessageType) -> UctpEnvelope {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let envelope = inbound.recv().await.expect("client inbound closed");
            if envelope.msg_type == ty {
                break envelope;
            }
        }
    })
    .await
    .expect("timed out waiting for envelope")
}

async fn next_event<F>(events: &mut mpsc::Receiver<AdapterEvent>, mut want: F) -> AdapterEvent
where
    F: FnMut(&AdapterEvent) -> bool,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.expect("adapter events closed");
            if want(&event) {
                break event;
            }
        }
    })
    .await
    .expect("timed out waiting for adapter event")
}

/// Run the bearer handshake and return the issued session token.
async fn authenticate(client: &UctpWsClient, inbound: &mut mpsc::Receiver<UctpEnvelope>) -> String {
    client
        .send(UctpEnvelope::new(
            MessageType::AuthHello,
            serde_json::to_value(auth::AuthHello {
                device: auth::Device {
                    id: "dev_keepalive".into(),
                    kind: "desktop".into(),
                    platform: "test".into(),
                    sdk_version: "test/0.1".into(),
                },
                auth_methods: vec!["bearer".into()],
                capabilities: serde_json::json!({}),
            })
            .unwrap(),
        ))
        .await
        .expect("send hello");
    let challenge = recv_type(inbound, MessageType::AuthChallenge).await;
    client
        .send(
            UctpEnvelope::new(
                MessageType::AuthResponse,
                serde_json::to_value(auth::AuthResponse {
                    method: "bearer".into(),
                    credential: "test-token".into(),
                    actor_token: None,
                })
                .unwrap(),
            )
            .with_in_reply_to(challenge.id),
        )
        .await
        .expect("send response");
    recv_type(inbound, MessageType::AuthSession)
        .await
        .decode_payload::<auth::AuthSession>()
        .expect("auth.session")
        .session_token
}

fn keepalive(token: &str) -> UctpEnvelope {
    UctpEnvelope::new(
        MessageType::AuthKeepalive,
        serde_json::to_value(auth::AuthKeepalive {
            session_token: token.into(),
        })
        .unwrap(),
    )
}

/// Match a `uctp.reachability` event in the given state that names the
/// authenticated peer.
fn reachability(reachable: bool) -> impl FnMut(&AdapterEvent) -> bool {
    move |event| match event {
        AdapterEvent::Native {
            kind: "uctp.reachability",
            detail,
        } => {
            let detail: serde_json::Value = serde_json::from_str(detail).expect("json detail");
            detail["reachable"] == serde_json::json!(reachable)
                && detail["participant_id"].is_string()
                && detail["connection_ids"].is_array()
        }
        _ => false,
    }
}

#[tokio::test]
async fn keepalive_is_acked_and_reachability_is_reported_over_websocket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let server_addr = listener.local_addr().expect("local_addr");
    let adapter = UctpWsAdapter::new(
        UctpWsConfig::new(listener, bearer_stub()).with_coordinator_caps(
            UctpCoordinatorCaps::default().with_keepalive_idle_timeout(Duration::from_millis(150)),
        ),
    )
    .await
    .expect("adapter");
    let mut events = adapter.subscribe_events();
    let url = Url::parse(&format!("ws://{server_addr}")).expect("url");
    let client = UctpWsClient::connect(&url).await.expect("client connect");
    let mut inbound = client.take_inbound().expect("take_inbound");
    let token = authenticate(&client, &mut inbound).await;

    let envelope = keepalive(&token);
    let id = envelope.id.clone();
    client.send(envelope).await.expect("send keepalive");
    let ack = recv_type(&mut inbound, MessageType::Ack).await;
    assert_eq!(ack.in_reply_to.as_deref(), Some(id.as_str()));

    client
        .send(keepalive("tok_wrong"))
        .await
        .expect("send bad keepalive");
    let error = recv_type(&mut inbound, MessageType::Error).await;
    let payload: rvoip_uctp::payloads::control::Error = error.decode_payload().unwrap();
    assert_eq!(payload.code, 401);

    next_event(&mut events, reachability(false)).await;
    client
        .send(keepalive(&token))
        .await
        .expect("send keepalive");
    next_event(&mut events, reachability(true)).await;
}
