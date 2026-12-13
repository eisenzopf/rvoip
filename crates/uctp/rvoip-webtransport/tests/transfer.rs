//! Call transfer over UCTP webtransport (CONVERSATION_PROTOCOL.md §7.4).
//!
//! * `adapter.transfer` sends `connection.update` with `action = "transfer"`;
//!   a Connection target is attended and names the consult leg it replaces.
//! * Peer `transfer-status` reports surface as `AdapterEvent::TransferStatus`.
//! * A peer transfer request is acked, announced and kept for the app.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rvoip_auth_core::bearer_stub;
use rvoip_core::adapter::{AdapterEvent, ConnectionAdapter, TransferStatus, TransferTarget};
use rvoip_core::ids::ConnectionId;
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::{auth, connection, session::SessionInvite};
use rvoip_uctp::substrate::{
    dispatch_by_alpn, self_signed_for_dev, transfer_envelope, transfer_status_envelope,
    UctpTransferRequest, UctpTransferTarget,
};
use rvoip_uctp::types::MessageType;
use rvoip_webtransport::{UctpWtAdapter, UctpWtClient, UctpWtConfig};
use tokio::sync::mpsc;
use url::Url;

const ALPN_UCTP: &[u8] = b"h3";
const SID: &str = "sess_xfer";
const WIRE_CONNID: &str = "conn_xfer_wire";

fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn server_endpoint(
    addr: SocketAddr,
) -> (
    Arc<quinn::Endpoint>,
    rustls::pki_types::CertificateDer<'static>,
) {
    let (cert_der, key_der) = self_signed_for_dev(&["localhost".into()]).expect("self_signed");
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der.clone()], key_der)
        .expect("server tls");
    tls.alpn_protocols = vec![ALPN_UCTP.to_vec()];
    let endpoint = rvoip_uctp::substrate::make_server_endpoint(
        addr,
        Arc::new(tls),
        quinn::TransportConfig::default(),
    )
    .expect("endpoint");
    (Arc::new(endpoint), cert_der)
}

fn client_endpoint() -> Arc<quinn::Endpoint> {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
    Arc::new(
        quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            None,
            socket,
            Arc::new(quinn::TokioRuntime),
        )
        .expect("client endpoint"),
    )
}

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
    client: &UctpWtClient,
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
                    substrate: "webtransport".into(),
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

#[tokio::test]
async fn transfer_round_trip_over_webtransport() {
    install_crypto_provider();
    let (server_ep, cert_der) = server_endpoint("127.0.0.1:0".parse().unwrap());
    let server_addr = server_ep.local_addr().expect("local_addr");
    let mut alpn = dispatch_by_alpn(Arc::clone(&server_ep), &[ALPN_UCTP]).expect("dispatcher");
    let accept_rx = alpn.take(ALPN_UCTP).expect("h3 channel");
    let adapter = UctpWtAdapter::new(UctpWtConfig::new(
        Arc::clone(&server_ep),
        accept_rx,
        bearer_stub(),
    ))
    .await
    .expect("adapter");
    let mut events = adapter.subscribe_events();

    let client_cfg = rvoip_uctp::substrate::dev_client_config_trusting(&cert_der).expect("cfg");
    let url = Url::parse(&format!("https://localhost:{}/uctp", server_addr.port())).expect("url");
    let client = UctpWtClient::connect(&client_endpoint(), server_addr, &url, Arc::new(client_cfg))
        .await
        .expect("client connect");
    let mut inbound = client.take_inbound().expect("take_inbound");
    let core = bind_one_connection(&client, &mut inbound, &mut events).await;

    // Unknown connections are reported, not silently accepted.
    assert!(adapter
        .transfer(
            ConnectionId::new(),
            TransferTarget::Uri("sip:carol@example.com".into())
        )
        .await
        .is_err());

    // Blind transfer → connection.update { action: "transfer" } on the wire.
    adapter
        .transfer(
            core.clone(),
            TransferTarget::Uri("sip:carol@example.com".into()),
        )
        .await
        .expect("blind transfer");
    let sent = recv_type(&mut inbound, MessageType::ConnectionUpdate).await;
    assert_eq!(sent.sid.as_deref(), Some(SID));
    assert_eq!(sent.connid.as_deref(), Some(WIRE_CONNID));
    let payload: connection::ConnectionUpdate = sent.decode_payload().unwrap();
    assert_eq!(payload.action, "transfer");
    assert_eq!(
        UctpTransferRequest::from_details(&payload.details).unwrap(),
        UctpTransferRequest::blind(UctpTransferTarget::Uri("sip:carol@example.com".into()))
    );

    // Attended transfer names the consult Connection it replaces, by its
    // wire ID when this adapter carries it.
    adapter
        .transfer(core.clone(), TransferTarget::Connection(core.clone()))
        .await
        .expect("attended transfer");
    let sent = recv_type(&mut inbound, MessageType::ConnectionUpdate).await;
    let payload: connection::ConnectionUpdate = sent.decode_payload().unwrap();
    let request = UctpTransferRequest::from_details(&payload.details).unwrap();
    assert!(request.is_attended());
    assert_eq!(request, UctpTransferRequest::attended(WIRE_CONNID));

    // Peer transfer-status reports → ack + TransferStatus adapter events.
    for (code, want) in [
        (202, TransferStatus::Accepted),
        (
            200,
            TransferStatus::Completed {
                status_code: 200,
                reason: "OK".into(),
            },
        ),
    ] {
        let report = transfer_status_envelope(SID, WIRE_CONNID, code, "OK");
        let report_id = report.id.clone();
        client.send(report).await.expect("send transfer-status");
        let ack = recv_type(&mut inbound, MessageType::Ack).await;
        assert_eq!(ack.in_reply_to.as_deref(), Some(report_id.as_str()));
        let event = next_event(&mut events, |event| {
            matches!(event, AdapterEvent::TransferStatus { .. })
        })
        .await;
        let AdapterEvent::TransferStatus {
            connection_id,
            status,
            ..
        } = event
        else {
            unreachable!()
        };
        assert_eq!(connection_id, core);
        assert_eq!(status, want);
    }

    // The final status ended the transfer: a further report is acked but
    // unsolicited, so no event reaches subscribers.
    let stray = transfer_status_envelope(SID, WIRE_CONNID, 200, "OK");
    client
        .send(stray)
        .await
        .expect("send stray transfer-status");
    recv_type(&mut inbound, MessageType::Ack).await;
    let quiet = tokio::time::timeout(std::time::Duration::from_millis(300), async {
        loop {
            match events.recv().await {
                Some(AdapterEvent::TransferStatus { .. }) => break true,
                Some(_) => continue,
                None => break false,
            }
        }
    })
    .await;
    assert!(
        !matches!(quiet, Ok(true)),
        "an unsolicited transfer-status reached subscribers"
    );

    // An attended transfer to a consult leg this adapter does not carry is
    // refused instead of leaking a core ID to the peer.
    assert!(matches!(
        adapter
            .transfer(
                core.clone(),
                TransferTarget::Connection(ConnectionId::new())
            )
            .await,
        Err(rvoip_core::error::RvoipError::ConnectionNotFound(_))
    ));

    // A peer transfer request → ack + native event; the request is kept
    // until the application takes it.
    let asked = UctpTransferRequest::blind(UctpTransferTarget::Uri("sip:dave@example.com".into()));
    client
        .send(transfer_envelope(SID, WIRE_CONNID, &asked))
        .await
        .expect("send peer transfer");
    recv_type(&mut inbound, MessageType::Ack).await;
    next_event(&mut events, |event| {
        matches!(event, AdapterEvent::Native { kind: "uctp.transfer_requested", detail } if *detail == core.to_string())
    })
    .await;
    assert_eq!(adapter.take_transfer_request(&core), Some(asked));
    assert_eq!(adapter.take_transfer_request(&core), None);
}
