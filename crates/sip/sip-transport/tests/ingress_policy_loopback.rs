#![cfg(all(feature = "sip-policy", feature = "tls", feature = "ws"))]

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rvoip_sip_core::types::Response;
use rvoip_sip_core::{parse_message, Message, Method, StatusCode};
use rvoip_sip_policy::{
    baseline, Mode, PolicyEngine, PolicyPack, Rule, RuleCondition, RuleScope, Stage,
};
use rvoip_sip_transport::transport::{tls::TlsRole, TransportType};
use rvoip_sip_transport::{
    HandshakeAdmissionConfig, IngressAdmissionHook, IngressPolicy, IngressVerdict, TcpFlowConfig,
    TcpTransport, TlsFlowConfig, TlsTransport, Transport, TransportEvent, TransportRoute,
    UdpTransport, WebSocketTransport,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_rustls::rustls::{self, pki_types::ServerName, ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMessage};
use tokio_tungstenite::WebSocketStream;

const ADDRESS: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
const WAIT: Duration = Duration::from_secs(3);
const QUIET: Duration = Duration::from_millis(40);
const LISTENER: &str = "fixture-outside";
const MARKER: &str = "FiXtUrE-Policy-Agent/2.0";
const ORDINARY: &str = "fixture-policy-agent-compatible/2.0";

fn configuration() -> (Arc<PolicyEngine>, IngressPolicy) {
    let condition = RuleCondition::UserAgentProduct {
        product: "fixture-policy-agent".into(),
        version: None,
    };
    let rule =
        Rule::new("fixture.ingress", Stage::Ingress, condition).with_scope(RuleScope::Listener {
            listener_id: LISTENER.into(),
        });
    let engine = Arc::new(PolicyEngine::compile(PolicyPack::single(17, rule)).unwrap());
    let ingress = IngressPolicy::new(Arc::clone(&engine), LISTENER);
    (engine, ingress)
}

fn options(transport: TransportType, call_id: &str, user_agent: &str) -> Vec<u8> {
    format!(
        "OPTIONS sip:service@example.invalid SIP/2.0\r\n\
         Via: SIP/2.0/{transport} client.invalid;branch=z9hG4bK-{call_id}\r\n\
         From: <sip:fixture@example.invalid>;tag=fixture\r\n\
         To: <sip:service@example.invalid>;tag=loopback-service\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 OPTIONS\r\n\
         Max-Forwards: 70\r\n\
         User-Agent: {user_agent}\r\n\
         Content-Length: 0\r\n\r\n"
    )
    .into_bytes()
}

trait WirePeer {
    async fn send_sip(&mut self, bytes: &[u8]);
    async fn expect_reply(&mut self, bytes: &[u8]);
    async fn expect_no_write(&mut self);
}

impl WirePeer for UdpSocket {
    async fn send_sip(&mut self, bytes: &[u8]) {
        assert_eq!(self.send(bytes).await.unwrap(), bytes.len());
    }

    async fn expect_reply(&mut self, bytes: &[u8]) {
        let mut received = vec![0u8; bytes.len() + 1];
        let count = timeout(WAIT, self.recv(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&received[..count], bytes);
    }

    async fn expect_no_write(&mut self) {
        assert!(timeout(QUIET, self.recv(&mut [0u8; 1])).await.is_err());
    }
}

struct ByteStream<S>(S);

impl<S: AsyncRead + AsyncWrite + Unpin> WirePeer for ByteStream<S> {
    async fn send_sip(&mut self, bytes: &[u8]) {
        self.0.write_all(bytes).await.unwrap();
        self.0.flush().await.unwrap();
    }

    async fn expect_reply(&mut self, bytes: &[u8]) {
        let mut received = vec![0u8; bytes.len()];
        timeout(WAIT, self.0.read_exact(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, bytes);
    }

    async fn expect_no_write(&mut self) {
        assert!(timeout(QUIET, self.0.read(&mut [0u8; 1])).await.is_err());
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> WirePeer for WebSocketStream<S> {
    async fn send_sip(&mut self, bytes: &[u8]) {
        self.send(WsMessage::Binary(bytes.to_vec().into()))
            .await
            .unwrap();
    }

    async fn expect_reply(&mut self, bytes: &[u8]) {
        let response = timeout(WAIT, self.next()).await.unwrap().unwrap().unwrap();
        assert!(matches!(
            response,
            WsMessage::Text(_) | WsMessage::Binary(_)
        ));
        assert_eq!(response.into_data().as_ref(), bytes);
    }

    async fn expect_no_write(&mut self) {
        assert!(timeout(QUIET, self.next()).await.is_err());
    }
}

async fn counts(ingress: &IngressPolicy, expected: (u64, u64, u64)) {
    timeout(WAIT, async {
        loop {
            let stats = ingress.stats();
            if stats.evaluated >= expected.0
                && stats.discarded >= expected.1
                && stats.would_discard >= expected.2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("expected policy evaluation");
    let stats = ingress.stats();
    assert_eq!(
        (stats.evaluated, stats.discarded, stats.would_discard),
        expected
    );
}

async fn no_downstream_event(events: &mut mpsc::Receiver<TransportEvent>) {
    assert!(
        timeout(QUIET, events.recv()).await.is_err(),
        "unexpected transport event"
    );
}

async fn expect_app_response(
    server: &impl Transport,
    peer: &mut impl WirePeer,
    events: &mut mpsc::Receiver<TransportEvent>,
    transport: TransportType,
    wire: &[u8],
) {
    let event = timeout(WAIT, events.recv()).await.unwrap().unwrap();
    let TransportEvent::MessageReceived {
        message: Message::Request(req),
        raw_bytes: Some(raw),
        source,
        flow_id,
        transport_type,
        ..
    } = event
    else {
        panic!("expected an OPTIONS delivery, got {event:?}");
    };
    assert_eq!(raw.as_ref(), wire);
    assert_eq!(transport_type, transport);
    assert_eq!(flow_id.is_some(), transport != TransportType::Udp);
    assert_eq!(req.method(), Method::Options);
    let mut route = TransportRoute::new(source).with_transport_type(transport);
    if let Some(flow) = flow_id {
        route = route.with_flow_id(flow);
    }
    let response = Message::Response(Response::from_request(StatusCode::Ok, &req));
    let expected = response.to_bytes();
    server.send_message_via(response, route).await.unwrap();
    peer.expect_reply(&expected).await;
    peer.expect_no_write().await;
    no_downstream_event(events).await;
}

async fn enforce_and_observe(
    server: &impl Transport,
    peer: &mut impl WirePeer,
    events: &mut mpsc::Receiver<TransportEvent>,
    transport: TransportType,
    engine: &PolicyEngine,
    ingress: &IngressPolicy,
) {
    timeout(Duration::from_secs(10), async {
        let marker = options(transport, "fixture-marker", MARKER);
        let ordinary = options(transport, "fixture-ordinary", ORDINARY);
        peer.send_sip(&marker).await;
        counts(ingress, (1, 1, 0)).await;
        no_downstream_event(events).await;
        peer.expect_no_write().await;

        peer.send_sip(&ordinary).await;
        expect_app_response(server, peer, events, transport, &ordinary).await;
        counts(ingress, (2, 1, 0)).await;

        for (mode, count) in [(Mode::Observe, (3, 1, 1)), (Mode::Disabled, (4, 1, 1))] {
            engine.set_mode(mode).unwrap();
            peer.send_sip(&marker).await;
            expect_app_response(server, peer, events, transport, &marker).await;
            counts(ingress, count).await;
        }
    })
    .await
    .expect("policy wire fixture completes within its deadline");
}

#[tokio::test]
async fn udp_screens_once_before_transport_events_or_writes() {
    let (engine, ingress) = configuration();
    let (server, mut events) = UdpTransport::bind_with_ingress_policy(
        ADDRESS,
        Some(8),
        1300,
        Default::default(),
        None,
        65_507,
        Some(ingress.clone()),
    )
    .await
    .unwrap();
    let mut peer = UdpSocket::bind(ADDRESS).await.unwrap();
    peer.connect(server.local_addr().unwrap()).await.unwrap();
    enforce_and_observe(
        &server,
        &mut peer,
        &mut events,
        TransportType::Udp,
        &engine,
        &ingress,
    )
    .await;
    server.close().await.unwrap();
}

#[tokio::test]
async fn udp_applies_all_packaged_baseline_classifier_actions_before_delivery() {
    let engine = Arc::new(baseline::scanner_observation(17, LISTENER).unwrap());
    let ingress = IngressPolicy::new(engine.clone(), LISTENER);
    let (server, mut events) = UdpTransport::bind_with_ingress_policy(
        ADDRESS,
        Some(8),
        1300,
        Default::default(),
        None,
        65_507,
        Some(ingress.clone()),
    )
    .await
    .unwrap();
    let mut peer = UdpSocket::bind(ADDRESS).await.unwrap();
    peer.connect(server.local_addr().unwrap()).await.unwrap();

    let mut evaluated = 0;
    let mut discarded = 0;
    let mut would_discard = 0;
    for mode in [Mode::Observe, Mode::Enforce] {
        engine.set_mode(mode).unwrap();
        for (product, discard) in [
            ("friendly-scanner", true),
            ("pplsip", true),
            ("sipcli", false),
        ] {
            let call_id = format!("fixture-packaged-{product}-{mode:?}");
            let wire = String::from_utf8(options(TransportType::Udp, &call_id, product))
                .unwrap()
                .replace(";tag=loopback-service\r\n", "\r\n");
            peer.send_sip(wire.as_bytes()).await;
            evaluated += 1;
            if discard && mode == Mode::Enforce {
                discarded += 1;
                counts(&ingress, (evaluated, discarded, would_discard)).await;
                no_downstream_event(&mut events).await;
                peer.expect_no_write().await;
            } else {
                would_discard += u64::from(discard);
                expect_app_response(
                    &server,
                    &mut peer,
                    &mut events,
                    TransportType::Udp,
                    wire.as_bytes(),
                )
                .await;
                counts(&ingress, (evaluated, discarded, would_discard)).await;
            }
        }
    }

    let ordinary = String::from_utf8(options(
        TransportType::Udp,
        "fixture-packaged-ordinary",
        "OrdinaryDeskphone/1.0",
    ))
    .unwrap()
    .replace(";tag=loopback-service\r\n", "\r\n");
    peer.send_sip(ordinary.as_bytes()).await;
    expect_app_response(
        &server,
        &mut peer,
        &mut events,
        TransportType::Udp,
        ordinary.as_bytes(),
    )
    .await;
    counts(&ingress, (7, 2, 2)).await;
    server.close().await.unwrap();
}

#[tokio::test]
async fn tcp_screens_once_before_transport_events_or_writes() {
    let (engine, ingress) = configuration();
    let (server, mut events) = TcpTransport::bind_with_flow_config(
        ADDRESS,
        Some(8),
        None,
        None,
        TcpFlowConfig::default().with_ingress_policy(ingress.clone()),
    )
    .await
    .unwrap();
    let mut peer = ByteStream(
        TcpStream::connect(server.local_addr().unwrap())
            .await
            .unwrap(),
    );
    enforce_and_observe(
        &server,
        &mut peer,
        &mut events,
        TransportType::Tcp,
        &engine,
        &ingress,
    )
    .await;
    server.close().await.unwrap();
}

struct VerifiedTls {
    _directory: tempfile::TempDir,
    certificate: std::path::PathBuf,
    key: std::path::PathBuf,
    connector: TlsConnector,
}

impl VerifiedTls {
    fn new() -> Self {
        let fixture = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let certificate = directory.path().join("localhost.pem");
        let key = directory.path().join("localhost-key.pem");
        std::fs::write(&certificate, fixture.cert.pem()).unwrap();
        std::fs::write(&key, fixture.signing_key.serialize_pem()).unwrap();
        let mut trust = RootCertStore::empty();
        trust.add(fixture.cert.der().clone()).unwrap();
        let config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(trust)
                .with_no_client_auth();
        Self {
            _directory: directory,
            certificate,
            key,
            connector: TlsConnector::from(Arc::new(config)),
        }
    }

    async fn connect(&self, address: SocketAddr) -> tokio_rustls::client::TlsStream<TcpStream> {
        let stream = TcpStream::connect(address).await.unwrap();
        timeout(
            WAIT,
            self.connector
                .connect(ServerName::try_from("localhost").unwrap(), stream),
        )
        .await
        .unwrap()
        .expect("verified local TLS stream")
    }
}

async fn websocket<S: AsyncRead + AsyncWrite + Unpin>(
    address: SocketAddr,
    socket: S,
    secure: bool,
) -> WebSocketStream<S> {
    let scheme = if secure { "wss" } else { "ws" };
    let mut request = format!("{scheme}://localhost:{}/", address.port())
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        http::HeaderValue::from_static("sip"),
    );
    let (peer, accepted) = timeout(WAIT, tokio_tungstenite::client_async(request, socket))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(accepted.headers()["Sec-WebSocket-Protocol"], "sip");
    peer
}

#[tokio::test]
async fn ws_screens_once_before_transport_events_or_writes() {
    let (engine, ingress) = configuration();
    let (server, mut events) = WebSocketTransport::bind_with_ingress_policy(
        ADDRESS,
        false,
        None,
        None,
        Some(8),
        HandshakeAdmissionConfig::default(),
        None,
        Some(ingress.clone()),
    )
    .await
    .unwrap();
    let address = server.local_addr().unwrap();
    let mut peer = websocket(address, TcpStream::connect(address).await.unwrap(), false).await;
    enforce_and_observe(
        &server,
        &mut peer,
        &mut events,
        TransportType::Ws,
        &engine,
        &ingress,
    )
    .await;
    server.close().await.unwrap();
}

#[cfg(feature = "wss")]
#[tokio::test]
async fn wss_screens_once_before_transport_events_or_writes() {
    let (engine, ingress) = configuration();
    let tls = VerifiedTls::new();
    let (server, mut events) = WebSocketTransport::bind_with_ingress_policy(
        ADDRESS,
        true,
        Some(tls.certificate.to_str().unwrap()),
        Some(tls.key.to_str().unwrap()),
        Some(8),
        HandshakeAdmissionConfig::default(),
        None,
        Some(ingress.clone()),
    )
    .await
    .unwrap();
    let address = server.local_addr().unwrap();
    let mut peer = websocket(address, tls.connect(address).await, true).await;
    enforce_and_observe(
        &server,
        &mut peer,
        &mut events,
        TransportType::Wss,
        &engine,
        &ingress,
    )
    .await;
    server.close().await.unwrap();
}

#[tokio::test]
async fn tls_screens_once_then_preserves_legacy_hook_for_surviving_messages() {
    let (engine, ingress) = configuration();
    let tls = VerifiedTls::new();
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&hook_calls);
    let hook = IngressAdmissionHook::new(move |message, source| {
        assert!(source.ip().is_loopback());
        calls.fetch_add(1, Ordering::Relaxed);
        let Message::Request(request) = message else {
            return IngressVerdict::Pass;
        };
        match request.call_id().map(|id| id.as_str()) {
            Some("fixture-legacy-reply") => {
                let response = Response::from_request(StatusCode::ServiceUnavailable, request);
                IngressVerdict::Respond(Message::Response(response).to_bytes().into())
            }
            Some("fixture-legacy-absorb") => IngressVerdict::Absorb,
            _ => IngressVerdict::Pass,
        }
    });
    let flow = TlsFlowConfig::default()
        .with_ingress_admission(hook)
        .with_ingress_policy(ingress.clone());
    let (server, mut events) = TlsTransport::bind_with_role_and_flow_config(
        ADDRESS,
        &tls.certificate,
        &tls.key,
        None,
        None,
        Default::default(),
        Default::default(),
        TlsRole::ServerOnly,
        HandshakeAdmissionConfig::default(),
        flow,
    )
    .await
    .unwrap();
    let mut peer = ByteStream(tls.connect(server.local_addr().unwrap()).await);
    enforce_and_observe(
        &server,
        &mut peer,
        &mut events,
        TransportType::Tls,
        &engine,
        &ingress,
    )
    .await;
    assert_eq!(hook_calls.load(Ordering::Relaxed), 3);

    let marker = options(TransportType::Tls, "fixture-legacy-reply", MARKER);
    engine.set_mode(Mode::Enforce).unwrap();
    peer.send_sip(&marker).await;
    counts(&ingress, (5, 2, 1)).await;
    no_downstream_event(&mut events).await;
    peer.expect_no_write().await;
    assert_eq!(hook_calls.load(Ordering::Relaxed), 3);

    engine.set_mode(Mode::Observe).unwrap();
    let Message::Request(legacy_request) = parse_message(&marker).unwrap() else {
        panic!("fixture request")
    };
    let expected = Message::Response(Response::from_request(
        StatusCode::ServiceUnavailable,
        &legacy_request,
    ))
    .to_bytes();
    peer.send_sip(&marker).await;
    peer.expect_reply(&expected).await;
    peer.expect_no_write().await;
    no_downstream_event(&mut events).await;
    counts(&ingress, (6, 2, 2)).await;

    let absorb = options(TransportType::Tls, "fixture-legacy-absorb", ORDINARY);
    peer.send_sip(&absorb).await;
    counts(&ingress, (7, 2, 2)).await;
    no_downstream_event(&mut events).await;
    peer.expect_no_write().await;
    assert_eq!(hook_calls.load(Ordering::Relaxed), 5);
    let stats = server.flow_stats();
    assert_eq!(stats.ingress_responded, 1);
    assert_eq!(stats.ingress_absorbed, 1);
    assert_eq!(stats.ingress_responses_dropped, 0);
    server.close().await.unwrap();
}

#[tokio::test]
async fn supervised_websocket_keeps_raw_handler_distinct_from_sip_delivery() {
    use rvoip_sip_transport::transport::ws::WebSocketListener;

    let (_engine, ingress) = configuration();
    let listener = WebSocketListener::bind(ADDRESS, false, None, None)
        .await
        .unwrap()
        .with_ingress_policy(ingress.clone());
    let address = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let frames = Arc::new(AtomicUsize::new(0));
    let (application, mut deliveries) = mpsc::channel(4);
    let handler_accepts = Arc::clone(&accepts);
    let handler_frames = Arc::clone(&frames);
    let listener_task = tokio::spawn(Arc::new(listener).serve_concurrent(
        move |connection, mut raw| {
            handler_accepts.fetch_add(1, Ordering::Relaxed);
            let frames = Arc::clone(&handler_frames);
            let application = application.clone();
            async move {
                while let Some(Ok(frame)) = raw.next().await {
                    if frame.is_text() || frame.is_binary() {
                        frames.fetch_add(1, Ordering::Relaxed);
                    }
                    let Some((message, bytes)) = connection.process_ws_message(frame).unwrap()
                    else {
                        continue;
                    };
                    let Message::Request(request) = message else {
                        panic!("expected decoded fixture request");
                    };
                    application.send(bytes).await.unwrap();
                    let response =
                        Message::Response(Response::from_request(StatusCode::Ok, &request));
                    connection.send_message(&response).await.unwrap();
                }
            }
        },
    ));
    let mut peer = websocket(address, TcpStream::connect(address).await.unwrap(), false).await;
    let marker = options(TransportType::Ws, "public-marker", MARKER);
    peer.send_sip(&marker).await;
    counts(&ingress, (1, 1, 0)).await;
    assert_eq!(accepts.load(Ordering::Relaxed), 1);
    assert_eq!(frames.load(Ordering::Relaxed), 1);
    assert!(timeout(QUIET, deliveries.recv()).await.is_err());
    peer.expect_no_write().await;

    let ordinary = options(TransportType::Ws, "public-ordinary", ORDINARY);
    let Message::Request(request) = parse_message(&ordinary).unwrap() else {
        panic!("fixture request");
    };
    peer.send_sip(&ordinary).await;
    let delivered = timeout(WAIT, deliveries.recv()).await.unwrap().unwrap();
    assert_eq!(delivered.as_ref(), ordinary);
    let response = Message::Response(Response::from_request(StatusCode::Ok, &request));
    peer.expect_reply(&response.to_bytes()).await;
    assert!(timeout(QUIET, deliveries.recv()).await.is_err());
    peer.expect_no_write().await;
    counts(&ingress, (2, 1, 0)).await;
    assert_eq!(accepts.load(Ordering::Relaxed), 1);
    assert_eq!(frames.load(Ordering::Relaxed), 2);

    listener_task.abort();
    assert!(listener_task.await.unwrap_err().is_cancelled());
}
