//! End-to-end call control between `rvoip-client` and an `rvoip-quic`
//! server adapter: state model, accept, DTMF, hold/resume in both
//! directions, mute, end and reject.

#![cfg(feature = "uctp")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use rvoip_client::{
    CallTarget, Client, ClientOptions, ClientState, Credential, InboundEvent, SessionMedium,
    SessionState,
};
use rvoip_core::adapter::{AdapterEvent, ConnectionAdapter};
use rvoip_core::ids::ConnectionId;
use rvoip_quic::{UctpQuicAdapter, UctpQuicConfig};
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::types::MessageType;
use tokio::sync::{mpsc, watch};

const ALPN: &[u8] = rvoip_uctp::UCTP_RAW_QUIC_ALPN_BYTES;

fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn server_endpoint() -> (
    Arc<quinn::Endpoint>,
    rustls::pki_types::CertificateDer<'static>,
) {
    let (cert_der, key_der) =
        rvoip_uctp::substrate::self_signed_for_dev(&["localhost".into()]).expect("self_signed");
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der.clone()], key_der)
        .expect("server tls");
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let endpoint = rvoip_uctp::substrate::make_server_endpoint(
        "127.0.0.1:0".parse().unwrap(),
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

async fn connect_client(
    server_addr: SocketAddr,
    cert_der: &rustls::pki_types::CertificateDer<'static>,
) -> Client {
    let client_cfg =
        rvoip_uctp::substrate::dev_client_config_trusting(cert_der).expect("client cfg");
    Client::connect_with_options(
        &format!("uctp+quic://{server_addr}"),
        Credential::Bearer("test-token".into()),
        ClientOptions {
            quic_endpoint: Some(client_endpoint()),
            quic_client_config: Some(Arc::new(client_cfg)),
            server_name: Some("localhost".into()),
            ..ClientOptions::default()
        },
    )
    .await
    .expect("connect")
}

async fn quic_server() -> (
    Arc<UctpQuicAdapter>,
    SocketAddr,
    rustls::pki_types::CertificateDer<'static>,
) {
    install_crypto_provider();
    let (server_ep, cert_der) = server_endpoint();
    let server_addr = server_ep.local_addr().expect("local_addr");
    let mut routes = rvoip_uctp::substrate::dispatch_by_alpn(Arc::clone(&server_ep), &[ALPN])
        .expect("dispatcher");
    let accept_rx = routes.take(ALPN).expect("alpn channel");
    let adapter = UctpQuicAdapter::new(UctpQuicConfig::new(
        server_ep,
        accept_rx,
        rvoip_auth_core::bearer_stub(),
    ))
    .await
    .expect("adapter");
    (adapter, server_addr, cert_der)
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
    .expect("adapter event timeout")
}

async fn wait_state<T: Clone + PartialEq + std::fmt::Debug>(rx: &mut watch::Receiver<T>, want: T) {
    let waited = tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|state| *state == want))
        .await
        .map(|result| result.is_ok());
    assert_eq!(
        waited,
        Ok(true),
        "timed out waiting for {want:?}, at {:?}",
        *rx.borrow()
    );
}

#[tokio::test]
async fn call_control_round_trip_against_quic_server() {
    let (adapter, server_addr, cert_der) = quic_server().await;
    let mut events = adapter.subscribe_events();
    let client = connect_client(server_addr, &cert_der).await;
    assert_eq!(*client.state().borrow(), ClientState::Connected);

    let session = client
        .call(
            CallTarget::Participant("part_bob".into()),
            SessionMedium::Voice,
        )
        .await
        .expect("call");
    let mut state = session.state();
    assert_eq!(*state.borrow(), SessionState::Calling);
    let wire_connid = session.connection_id().expect("wire connid").to_string();

    let core: ConnectionId = match next_event(&mut events, |e| {
        matches!(e, AdapterEvent::InboundConnection { .. })
    })
    .await
    {
        AdapterEvent::InboundConnection { connection } => connection.id,
        _ => unreachable!(),
    };
    next_event(&mut events, |e| {
        matches!(e, AdapterEvent::Native { kind: "uctp.connection_bound", detail } if *detail == wire_connid)
    })
    .await;

    // Server accepts → client Active.
    adapter.accept(core.clone()).await.expect("server accept");
    wait_state(&mut state, SessionState::Active).await;

    // DTMF reaches the server as a typed adapter event.
    session.send_dtmf("12#").await.expect("dtmf");
    match next_event(&mut events, |e| matches!(e, AdapterEvent::Dtmf { .. })).await {
        AdapterEvent::Dtmf {
            connection_id,
            digits,
            duration_ms,
        } => {
            assert_eq!(connection_id, core);
            assert_eq!(digits, "12#");
            assert_eq!(duration_ms, 100);
        }
        _ => unreachable!(),
    }
    assert!(session.send_dtmf("").await.is_err());
    assert!(session.send_dtmf("12x").await.is_err());

    // Client hold/resume → peer hold on the server.
    session.hold().await.expect("hold");
    assert_eq!(*state.borrow(), SessionState::Held);
    next_event(&mut events, |e| {
        matches!(e, AdapterEvent::Native { kind: "uctp.peer_hold", detail } if *detail == core.to_string())
    })
    .await;
    assert_eq!(adapter.is_held(&core), Some(true));
    session.resume().await.expect("resume");
    assert_eq!(*state.borrow(), SessionState::Active);
    next_event(&mut events, |e| {
        matches!(
            e,
            AdapterEvent::Native {
                kind: "uctp.peer_resume",
                ..
            }
        )
    })
    .await;
    assert_eq!(adapter.is_held(&core), Some(false));

    // Mute closes the local send gate; the server acks it.
    session.mute().await.expect("mute");
    assert!(session.is_muted());
    session.unmute().await.expect("unmute");
    assert!(!session.is_muted());

    // Server hold/resume → client sees the peer hold.
    adapter.hold(core.clone()).await.expect("server hold");
    wait_state(&mut state, SessionState::HeldByPeer).await;
    adapter.resume(core.clone()).await.expect("server resume");
    wait_state(&mut state, SessionState::Active).await;

    session.end().await.expect("end");
    assert_eq!(*state.borrow(), SessionState::Ended);
    next_event(
        &mut events,
        |e| matches!(e, AdapterEvent::Ended { connection_id, .. } if *connection_id == core),
    )
    .await;
}

#[tokio::test]
async fn server_end_and_client_close_update_state() {
    let (adapter, server_addr, cert_der) = quic_server().await;
    let mut events = adapter.subscribe_events();
    let client = connect_client(server_addr, &cert_der).await;
    let mut client_state = client.state();
    let session = client
        .call(
            CallTarget::Participant("part_bob".into()),
            SessionMedium::Voice,
        )
        .await
        .expect("call");
    let mut state = session.state();
    let core = match next_event(&mut events, |e| {
        matches!(e, AdapterEvent::InboundConnection { .. })
    })
    .await
    {
        AdapterEvent::InboundConnection { connection } => connection.id,
        _ => unreachable!(),
    };
    adapter
        .end(core, rvoip_core::adapter::EndReason::Normal)
        .await
        .expect("server end");
    wait_state(&mut state, SessionState::Ended).await;
    // Call control on an ended Session is refused and leaves it ended.
    assert!(matches!(
        session.hold().await,
        Err(rvoip_client::ClientError::SessionNotFound)
    ));
    assert!(session.send_dtmf("1").await.is_err());
    assert_eq!(*state.borrow(), SessionState::Ended, "ended is terminal");

    client.close().await.expect("close");
    wait_state(&mut client_state, ClientState::Disconnected).await;
}

/// A bare UCTP server that authenticates the client and then invites it,
/// so the client's inbound path (`IncomingSession` → `reject`) runs
/// against real wire framing.
#[tokio::test]
async fn inbound_session_reject_sends_session_reject() {
    install_crypto_provider();
    let (server_ep, cert_der) = server_endpoint();
    let server_addr = server_ep.local_addr().expect("local_addr");
    let (wire_tx, mut wire_rx) = mpsc::channel::<UctpEnvelope>(16);
    let (to_client_tx, mut to_client_rx) = mpsc::channel::<UctpEnvelope>(16);
    let server = tokio::spawn(async move {
        let conn = server_ep
            .accept()
            .await
            .expect("incoming")
            .await
            .expect("conn");
        let (send, recv) = conn.accept_bi().await.expect("accept_bi");
        let mut reader = Box::pin(rvoip_uctp::substrate::envelope_reader(recv));
        let mut writer = Box::pin(rvoip_uctp::substrate::envelope_writer(send));
        loop {
            tokio::select! {
                Some(Ok(env)) = reader.next() => {
                    match env.msg_type {
                        MessageType::AuthHello => {
                            writer.send(UctpEnvelope::new(
                                MessageType::AuthChallenge,
                                serde_json::json!({
                                    "nonce": "n",
                                    "accepted_methods": ["bearer"],
                                    "server_capabilities": {}
                                }),
                            ).with_in_reply_to(env.id)).await.expect("challenge");
                        }
                        MessageType::AuthResponse => {
                            writer.send(UctpEnvelope::new(
                                MessageType::AuthSession,
                                serde_json::json!({
                                    "identity_id": "id_alice",
                                    "participant_id": "part_alice",
                                    "session_token": "tok",
                                    "expires_at": chrono::Utc::now() + chrono::Duration::hours(1),
                                    "assurance": "identified",
                                    "reachability": []
                                }),
                            ).with_in_reply_to(env.id)).await.expect("session");
                        }
                        _ => {
                            if wire_tx.send(env).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                Some(env) = to_client_rx.recv() => {
                    writer.send(env).await.expect("server send");
                }
                else => return,
            }
        }
    });

    let client = connect_client(server_addr, &cert_der).await;
    let mut incoming = client.incoming().expect("incoming");
    to_client_tx
        .send(
            UctpEnvelope::new(
                MessageType::SessionInvite,
                serde_json::to_value(rvoip_uctp::payloads::session::SessionInvite {
                    from: "part_server".into(),
                    to: vec!["part_alice".into()],
                    medium: "voice".into(),
                    intent: "synchronous-engagement".into(),
                    capabilities_offer: serde_json::json!({}),
                })
                .unwrap(),
            )
            .with_cid("conv_in")
            .with_sid("sess_in"),
        )
        .await
        .expect("queue invite");
    let handle = match tokio::time::timeout(Duration::from_secs(5), incoming.recv())
        .await
        .expect("incoming timeout")
        .expect("incoming closed")
    {
        InboundEvent::IncomingSession(handle) => handle,
        other => panic!("expected IncomingSession, got {other:?}"),
    };
    let state = handle.state();
    assert_eq!(*state.borrow(), SessionState::Ringing);
    handle.reject("busy").await.expect("reject");
    assert_eq!(*state.borrow(), SessionState::Ended);

    let reject = tokio::time::timeout(Duration::from_secs(5), wire_rx.recv())
        .await
        .expect("reject timeout")
        .expect("server closed");
    assert_eq!(reject.msg_type, MessageType::SessionReject);
    assert_eq!(reject.sid.as_deref(), Some("sess_in"));
    let payload: rvoip_uctp::payloads::session::SessionReject =
        reject.decode_payload().expect("decode reject");
    assert_eq!(payload.reason_code, 486);
    assert_eq!(payload.reason, "busy");
    server.abort();
}
