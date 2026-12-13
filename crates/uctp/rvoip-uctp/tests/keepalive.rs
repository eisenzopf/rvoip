//! `auth.keepalive` and peer reachability (CONVERSATION_PROTOCOL.md §5.2).

use std::sync::Arc;
use std::time::Duration;

use rvoip_auth_core::bearer_stub;
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::auth;
use rvoip_uctp::state::{
    UctpCoordinator, UctpCoordinatorCaps, UctpSessionEvent, ENVELOPE_CHANNEL_CAP,
};
use rvoip_uctp::types::MessageType;
use tokio::sync::mpsc;

struct Peer {
    coord: Arc<UctpCoordinator>,
    in_tx: mpsc::Sender<UctpEnvelope>,
    out_rx: mpsc::Receiver<UctpEnvelope>,
    events_rx: mpsc::Receiver<UctpSessionEvent>,
    token: String,
}

async fn next_out(out: &mut mpsc::Receiver<UctpEnvelope>, ty: MessageType) -> UctpEnvelope {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let envelope = out.recv().await.expect("out closed");
            if envelope.msg_type == ty {
                break envelope;
            }
        }
    })
    .await
    .expect("envelope timeout")
}

async fn next_reachability(events: &mut mpsc::Receiver<UctpSessionEvent>) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let UctpSessionEvent::ReachabilityChanged { reachable, .. } =
                events.recv().await.expect("events closed")
            {
                break reachable;
            }
        }
    })
    .await
    .expect("reachability event timeout")
}

/// Authenticate and return the issued session token.
async fn authenticated_peer(caps: UctpCoordinatorCaps) -> Peer {
    let (in_tx, in_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (out_tx, mut out_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (events_tx, events_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let coord = UctpCoordinator::start_full_with_caps(
        "quic",
        in_rx,
        out_tx,
        events_tx,
        bearer_stub(),
        Arc::new(rvoip_uctp::state::default_v0_descriptor()),
        rvoip_uctp::state::rejecting_handler(),
        caps,
    );
    assert!(coord.last_seen().is_none());
    in_tx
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
        .unwrap();
    let challenge = next_out(&mut out_rx, MessageType::AuthChallenge).await;
    in_tx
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
        .unwrap();
    let session: auth::AuthSession = next_out(&mut out_rx, MessageType::AuthSession)
        .await
        .decode_payload()
        .unwrap();
    assert!(!session.session_token.is_empty());
    Peer {
        coord,
        in_tx,
        out_rx,
        events_rx,
        token: session.session_token,
    }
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

#[tokio::test]
async fn keepalive_with_issued_token_is_acked_and_refreshes_last_seen() {
    let mut peer = authenticated_peer(UctpCoordinatorCaps::default()).await;
    let after_auth = peer.coord.last_seen().expect("auth counts as seen");

    tokio::time::sleep(Duration::from_millis(20)).await;
    let envelope = keepalive(&peer.token);
    let id = envelope.id.clone();
    peer.in_tx.send(envelope).await.unwrap();
    let ack = next_out(&mut peer.out_rx, MessageType::Ack).await;
    assert_eq!(ack.in_reply_to.as_deref(), Some(id.as_str()));
    assert!(peer.coord.last_seen().unwrap() > after_auth);
}

#[tokio::test]
async fn keepalive_with_wrong_token_is_refused_and_not_counted() {
    let mut peer = authenticated_peer(UctpCoordinatorCaps::default()).await;
    let before = peer.coord.last_seen().unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    for token in [
        "tok_not_issued".to_string(),
        String::new(),
        format!("{}x", peer.token),
    ] {
        peer.in_tx.send(keepalive(&token)).await.unwrap();
        let error = next_out(&mut peer.out_rx, MessageType::Error).await;
        let payload: rvoip_uctp::payloads::control::Error = error.decode_payload().unwrap();
        assert_eq!(payload.code, 401);
        assert_eq!(payload.reason, "invalid-session-token");
    }
    assert_eq!(peer.coord.last_seen().unwrap(), before);
}

#[tokio::test]
async fn keepalive_before_auth_is_refused() {
    let (in_tx, in_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (out_tx, mut out_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (events_tx, _events_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let coord = UctpCoordinator::start("quic", in_rx, out_tx, events_tx, bearer_stub());
    in_tx.send(keepalive("tok_anything")).await.unwrap();
    let error = next_out(&mut out_rx, MessageType::Error).await;
    let payload: rvoip_uctp::payloads::control::Error = error.decode_payload().unwrap();
    assert_eq!(payload.code, 401);
    assert!(coord.last_seen().is_none());
}

#[tokio::test]
async fn idle_timeout_reports_unreachable_then_reachable() {
    let mut peer = authenticated_peer(
        UctpCoordinatorCaps::default().with_keepalive_idle_timeout(Duration::from_millis(100)),
    )
    .await;
    assert!(!next_reachability(&mut peer.events_rx).await);

    peer.in_tx.send(keepalive(&peer.token)).await.unwrap();
    assert!(next_reachability(&mut peer.events_rx).await);
    next_out(&mut peer.out_rx, MessageType::Ack).await;

    // Any authenticated envelope counts as a sign of life too.
    assert!(!next_reachability(&mut peer.events_rx).await);
    peer.in_tx
        .send(
            UctpEnvelope::new(MessageType::ConversationList, serde_json::json!({}))
                .with_cid("conv_any"),
        )
        .await
        .unwrap();
    assert!(next_reachability(&mut peer.events_rx).await);
}

#[tokio::test]
async fn no_reachability_events_without_idle_timeout() {
    let mut peer = authenticated_peer(UctpCoordinatorCaps::default()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(event) = peer.events_rx.try_recv() {
        assert!(
            !matches!(event, UctpSessionEvent::ReachabilityChanged { .. }),
            "the default must not report reachability"
        );
    }
}

/// Acks every command of one application profile.
struct AckProfile;

#[async_trait::async_trait]
impl rvoip_uctp::application::ApplicationHandler for AckProfile {
    fn profile(&self) -> &'static str {
        "example/control-v1"
    }

    async fn handle(
        &self,
        _context: rvoip_uctp::application::ApplicationContext,
        _request: UctpEnvelope,
    ) -> Result<UctpEnvelope, rvoip_uctp::application::ApplicationError> {
        Ok(UctpEnvelope::new(MessageType::Ack, serde_json::json!({})))
    }
}

#[tokio::test]
async fn application_profile_traffic_keeps_the_peer_reachable() {
    let mut peer = authenticated_peer(
        UctpCoordinatorCaps::default().with_keepalive_idle_timeout(Duration::from_millis(200)),
    )
    .await;
    peer.coord.set_application_handler(Arc::new(AckProfile));

    // Profile commands only, no keepalive: well past the idle timeout.
    for _ in 0..12 {
        let mut command = UctpEnvelope::new(
            MessageType::MessageSend,
            serde_json::json!({ "profile": "example/control-v1", "body": "ping" }),
        );
        command.cid = Some("conv_profile".into());
        peer.in_tx.send(command).await.unwrap();
        next_out(&mut peer.out_rx, MessageType::Ack).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    while let Ok(event) = peer.events_rx.try_recv() {
        assert!(
            !matches!(
                event,
                UctpSessionEvent::ReachabilityChanged {
                    reachable: false,
                    ..
                }
            ),
            "an active profile peer was reported unreachable"
        );
    }

    // Once the traffic stops, the idle timeout still applies and the event
    // names the peer.
    let lost = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let UctpSessionEvent::ReachabilityChanged {
                reachable: false,
                participant_id,
                ..
            } = peer.events_rx.recv().await.expect("events closed")
            {
                break participant_id;
            }
        }
    })
    .await
    .expect("unreachable event");
    assert!(lost.is_some());
}

/// Without the idle check, ordinary envelopes are not timestamped: the
/// per-message path does no clock read or lock for reachability.
#[tokio::test]
async fn ordinary_envelopes_are_not_tracked_without_the_idle_check() {
    let mut peer = authenticated_peer(UctpCoordinatorCaps::default()).await;
    peer.coord.set_application_handler(Arc::new(AckProfile));
    let after_auth = peer.coord.last_seen().expect("auth counts as seen");
    tokio::time::sleep(Duration::from_millis(20)).await;

    let mut command = UctpEnvelope::new(
        MessageType::MessageSend,
        serde_json::json!({ "profile": "example/control-v1", "body": "ping" }),
    );
    command.cid = Some("conv_profile".into());
    peer.in_tx.send(command).await.unwrap();
    next_out(&mut peer.out_rx, MessageType::Ack).await;
    assert_eq!(peer.coord.last_seen(), Some(after_auth));

    // A valid keepalive still refreshes it.
    peer.in_tx.send(keepalive(&peer.token)).await.unwrap();
    next_out(&mut peer.out_rx, MessageType::Ack).await;
    assert!(peer.coord.last_seen().unwrap() > after_auth);
}
