//! Coordinator handling of `connection.update` transfer and transfer-status
//! (CONVERSATION_PROTOCOL.md §7.4).

use std::time::Duration;

use rvoip_auth_core::bearer_stub;
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::{connection, session::SessionInvite};
use rvoip_uctp::state::{UctpCoordinator, UctpSessionEvent, ENVELOPE_CHANNEL_CAP};
use rvoip_uctp::substrate::{
    transfer_envelope, transfer_status_envelope, UctpTransferRequest, UctpTransferTarget,
};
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

async fn open_connection() -> (
    mpsc::Sender<UctpEnvelope>,
    mpsc::Receiver<UctpEnvelope>,
    mpsc::Receiver<UctpSessionEvent>,
    std::sync::Arc<UctpCoordinator>,
) {
    let (in_tx, in_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (out_tx, mut out_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (events_tx, mut events_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let coord = UctpCoordinator::start("quic", in_rx, out_tx, events_tx, bearer_stub());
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
            .with_cid("conv_t")
            .with_sid("sess_t"),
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
                        id: "strm_t".into(),
                        kind: "audio".into(),
                        direction: "sendrecv".into(),
                        codec_preferences: vec!["opus".into()],
                    }],
                    substrate_setup: serde_json::Value::Null,
                })
                .unwrap(),
            )
            .with_sid("sess_t")
            .with_connid("conn_t"),
        )
        .await
        .unwrap();
    next_event(&mut events_rx, |e| {
        matches!(e, UctpSessionEvent::ConnectionOpened { .. })
    })
    .await;

    (in_tx, out_rx, events_rx, coord)
}

#[tokio::test]
async fn peer_transfer_requests_emit_events_and_ack() {
    let (in_tx, mut out_rx, mut events_rx, _coord) = open_connection().await;

    for request in [
        UctpTransferRequest::blind(UctpTransferTarget::Uri("sip:carol@example.com".into())),
        UctpTransferRequest::blind(UctpTransferTarget::Session("sess_other".into())),
        UctpTransferRequest::attended("conn_consult"),
    ] {
        let envelope = transfer_envelope("sess_t", "conn_t", &request);
        let id = envelope.id.clone();
        in_tx.send(envelope).await.unwrap();
        match next_event(&mut events_rx, |e| {
            matches!(e, UctpSessionEvent::PeerTransferRequested { .. })
        })
        .await
        {
            UctpSessionEvent::PeerTransferRequested {
                sid,
                connid,
                request: got,
            } => {
                assert_eq!(sid.as_str(), "sess_t");
                assert_eq!(connid.as_str(), "conn_t");
                assert_eq!(got, request);
            }
            _ => unreachable!(),
        }
        let ack = next_out(&mut out_rx, MessageType::Ack).await;
        assert_eq!(ack.in_reply_to.as_deref(), Some(id.as_str()));
    }
}

#[tokio::test]
async fn invalid_transfer_target_is_refused() {
    let (in_tx, mut out_rx, mut events_rx, _coord) = open_connection().await;
    let bad = UctpEnvelope::new(
        MessageType::ConnectionUpdate,
        serde_json::to_value(connection::ConnectionUpdate {
            action: "transfer".into(),
            streams: Vec::new(),
            codec_preferences: Vec::new(),
            details: serde_json::json!({ "target": { "uri": "sip:a" }, "replaces": "conn_x" }),
        })
        .unwrap(),
    )
    .with_sid("sess_t")
    .with_connid("conn_t");
    in_tx.send(bad).await.unwrap();
    let error = next_out(&mut out_rx, MessageType::Error).await;
    let payload: rvoip_uctp::payloads::control::Error = error.decode_payload().unwrap();
    assert_eq!(payload.code, 400);
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(event) = events_rx.try_recv() {
        assert!(!matches!(
            event,
            UctpSessionEvent::PeerTransferRequested { .. }
        ));
    }
}

#[tokio::test]
async fn transfer_status_reports_emit_events() {
    let (in_tx, mut out_rx, mut events_rx, _coord) = open_connection().await;
    in_tx
        .send(transfer_status_envelope("sess_t", "conn_t", 200, "OK"))
        .await
        .unwrap();
    match next_event(&mut events_rx, |e| {
        matches!(e, UctpSessionEvent::PeerTransferStatus { .. })
    })
    .await
    {
        UctpSessionEvent::PeerTransferStatus {
            status_code,
            reason,
            ..
        } => {
            assert_eq!(status_code, 200);
            assert_eq!(reason, "OK");
        }
        _ => unreachable!(),
    }
    next_out(&mut out_rx, MessageType::Ack).await;

    in_tx
        .send(transfer_status_envelope("sess_t", "conn_t", 42, "bad"))
        .await
        .unwrap();
    let error = next_out(&mut out_rx, MessageType::Error).await;
    let payload: rvoip_uctp::payloads::control::Error = error.decode_payload().unwrap();
    assert_eq!(payload.code, 400);
}
