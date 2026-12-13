//! Coordinator handling of `connection.update` hold/resume
//! (CONVERSATION_PROTOCOL.md §7.4).

use std::time::Duration;

use rvoip_auth_core::bearer_stub;
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::{connection, session::SessionInvite};
use rvoip_uctp::state::{UctpCoordinator, UctpSessionEvent, ENVELOPE_CHANNEL_CAP};
use rvoip_uctp::substrate::connection_update_envelope;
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

#[tokio::test]
async fn peer_hold_and_resume_emit_events_and_ack() {
    let (in_tx, in_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (out_tx, mut out_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (events_tx, mut events_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let _coord = UctpCoordinator::start("quic", in_rx, out_tx, events_tx, bearer_stub());
    drive_auth_handshake(&in_tx, &mut out_rx).await;

    in_tx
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
            .with_cid("conv_h")
            .with_sid("sess_h"),
        )
        .await
        .unwrap();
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
                        id: "strm_h".into(),
                        kind: "audio".into(),
                        direction: "sendrecv".into(),
                        codec_preferences: vec!["opus".into()],
                    }],
                    substrate_setup: serde_json::Value::Null,
                })
                .unwrap(),
            )
            .with_sid("sess_h")
            .with_connid("conn_h"),
        )
        .await
        .unwrap();
    next_event(&mut events_rx, |e| {
        matches!(e, UctpSessionEvent::ConnectionOpened { .. })
    })
    .await;

    let hold = connection_update_envelope("sess_h", "conn_h", "hold");
    let hold_id = hold.id.clone();
    in_tx.send(hold).await.unwrap();
    match next_event(&mut events_rx, |e| {
        matches!(e, UctpSessionEvent::PeerHold { .. })
    })
    .await
    {
        UctpSessionEvent::PeerHold { sid, connid } => {
            assert_eq!(sid.as_str(), "sess_h");
            assert_eq!(connid.as_str(), "conn_h");
        }
        _ => unreachable!(),
    }
    let ack = next_out(&mut out_rx, MessageType::Ack).await;
    assert_eq!(ack.in_reply_to.as_deref(), Some(hold_id.as_str()));
    assert_eq!(ack.connid.as_deref(), Some("conn_h"));

    in_tx
        .send(connection_update_envelope("sess_h", "conn_h", "resume"))
        .await
        .unwrap();
    next_event(&mut events_rx, |e| {
        matches!(e, UctpSessionEvent::PeerResume { .. })
    })
    .await;
    next_out(&mut out_rx, MessageType::Ack).await;

    // Unknown Connections are refused without an event.
    in_tx
        .send(connection_update_envelope("sess_h", "conn_missing", "hold"))
        .await
        .unwrap();
    let error = next_out(&mut out_rx, MessageType::Error).await;
    let payload: rvoip_uctp::payloads::control::Error = error.decode_payload().unwrap();
    assert!(
        payload.code == 404 || payload.code == 403,
        "{}",
        payload.code
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(event) = events_rx.try_recv() {
        assert!(
            !matches!(event, UctpSessionEvent::PeerHold { .. }),
            "no hold event for an unknown connection"
        );
    }
}
