#![cfg(any(feature = "tcp", feature = "tls", feature = "ws"))]

use std::future::Future;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use rvoip_sip_core::{Message, Method};
use rvoip_sip_transport::transport::TransportType;
use rvoip_sip_transport::{IngressFailureReason, Transport, TransportEvent, TransportFlowId};
#[cfg(any(feature = "tcp", feature = "tls"))]
use tokio::io::AsyncWriteExt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

const LOOPBACK: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
#[cfg(any(feature = "tcp", feature = "tls"))]
const SIP_STREAM_LIMIT: usize = 512;
const IO_TIMEOUT: Duration = Duration::from_secs(3);
const QUIET: Duration = Duration::from_millis(30);
#[cfg(any(feature = "tcp", feature = "tls"))]
const PARTIAL_READ: Duration = Duration::from_millis(300);
#[cfg(feature = "tls")]
const HANDSHAKE: Duration = Duration::from_millis(300);
#[cfg(feature = "ws")]
const WS_HANDSHAKE: Duration = Duration::from_millis(150);

fn options_header(transport: TransportType, id: &str, content_length: usize) -> String {
    format!(
        "OPTIONS sip:service@example.invalid SIP/2.0\r\n\
        Via: SIP/2.0/{transport} client.invalid;branch=z9hG4bK-{id}\r\n\
        From: <sip:client@example.invalid>;tag=fixture\r\n\
        To: <sip:service@example.invalid>\r\n\
        Call-ID: {id}@example.invalid\r\n\
        CSeq: 1 OPTIONS\r\n\
        Max-Forwards: 70\r\n\
        Content-Type: text/plain\r\n\
        Content-Length: {content_length}\r\n\r\n"
    )
}

fn options_with_total_bytes(transport: TransportType, id: &str, total: usize) -> Vec<u8> {
    let digits = total.ilog10();
    let placeholder = options_header(transport, id, 10_usize.pow(digits));
    let body_length = total
        .checked_sub(placeholder.len())
        .expect("fixture body length");
    let mut wire = options_header(transport, id, body_length).into_bytes();
    assert_eq!(
        wire.len() + body_length,
        total,
        "fixture length must include the full Content-Length field"
    );
    wire.resize(total, b'x');
    wire
}

async fn receive_options(
    events: &mut mpsc::Receiver<TransportEvent>,
    transport: TransportType,
    peer: SocketAddr,
    bytes: &[u8],
) -> TransportFlowId {
    let event = timeout(IO_TIMEOUT, events.recv())
        .await
        .expect("SIP event timeout")
        .expect("transport lane open");
    let TransportEvent::MessageReceived {
        message: Message::Request(request),
        source,
        transport_type,
        flow_id: Some(flow),
        raw_bytes: Some(raw_bytes),
        ..
    } = event
    else {
        panic!("expected one received OPTIONS, got {event:?}");
    };
    assert_eq!(transport_type, transport);
    assert_eq!(source, peer);
    assert_eq!(request.method(), Method::Options);
    assert_eq!(raw_bytes.as_ref(), bytes);
    flow
}

async fn expect_flow_closed_without_message(
    events: &mut mpsc::Receiver<TransportEvent>,
    peer: SocketAddr,
) {
    timeout(IO_TIMEOUT, async {
        loop {
            match events.recv().await.expect("transport lane open") {
                TransportEvent::ConnectionClosed { remote_addr, .. } if remote_addr == peer => {
                    break
                }
                TransportEvent::Error { .. } => continue,
                event => panic!("expected peer close without SIP delivery, got {event:?}"),
            }
        }
    })
    .await
    .expect("peer close notification");
}

async fn expect_no_event(events: &mut mpsc::Receiver<TransportEvent>) {
    assert!(
        timeout(QUIET, events.recv()).await.is_err(),
        "unexpected transport delivery"
    );
}

async fn expect_no_sip_delivery(events: &mut mpsc::Receiver<TransportEvent>) {
    let quiet = timeout(QUIET, async {
        loop {
            match events.recv().await.expect("transport lane open") {
                TransportEvent::Error { .. } | TransportEvent::ConnectionClosed { .. } => (),
                event => panic!("expected only lifecycle events, got {event:?}"),
            }
        }
    })
    .await;
    assert!(quiet.is_err());
}

async fn expect_read_end(stream: &mut (impl AsyncRead + Unpin)) {
    let actual = timeout(IO_TIMEOUT, stream.read(&mut [0u8; 1]))
        .await
        .expect("peer did not close the socket");
    match actual {
        Ok(0) => (),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::UnexpectedEof
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
            ) =>
        {
            ()
        }
        other => panic!("expected stream end with no SIP reply, got {other:?}"),
    }
}

#[cfg(any(feature = "tcp", feature = "tls"))]
async fn exercise_byte_stream<S, F>(
    transport: TransportType,
    mut connect: impl FnMut() -> F,
    events: &mut mpsc::Receiver<TransportEvent>,
    count: impl Fn(IngressFailureReason) -> u64,
) where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = (S, SocketAddr)>,
{
    let (mut first, first_peer) = connect().await;
    let minus_one = options_with_total_bytes(transport, "minus-one", SIP_STREAM_LIMIT - 1);
    let exact = options_with_total_bytes(transport, "exact", SIP_STREAM_LIMIT);
    let too_large = options_with_total_bytes(transport, "plus-one", SIP_STREAM_LIMIT + 1);
    let cut = minus_one.len() - 3;
    first.write_all(&minus_one[..cut]).await.unwrap();
    first.flush().await.unwrap();
    expect_no_event(events).await;
    let pipeline = [&minus_one[cut..], exact.as_slice()].concat();
    first.write_all(&pipeline).await.unwrap();
    first.flush().await.unwrap();
    let flow = receive_options(events, transport, first_peer, &minus_one).await;
    assert_eq!(
        receive_options(events, transport, first_peer, &exact).await,
        flow
    );
    assert_eq!(count(IngressFailureReason::FrameTooLarge), 0);

    // A complete keep-alive precedes a new SIP frame on the same exact flow.
    first
        .write_all(&[b"\r\n\r\n", minus_one.as_slice()].concat())
        .await
        .unwrap();
    first.flush().await.unwrap();
    let mut pong = [0u8; 2];
    timeout(IO_TIMEOUT, first.read_exact(&mut pong))
        .await
        .expect("keep-alive pong timeout")
        .unwrap();
    assert_eq!(&pong, b"\r\n");
    assert_eq!(
        receive_options(events, transport, first_peer, &minus_one).await,
        flow
    );
    expect_no_event(events).await;

    let (mut crowded, _) = connect().await;
    expect_read_end(&mut crowded).await;
    expect_count(|| count(IngressFailureReason::ConnectionLimit)).await;
    expect_no_sip_delivery(events).await;

    first.write_all(&too_large).await.unwrap();
    first.flush().await.unwrap();
    expect_flow_closed_without_message(events, first_peer).await;
    expect_read_end(&mut first).await;
    assert_eq!(count(IngressFailureReason::FrameTooLarge), 1);

    let (mut incomplete, incomplete_peer) = connect().await;
    incomplete
        .write_all(&exact[..exact.len() - 1])
        .await
        .unwrap();
    incomplete.flush().await.unwrap();
    expect_flow_closed_without_message(events, incomplete_peer).await;
    expect_read_end(&mut incomplete).await;
    assert_eq!(count(IngressFailureReason::PendingReadTimeout), 1);
    assert_eq!(count(IngressFailureReason::FrameTooLarge), 1);

    let (mut ending, ending_peer) = connect().await;
    ending.write_all(&exact[..exact.len() - 1]).await.unwrap();
    ending.shutdown().await.unwrap();
    expect_flow_closed_without_message(events, ending_peer).await;
    assert_eq!(count(IngressFailureReason::IncompleteFrame), 1);
    assert_eq!(count(IngressFailureReason::PendingReadTimeout), 1);

    let (mut recovered, recovered_peer) = connect().await;
    recovered.write_all(&exact).await.unwrap();
    recovered.flush().await.unwrap();
    receive_options(events, transport, recovered_peer, &exact).await;
    expect_no_event(events).await;
}

#[cfg(feature = "tcp")]
#[tokio::test]
async fn tcp_frames_are_delivered_once_and_rejected_flows_release_pool_capacity() {
    timeout(Duration::from_secs(15), async {
        use rvoip_sip_transport::transport::tcp::{PoolConfig, TcpFlowConfig, TcpTransport};

        let (server, mut events) = TcpTransport::bind_with_flow_config(
            LOOPBACK,
            Some(16),
            Some(PoolConfig {
                max_connections: 1,
                ..Default::default()
            }),
            None,
            TcpFlowConfig::default()
                .with_max_message_bytes(SIP_STREAM_LIMIT)
                .with_pending_read_timeout(PARTIAL_READ),
        )
        .await
        .unwrap();
        let address = server.local_addr().unwrap();
        exercise_byte_stream(
            TransportType::Tcp,
            || async {
                let client = TcpStream::connect(address).await.unwrap();
                let peer = client.local_addr().unwrap();
                (client, peer)
            },
            &mut events,
            |reason| server.ingress_failure_stats().count(reason),
        )
        .await;
        server.close().await.unwrap();
    })
    .await
    .expect("stream bounds fixture completed within deadline");
}

#[cfg(feature = "tls")]
struct TestTls {
    _directory: tempfile::TempDir,
    cert: std::path::PathBuf,
    key: std::path::PathBuf,
    connector: tokio_rustls::TlsConnector,
}

#[cfg(feature = "tls")]
impl TestTls {
    fn new() -> Self {
        use std::sync::Arc;
        use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};

        let directory = tempfile::tempdir().unwrap();
        let cert = directory.path().join("localhost-cert.pem");
        let key = directory.path().join("localhost-key.pem");
        let generated =
            rcgen::generate_simple_self_signed(vec![String::from("localhost")]).unwrap();
        std::fs::write(&cert, generated.cert.pem()).unwrap();
        std::fs::write(&key, generated.signing_key.serialize_pem()).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(generated.cert.der().clone()).unwrap();
        let config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        Self {
            _directory: directory,
            cert,
            key,
            connector: tokio_rustls::TlsConnector::from(Arc::new(config)),
        }
    }

    async fn connect(
        &self,
        address: SocketAddr,
    ) -> (tokio_rustls::client::TlsStream<TcpStream>, SocketAddr) {
        use tokio_rustls::rustls::pki_types::ServerName;
        let tcp = TcpStream::connect(address).await.unwrap();
        let peer = tcp.local_addr().unwrap();
        let tls = timeout(
            IO_TIMEOUT,
            self.connector
                .connect(ServerName::try_from("localhost").unwrap(), tcp),
        )
        .await
        .expect("TLS handshake timeout")
        .expect("verified localhost TLS handshake");
        (tls, peer)
    }
}

async fn expect_count(count: impl Fn() -> u64) {
    timeout(IO_TIMEOUT, async {
        while count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("expected bounded failure reason");
    assert_eq!(count(), 1);
}

#[cfg(feature = "tls")]
#[tokio::test]
async fn verified_tls_frames_and_handshakes_release_their_bounded_work() {
    timeout(Duration::from_secs(15), async {
        use rvoip_sip_transport::transport::tls::{TlsFlowConfig, TlsRole, TlsTransport};
        use rvoip_sip_transport::HandshakeAdmissionConfig;

        let credentials = TestTls::new();
        let (server, mut events) = TlsTransport::bind_with_role_and_flow_config(
            LOOPBACK,
            &credentials.cert,
            &credentials.key,
            None,
            None,
            Default::default(),
            Default::default(),
            TlsRole::ServerOnly,
            HandshakeAdmissionConfig::new(HANDSHAKE, 1),
            TlsFlowConfig::default()
                .with_max_message_bytes(SIP_STREAM_LIMIT)
                .with_pending_read_timeout(PARTIAL_READ),
        )
        .await
        .unwrap();
        let address = server.local_addr().unwrap();
        let mut unfinished_handshake = TcpStream::connect(address).await.unwrap();
        expect_read_end(&mut unfinished_handshake).await;
        let count = |reason| server.ingress_failure_stats().count(reason);
        expect_count(|| count(IngressFailureReason::HandshakeTimeout)).await;
        expect_no_event(&mut events).await;
        exercise_byte_stream(
            TransportType::Tls,
            || credentials.connect(address),
            &mut events,
            count,
        )
        .await;
        assert_eq!(count(IngressFailureReason::HandshakeTimeout), 1);
        server.close().await.unwrap();
    })
    .await
    .expect("stream bounds fixture completed within deadline");
}

/// A receive backpressure pause longer than the partial-frame deadline must
/// not close a flow whose next frame is buffered but incomplete: the pause is
/// consumer time, not time the peer spent sending.
#[cfg(feature = "tls")]
#[tokio::test]
async fn tls_receive_pause_longer_than_pending_deadline_keeps_partial_frame_open() {
    timeout(Duration::from_secs(15), async {
        use rvoip_sip_transport::transport::tls::{TlsFlowConfig, TlsRole, TlsTransport};
        use rvoip_sip_transport::HandshakeAdmissionConfig;

        let credentials = TestTls::new();
        // A one-slot SIP lane makes the second message wait in the pause.
        let (lane, mut events) = mpsc::channel(1);
        let (control, _control_events) = mpsc::channel(16);
        let (server, _unused) = TlsTransport::bind_with_role_and_flow_config(
            LOOPBACK,
            &credentials.cert,
            &credentials.key,
            Some(lane),
            Some(control),
            Default::default(),
            Default::default(),
            TlsRole::ServerOnly,
            HandshakeAdmissionConfig::new(IO_TIMEOUT, 4),
            TlsFlowConfig::default()
                .with_max_message_bytes(SIP_STREAM_LIMIT)
                .with_pending_read_timeout(PARTIAL_READ),
        )
        .await
        .unwrap();
        let address = server.local_addr().unwrap();
        let count = |reason| server.ingress_failure_stats().count(reason);
        let (mut client, peer) = credentials.connect(address).await;

        // 460 bytes keeps a three-digit body under the 512-byte frame limit.
        let first = options_with_total_bytes(TransportType::Tls, "paused-1", 460);
        let second = options_with_total_bytes(TransportType::Tls, "paused-2", 460);
        let third = options_with_total_bytes(TransportType::Tls, "paused-3", 460);
        let cut = third.len() - 3;
        client
            .write_all(&[first.as_slice(), &second, &third[..cut]].concat())
            .await
            .unwrap();
        client.flush().await.unwrap();

        // Hold the consumer for over three times the partial-frame deadline.
        tokio::time::sleep(PARTIAL_READ * 3 + Duration::from_millis(100)).await;
        receive_options(&mut events, TransportType::Tls, peer, &first).await;
        receive_options(&mut events, TransportType::Tls, peer, &second).await;

        client.write_all(&third[cut..]).await.unwrap();
        client.flush().await.unwrap();
        receive_options(&mut events, TransportType::Tls, peer, &third).await;
        assert_eq!(count(IngressFailureReason::PendingReadTimeout), 0);
        let stats = server.flow_stats();
        assert_eq!(stats.receive_pauses, 1);

        // The deadline still applies to a frame the peer never finishes.
        client.write_all(&first[..cut]).await.unwrap();
        client.flush().await.unwrap();
        expect_count(|| count(IngressFailureReason::PendingReadTimeout)).await;
        expect_read_end(&mut client).await;
        expect_no_event(&mut events).await;
        server.close().await.unwrap();
    })
    .await
    .expect("paused partial-frame fixture completed within deadline");
}

#[cfg(feature = "ws")]
async fn ws_upgrade<S>(
    stream: S,
    address: SocketAddr,
    secure: bool,
) -> tokio_tungstenite::WebSocketStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let scheme = if secure { "wss" } else { "ws" };
    let mut request = format!("{scheme}://localhost:{}/", address.port())
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        http::HeaderValue::from_static("sip"),
    );
    let (stream, response) = timeout(IO_TIMEOUT, tokio_tungstenite::client_async(request, stream))
        .await
        .expect("WebSocket upgrade timeout")
        .expect("SIP WebSocket upgrade");
    assert_eq!(response.headers()["Sec-WebSocket-Protocol"], "sip");
    stream
}

#[cfg(feature = "ws")]
async fn exercise_websocket<S, F>(
    transport: TransportType,
    mut connect: impl FnMut() -> F,
    events: &mut mpsc::Receiver<TransportEvent>,
    count: impl Fn(IngressFailureReason) -> u64,
) where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = (tokio_tungstenite::WebSocketStream<S>, SocketAddr)>,
{
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
    use tokio_tungstenite::tungstenite::protocol::frame::Frame;
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    const WEBSOCKET_LIMIT: usize = 65_535;
    let minus_one = options_with_total_bytes(transport, "ws-minus-one", WEBSOCKET_LIMIT - 1);
    let exact = options_with_total_bytes(transport, "ws-exact", WEBSOCKET_LIMIT);
    let too_large = options_with_total_bytes(transport, "ws-plus-one", WEBSOCKET_LIMIT + 1);
    let (mut socket, peer) = connect().await;
    socket
        .send(WsMessage::Text(
            String::from_utf8(minus_one.clone()).unwrap().into(),
        ))
        .await
        .unwrap();
    let flow = receive_options(events, transport, peer, &minus_one).await;
    socket
        .send(WsMessage::Pong(b"fixture-keepalive".as_slice().into()))
        .await
        .unwrap();
    let pong = timeout(IO_TIMEOUT, events.recv()).await.unwrap().unwrap();
    assert!(
        matches!(pong, TransportEvent::KeepAlivePongReceived { source, flow_id: Some(id), .. } if source == peer && id == flow)
    );

    let cut = exact.len() / 2;
    let first_frame = Frame::message(exact[..cut].to_vec(), OpCode::Data(Data::Binary), false);
    let last_frame = Frame::message(exact[cut..].to_vec(), OpCode::Data(Data::Continue), true);
    socket.send(WsMessage::Frame(first_frame)).await.unwrap();
    expect_no_event(events).await;
    socket.feed(WsMessage::Frame(last_frame)).await.unwrap();
    socket
        .send(WsMessage::Binary(minus_one.clone().into()))
        .await
        .unwrap();
    assert_eq!(receive_options(events, transport, peer, &exact).await, flow);
    assert_eq!(
        receive_options(events, transport, peer, &minus_one).await,
        flow
    );
    assert_eq!(count(IngressFailureReason::FrameTooLarge), 0);
    expect_no_event(events).await;

    socket
        .send(WsMessage::Binary(too_large.clone().into()))
        .await
        .unwrap();
    expect_flow_closed_without_message(events, peer).await;
    assert_eq!(count(IngressFailureReason::FrameTooLarge), 1);

    // Each fragment is within the codec's frame cap. The assembled message is too large.
    let (mut aggregate, aggregate_peer) = connect().await;
    let cut = too_large.len() / 2;
    let first_frame = Frame::message(too_large[..cut].to_vec(), OpCode::Data(Data::Binary), false);
    let last_frame = Frame::message(
        too_large[cut..].to_vec(),
        OpCode::Data(Data::Continue),
        true,
    );
    aggregate.feed(WsMessage::Frame(first_frame)).await.unwrap();
    aggregate.send(WsMessage::Frame(last_frame)).await.unwrap();
    expect_flow_closed_without_message(events, aggregate_peer).await;
    assert_eq!(count(IngressFailureReason::FrameTooLarge), 2);

    // An unfinished WS message stays at the codec boundary until the
    // established-session deadline ends the idle flow.
    let (mut expired, _) = connect().await;
    let initial = Frame::message(
        exact[..exact.len() / 2].to_vec(),
        OpCode::Data(Data::Binary),
        false,
    );
    expired.send(WsMessage::Frame(initial)).await.unwrap();
    expect_no_event(events).await;
    let ended = timeout(Duration::from_secs(8), expired.next())
        .await
        .expect("WebSocket lifecycle deadline");
    assert!(matches!(
        ended,
        None | Some(Ok(WsMessage::Close(_))) | Some(Err(_))
    ));
    expect_count(|| count(IngressFailureReason::ConnectionExpired)).await;
    expect_no_sip_delivery(events).await;

    // All rejected sockets leave the sole established-flow slot available.
    let (mut recovered, recovered_peer) = connect().await;
    recovered
        .send(WsMessage::Binary(exact.clone().into()))
        .await
        .unwrap();
    receive_options(events, transport, recovered_peer, &exact).await;
    expect_no_event(events).await;
}

#[cfg(feature = "ws")]
#[tokio::test]
async fn ws_bounds_frames_and_reassembled_messages_after_upgrade_deadline() {
    timeout(Duration::from_secs(15), async {
        use rvoip_sip_transport::transport::ws::WebSocketTransport;
        use rvoip_sip_transport::HandshakeAdmissionConfig;

        let (server, mut events) = WebSocketTransport::bind_with_handshake_config(
            LOOPBACK,
            false,
            None,
            None,
            None,
            HandshakeAdmissionConfig::new(WS_HANDSHAKE, 1),
        )
        .await
        .unwrap();
        let address = server.local_addr().unwrap();
        let mut unfinished_handshake = TcpStream::connect(address).await.unwrap();
        expect_read_end(&mut unfinished_handshake).await;
        let count = |reason| server.ingress_failure_stats().count(reason);
        expect_count(|| count(IngressFailureReason::HandshakeTimeout)).await;
        expect_no_event(&mut events).await;
        exercise_websocket(
            TransportType::Ws,
            || async {
                let client = TcpStream::connect(address).await.unwrap();
                let peer = client.local_addr().unwrap();
                (ws_upgrade(client, address, false).await, peer)
            },
            &mut events,
            count,
        )
        .await;
        assert_eq!(count(IngressFailureReason::HandshakeTimeout), 1);
        server.close().await.unwrap();
    })
    .await
    .expect("stream bounds fixture completed within deadline");
}

#[cfg(feature = "wss")]
#[tokio::test]
async fn wss_bounds_frames_and_reassembled_messages_after_verified_tls_upgrade() {
    timeout(Duration::from_secs(15), async {
        use rvoip_sip_transport::transport::ws::WebSocketTransport;
        use rvoip_sip_transport::HandshakeAdmissionConfig;

        let credentials = TestTls::new();
        let (server, mut events) = WebSocketTransport::bind_with_handshake_config(
            LOOPBACK,
            true,
            Some(credentials.cert.to_str().unwrap()),
            Some(credentials.key.to_str().unwrap()),
            None,
            HandshakeAdmissionConfig::new(WS_HANDSHAKE, 1),
        )
        .await
        .unwrap();
        let address = server.local_addr().unwrap();
        // The WSS handshake budget also bounds waiting for HTTP upgrade after verified TLS.
        let (mut unfinished_upgrade, _) = credentials.connect(address).await;
        expect_read_end(&mut unfinished_upgrade).await;
        let count = |reason| server.ingress_failure_stats().count(reason);
        expect_count(|| count(IngressFailureReason::HandshakeTimeout)).await;
        expect_no_event(&mut events).await;
        let credentials = &credentials;
        exercise_websocket(
            TransportType::Wss,
            || async {
                let (tls, peer) = credentials.connect(address).await;
                (ws_upgrade(tls, address, true).await, peer)
            },
            &mut events,
            count,
        )
        .await;
        assert_eq!(count(IngressFailureReason::HandshakeTimeout), 1);
        server.close().await.unwrap();
    })
    .await
    .expect("stream bounds fixture completed within deadline");
}
