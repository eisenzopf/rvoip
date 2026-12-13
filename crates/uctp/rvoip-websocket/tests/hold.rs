//! Hold and resume over WebSocket (CONVERSATION_PROTOCOL.md §7.4).
//!
//! * `adapter.hold` / `adapter.resume` send `connection.update` with the
//!   matching action on the bound route.
//! * A peer `connection.update` hold/resume is acked and surfaces as a
//!   `uctp.peer_hold` / `uctp.peer_resume` native adapter event.

use std::time::Duration;

use rvoip_auth_core::bearer_stub;
use rvoip_core::adapter::{AdapterEvent, ConnectionAdapter};
use rvoip_core::ids::ConnectionId;
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::{auth, connection, session::SessionInvite};
use rvoip_uctp::types::MessageType;
use rvoip_websocket::{UctpWsAdapter, UctpWsClient, UctpWsConfig};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use url::Url;

const SID: &str = "sess_hold";
const WIRE_CONNID: &str = "conn_hold_wire";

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

/// Authenticate, invite and bind one Connection. Returns the core
/// Connection ID the adapter assigned.
async fn bind_one_connection(
    client: &UctpWsClient,
    inbound: &mut mpsc::Receiver<UctpEnvelope>,
    events: &mut mpsc::Receiver<AdapterEvent>,
) -> ConnectionId {
    client
        .send(UctpEnvelope::new(
            MessageType::AuthHello,
            serde_json::to_value(auth::AuthHello {
                device: auth::Device {
                    id: "dev_hold".into(),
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
    recv_type(inbound, MessageType::AuthSession).await;

    client
        .send(
            UctpEnvelope::new(
                MessageType::SessionInvite,
                serde_json::to_value(SessionInvite {
                    from: "part_alice".into(),
                    to: vec!["part_bob".into()],
                    medium: "voice".into(),
                    intent: "synchronous-engagement".into(),
                    capabilities_offer: serde_json::json!({}),
                })
                .unwrap(),
            )
            .with_cid("conv_hold")
            .with_sid(SID),
        )
        .await
        .expect("send invite");
    let core = match next_event(events, |event| {
        matches!(event, AdapterEvent::InboundConnection { .. })
    })
    .await
    {
        AdapterEvent::InboundConnection { connection } => connection.id,
        _ => unreachable!(),
    };

    client
        .send(
            UctpEnvelope::new(
                MessageType::ConnectionOffer,
                serde_json::to_value(connection::ConnectionOffer {
                    by_participant: "part_alice".into(),
                    substrate: "websocket+webrtc".into(),
                    capabilities: serde_json::json!({}),
                    streams_offered: vec![connection::StreamOffer {
                        id: "strm_hold_audio".into(),
                        kind: "audio".into(),
                        direction: "sendrecv".into(),
                        codec_preferences: vec!["opus".into()],
                    }],
                    substrate_setup: serde_json::Value::Null,
                })
                .unwrap(),
            )
            .with_sid(SID)
            .with_connid(WIRE_CONNID),
        )
        .await
        .expect("send offer");
    next_event(events, |event| {
        matches!(event, AdapterEvent::Native { kind: "uctp.connection_bound", detail } if detail == WIRE_CONNID)
    })
    .await;
    core
}

fn update(action: &str) -> UctpEnvelope {
    rvoip_uctp::substrate::connection_update_envelope(SID, WIRE_CONNID, action)
}

#[tokio::test]
async fn hold_resume_round_trip_over_websocket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let server_addr = listener.local_addr().expect("local_addr");
    let adapter = UctpWsAdapter::new(UctpWsConfig::new(listener, bearer_stub()))
        .await
        .expect("adapter");
    let mut events = adapter.subscribe_events();
    let url = Url::parse(&format!("ws://{server_addr}")).expect("url");
    let client = UctpWsClient::connect(&url).await.expect("client connect");
    let mut inbound = client.take_inbound().expect("take_inbound");
    let core = bind_one_connection(&client, &mut inbound, &mut events).await;

    // Unknown connections are reported, not silently accepted.
    assert!(adapter.hold(ConnectionId::new()).await.is_err());
    assert_eq!(adapter.is_held(&core), Some(false));

    // Local hold → connection.update { action: "hold" } on the wire.
    adapter.hold(core.clone()).await.expect("hold");
    let held = recv_type(&mut inbound, MessageType::ConnectionUpdate).await;
    assert_eq!(held.sid.as_deref(), Some(SID));
    assert_eq!(held.connid.as_deref(), Some(WIRE_CONNID));
    let payload: connection::ConnectionUpdate = held.decode_payload().unwrap();
    assert_eq!(payload.action, "hold");
    assert_eq!(adapter.is_held(&core), Some(true));

    adapter.resume(core.clone()).await.expect("resume");
    let resumed = recv_type(&mut inbound, MessageType::ConnectionUpdate).await;
    let payload: connection::ConnectionUpdate = resumed.decode_payload().unwrap();
    assert_eq!(payload.action, "resume");
    assert_eq!(adapter.is_held(&core), Some(false));

    // Peer hold → ack on the wire + native adapter event.
    let peer_hold = update("hold");
    let peer_hold_id = peer_hold.id.clone();
    client.send(peer_hold).await.expect("send peer hold");
    let ack = recv_type(&mut inbound, MessageType::Ack).await;
    assert_eq!(ack.in_reply_to.as_deref(), Some(peer_hold_id.as_str()));
    let event = next_event(&mut events, |event| {
        matches!(
            event,
            AdapterEvent::Native {
                kind: "uctp.peer_hold",
                ..
            }
        )
    })
    .await;
    let AdapterEvent::Native { detail, .. } = event else {
        unreachable!()
    };
    assert_eq!(detail, core.to_string());
    assert_eq!(adapter.is_held(&core), Some(true));

    client
        .send(update("resume"))
        .await
        .expect("send peer resume");
    recv_type(&mut inbound, MessageType::Ack).await;
    next_event(&mut events, |event| {
        matches!(event, AdapterEvent::Native { kind: "uctp.peer_resume", detail } if *detail == core.to_string())
    })
    .await;
    assert_eq!(adapter.is_held(&core), Some(false));

    // Other connection.update actions keep their plain ack.
    client.send(update("mute")).await.expect("send mute");
    recv_type(&mut inbound, MessageType::Ack).await;
}
