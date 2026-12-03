#![cfg(feature = "ws")]

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rvoip_sip_core::builder::{SimpleRequestBuilder, SimpleResponseBuilder};
use rvoip_sip_core::{parse_message, Message, Method, Request, StatusCode};
use rvoip_sip_transport::transport::ws::WebSocketTransport;
use rvoip_sip_transport::transport::{Transport, TransportRoute, TransportType};
use rvoip_sip_transport::TransportEvent;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMessage};

const LOOPBACK: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
const FROM: &str = "sip:client@client.invalid";
const TO: &str = "sip:server@server.invalid";
const OPTIONS_CALL: &str = "ws-options@client.invalid";
const DIALOG_CALL: &str = "ws-dialog@client.invalid";
const SERVER_TAG: &str = "server-dialog-tag";
const OFFER: &str = concat!(
    "v=0\r\n",
    "o=client 1 1 IN IP4 127.0.0.1\r\n",
    "s=receive baseline\r\n",
    "c=IN IP4 127.0.0.1\r\n",
    "t=0 0\r\n",
    "m=audio 4000 RTP/AVP 0\r\n",
);
const ANSWER: &str = concat!(
    "v=0\r\n",
    "o=server 2 2 IN IP4 127.0.0.1\r\n",
    "s=receive baseline\r\n",
    "c=IN IP4 127.0.0.1\r\n",
    "t=0 0\r\n",
    "m=audio 4002 RTP/AVP 0\r\n",
);

fn build_request(
    transport: TransportType,
    method: Method,
    sequence: u32,
    call_id: &str,
    branch: &str,
    to_tag: Option<&str>,
) -> Request {
    let name = transport.to_string();
    let param = name.to_ascii_lowercase();
    let target = format!("{TO};transport={param}");
    let contact = format!("{FROM};transport={param}");
    let mut builder = SimpleRequestBuilder::new(method.clone(), &target)
        .expect("build loopback SIP request")
        .from("Client", FROM, Some("client-dialog-tag"))
        .to("Server", TO, to_tag)
        .call_id(call_id)
        .cseq(sequence)
        .via("client.invalid", &name, Some(branch))
        .max_forwards(70);
    if method == Method::Invite {
        builder = builder
            .contact(&contact, None)
            .content_type("application/sdp")
            .body(OFFER);
    }
    builder.build()
}

async fn exercise_listener(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    client_addr: SocketAddr,
    server: &WebSocketTransport,
    events: &mut mpsc::Receiver<TransportEvent>,
    expected_transport: TransportType,
) {
    let server_addr = server.local_addr().expect("listener address");
    let scheme = expected_transport.to_string().to_ascii_lowercase();
    let mut upgrade = format!("{scheme}://localhost:{}/", server_addr.port())
        .into_client_request()
        .expect("build SIP WebSocket upgrade");
    upgrade.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        http::HeaderValue::from_static("sip"),
    );
    let (mut client, upgraded) = tokio_tungstenite::client_async(upgrade, stream)
        .await
        .expect("SIP WebSocket upgrade");
    assert_eq!(upgraded.headers()["Sec-WebSocket-Protocol"], "sip");
    eprintln!("{expected_transport} accepted client-initiated SIP upgrade");

    let mut previous_flow = None;
    let mut delivered_requests = 0;
    let mut received_finals = 0;
    for (method, cseq, call_id, branch, to_tag) in [
        (Method::Options, 1, OPTIONS_CALL, "z9hG4bK-options", None),
        (Method::Invite, 1, DIALOG_CALL, "z9hG4bK-invite", None),
        (Method::Ack, 1, DIALOG_CALL, "z9hG4bK-ack", Some(SERVER_TAG)),
        (Method::Bye, 2, DIALOG_CALL, "z9hG4bK-bye", Some(SERVER_TAG)),
    ] {
        let request = build_request(
            expected_transport,
            method.clone(),
            cseq,
            call_id,
            branch,
            to_tag,
        );
        let wire = Message::Request(request.clone()).to_bytes();
        let frame = if method == Method::Invite {
            WsMessage::Binary(wire.clone().into())
        } else {
            WsMessage::Text(String::from_utf8(wire.clone()).unwrap().into())
        };
        client.send(frame).await.expect("send SIP request");

        let event = events.recv().await.expect("transport event queue closed");
        let TransportEvent::MessageReceived {
            message: Message::Request(received),
            source,
            destination,
            transport_type,
            flow_id: Some(flow_id),
            raw_bytes: Some(raw_bytes),
            ..
        } = event
        else {
            panic!("expected parsed, flow-bearing SIP request, got {event:?}");
        };
        assert_eq!(transport_type, expected_transport);
        assert_eq!(source, client_addr);
        assert_eq!(destination, server_addr);
        assert_eq!(received.method(), method);
        assert_eq!(received.call_id().unwrap().to_string(), call_id);
        assert_eq!(received.cseq().unwrap().sequence(), cseq);
        assert_eq!(raw_bytes.as_ref(), wire);
        if let Some(previous) = previous_flow {
            assert_eq!(flow_id, previous, "requests must share the exact flow");
        }
        previous_flow = Some(flow_id);
        delivered_requests += 1;
        eprintln!("{expected_transport} {method}: frame → parsed ingress event");

        if method == Method::Ack {
            continue;
        }

        let response_tag = if method == Method::Options {
            "server-options-tag"
        } else {
            SERVER_TAG
        };
        let mut response = SimpleResponseBuilder::response_from_request(
            &received,
            StatusCode::Ok,
            None,
        )
        .to("Server", TO, Some(response_tag));
        if method == Method::Invite {
            let contact = format!("{TO};transport={scheme}");
            response = response
                .contact(&contact, None)
                .content_type("application/sdp")
                .body(ANSWER);
        }
        let route = TransportRoute::new(source)
            .with_transport_type(transport_type)
            .with_flow_id(flow_id);
        server
            .send_message_via(Message::Response(response.build()), route)
            .await
            .expect("write final to ingress flow");
        let frame = client
            .next()
            .await
            .expect("response frame")
            .expect("read response");
        let message = parse_message(&frame.into_data()).expect("parse SIP final response");
        let Message::Response(response) = message else {
            panic!("expected response");
        };
        assert_eq!(response.status_code(), 200);
        assert_eq!(response.call_id().unwrap().to_string(), call_id);
        assert_eq!(response.cseq().unwrap().method(), &method);
        assert_eq!(response.cseq().unwrap().sequence(), cseq);
        assert_eq!(response.to_tag().as_deref(), Some(response_tag));
        if method == Method::Invite {
            assert_eq!(response.body(), ANSWER.as_bytes());
        }
        received_finals += 1;
        eprintln!("{expected_transport} {method}: 200 written and read on ingress flow");
    }

    assert_eq!((delivered_requests, received_finals), (4, 3));
    let quiet_window = Duration::from_millis(50);
    assert!(
        tokio::time::timeout(quiet_window, events.recv())
            .await
            .is_err(),
        "duplicate ingress transport event"
    );
    assert!(
        tokio::time::timeout(quiet_window, client.next())
            .await
            .is_err(),
        "unexpected response frame"
    );
    client.close(None).await.expect("close fixture client");
}

#[tokio::test]
async fn ws_options_and_dialog_messages_return_on_exact_ingress_flow() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (server, mut events) = WebSocketTransport::bind(LOOPBACK, false, None, None, None)
            .await
            .expect("bind plain WebSocket listener");
        let stream = TcpStream::connect(server.local_addr().unwrap())
            .await
            .expect("connect plain WebSocket test client");
        let client_addr = stream.local_addr().unwrap();
        exercise_listener(stream, client_addr, &server, &mut events, TransportType::Ws).await;
        server.close().await.expect("close listener");
    })
    .await
    .expect("plain WebSocket fixture completed within deadline");
}

#[cfg(feature = "wss")]
#[tokio::test]
async fn wss_options_and_dialog_messages_return_on_exact_ingress_flow() {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
    use std::sync::Arc;
    use tokio_rustls::rustls::{self, pki_types::ServerName, ClientConfig, RootCertStore};
    use tokio_rustls::TlsConnector;

    tokio::time::timeout(Duration::from_secs(5), async {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.distinguished_name
            .push(DnType::CommonName, "SIP test CA");
        let ca_cert = ca.self_signed(&ca_key).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec!["localhost".into()])
            .unwrap()
            .signed_by(&leaf_key, &Issuer::from_params(&ca, &ca_key))
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("server.pem");
        let key = dir.path().join("server-key.pem");
        std::fs::write(&cert, leaf.pem()).unwrap();
        std::fs::write(&key, leaf_key.serialize_pem()).unwrap();
        let (server, mut events) = WebSocketTransport::bind(
            LOOPBACK,
            true,
            Some(cert.to_str().unwrap()),
            Some(key.to_str().unwrap()),
            None,
        )
        .await
        .expect("bind secure WebSocket listener");

        let mut roots = RootCertStore::empty();
        roots.add(ca_cert.der().clone()).unwrap();
        let config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        let tcp = TcpStream::connect(server.local_addr().unwrap())
            .await
            .expect("connect explicit test client to WSS listener");
        let client_addr = tcp.local_addr().unwrap();
        let stream = TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .expect("verified TLS handshake");
        eprintln!("WSS verified TLS before SIP upgrade");
        exercise_listener(
            stream,
            client_addr,
            &server,
            &mut events,
            TransportType::Wss,
        )
        .await;
        server.close().await.expect("close secure listener");
    })
    .await
    .expect("secure WebSocket fixture completed within deadline");
}
