//! `auth.keepalive` and reachability over WebTransport
//! (CONVERSATION_PROTOCOL.md §5.2).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rvoip_auth_core::bearer_stub;
use rvoip_core::adapter::{AdapterEvent, ConnectionAdapter};
use rvoip_uctp::envelope::UctpEnvelope;
use rvoip_uctp::payloads::auth;
use rvoip_uctp::state::UctpCoordinatorCaps;
use rvoip_uctp::substrate::{dispatch_by_alpn, self_signed_for_dev};
use rvoip_uctp::types::MessageType;
use rvoip_webtransport::{UctpWtAdapter, UctpWtClient, UctpWtConfig};
use tokio::sync::mpsc;
use url::Url;

const ALPN_UCTP: &[u8] = b"h3";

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

/// Run the bearer handshake and return the issued session token.
async fn authenticate(client: &UctpWtClient, inbound: &mut mpsc::Receiver<UctpEnvelope>) -> String {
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
async fn keepalive_is_acked_and_reachability_is_reported_over_webtransport() {
    install_crypto_provider();
    let (server_ep, cert_der) = server_endpoint("127.0.0.1:0".parse().unwrap());
    let server_addr = server_ep.local_addr().expect("local_addr");
    let mut alpn = dispatch_by_alpn(Arc::clone(&server_ep), &[ALPN_UCTP]).expect("dispatcher");
    let accept_rx = alpn.take(ALPN_UCTP).expect("h3 channel");
    let adapter = UctpWtAdapter::new(
        UctpWtConfig::new(Arc::clone(&server_ep), accept_rx, bearer_stub()).with_coordinator_caps(
            UctpCoordinatorCaps::default().with_keepalive_idle_timeout(Duration::from_millis(150)),
        ),
    )
    .await
    .expect("adapter");
    let mut events = adapter.subscribe_events();

    let client_cfg = rvoip_uctp::substrate::dev_client_config_trusting(&cert_der).expect("cfg");
    let url = Url::parse(&format!("https://localhost:{}/uctp", server_addr.port())).expect("url");
    let client = UctpWtClient::connect(&client_endpoint(), server_addr, &url, Arc::new(client_cfg))
        .await
        .expect("client connect");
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
