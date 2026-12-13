//! Coordinator handling of `session.reject` (CONVERSATION_PROTOCOL.md §7.2).

use std::time::Duration;

use rvoip_auth_core::bearer_stub;
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::{connection, session::SessionInvite, session::SessionReject};
use rvoip_uctp::state::{UctpCoordinator, UctpSessionEvent, ENVELOPE_CHANNEL_CAP};
use rvoip_uctp::types::MessageType;
use tokio::sync::mpsc;

mod common;
use common::drive_auth_handshake;

async fn next_event<F>(
    events: &mut mpsc::Receiver<UctpSessionEvent>,
    mut want: F,
) -> UctpSessionEvent
where
    F: FnMut(&UctpSessionEvent) -> bool,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.expect("events closed");
            if want(&event) {
                break event;
            }
        }
    })
    .await
    .expect("event timeout")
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

fn invite(sid: &str) -> UctpEnvelope {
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
    .with_cid("conv_r")
    .with_sid(sid)
}

fn reject(sid: &str) -> UctpEnvelope {
    UctpEnvelope::new(
        MessageType::SessionReject,
        serde_json::to_value(SessionReject {
            by: "part_alice".into(),
            reason_code: 603,
            reason: "decline".into(),
        })
        .unwrap(),
    )
    .with_sid(sid)
}

#[tokio::test]
async fn session_reject_ends_pending_session_and_refuses_answered_or_unknown() {
    let (in_tx, in_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (out_tx, mut out_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (events_tx, mut events_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let coord = UctpCoordinator::start("quic", in_rx, out_tx, events_tx, bearer_stub());
    drive_auth_handshake(&in_tx, &mut out_rx).await;

    // Pending Session → SessionEnded { reason: "rejected" }, state removed.
    in_tx.send(invite("sess_r")).await.unwrap();
    next_event(&mut events_rx, |e| {
        matches!(e, UctpSessionEvent::InboundInvite { .. })
    })
    .await;
    assert_eq!(coord.resource_snapshot().sessions, 1);
    in_tx.send(reject("sess_r")).await.unwrap();
    match next_event(&mut events_rx, |e| {
        matches!(e, UctpSessionEvent::SessionEnded { .. })
    })
    .await
    {
        UctpSessionEvent::SessionEnded { sid, reason } => {
            assert_eq!(sid.as_str(), "sess_r");
            assert_eq!(reason, "rejected");
        }
        _ => unreachable!(),
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(coord.resource_snapshot().sessions, 0);

    // Unknown Session → 404.
    in_tx.send(reject("sess_missing")).await.unwrap();
    let error = next_out(&mut out_rx, MessageType::Error).await;
    let payload: rvoip_uctp::payloads::control::Error = error.decode_payload().unwrap();
    assert_eq!(payload.code, 404);

    // Answered Session → 409, Session kept.
    in_tx.send(invite("sess_a")).await.unwrap();
    next_event(&mut events_rx, |e| {
        matches!(e, UctpSessionEvent::InboundInvite { .. })
    })
    .await;
    in_tx
        .send(
            UctpEnvelope::new(
                MessageType::ConnectionOffer,
                serde_json::to_value(connection::ConnectionOffer {
                    by_participant: "part_alice".into(),
                    substrate: "quic".into(),
                    capabilities: serde_json::json!({}),
                    streams_offered: vec![connection::StreamOffer {
                        id: "strm_a".into(),
                        kind: "audio".into(),
                        direction: "sendrecv".into(),
                        codec_preferences: vec!["opus".into()],
                    }],
                    substrate_setup: serde_json::Value::Null,
                })
                .unwrap(),
            )
            .with_sid("sess_a")
            .with_connid("conn_a"),
        )
        .await
        .unwrap();
    in_tx
        .send(
            UctpEnvelope::new(MessageType::ConnectionReady, serde_json::json!({}))
                .with_sid("sess_a")
                .with_connid("conn_a"),
        )
        .await
        .unwrap();
    next_event(&mut events_rx, |e| {
        matches!(e, UctpSessionEvent::ConnectionConnected { .. })
    })
    .await;
    in_tx.send(reject("sess_a")).await.unwrap();
    let error = next_out(&mut out_rx, MessageType::Error).await;
    let payload: rvoip_uctp::payloads::control::Error = error.decode_payload().unwrap();
    assert_eq!(payload.code, 409);
    assert_eq!(payload.reason, "session-not-pending");
    assert_eq!(coord.resource_snapshot().sessions, 1);
}
