//! Outbound SIP over WebSocket (RFC 7118) through a `ws://` URL, against the
//! in-tree WebSocket listener standing in for the WebSocket SIP server.
//!
//! The URL is the outbound proxy: REGISTER keeps its `sip:` Request-URI,
//! carries the URL as its first Route, and travels over the one connection
//! the outbound-only transport opened. A request the server sends back on
//! that connection is answered on it.

#[path = "support/free_port.rs"]
mod free_port;

use std::net::SocketAddr;
use std::time::Duration;

use free_port::coordinator_on_free_udp_port;
use rvoip_sip::{Config, SipContactMode, WebSocketOutbound};
use rvoip_sip_core::Message;
use rvoip_sip_transport::transport::TransportType;
use rvoip_sip_transport::{
    Transport, TransportEvent, TransportFlowId, TransportRoute, WebSocketTransport,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

fn test_password() -> &'static str {
    static PASSWORD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PASSWORD.get_or_init(|| format!("pw-{:016x}", rand::random::<u64>()))
}

/// Next SIP message from the server's event stream, with its flow.
async fn next_message(
    events: &mut mpsc::Receiver<TransportEvent>,
) -> (Message, SocketAddr, TransportFlowId) {
    timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Some(TransportEvent::MessageReceived {
                    message,
                    source,
                    flow_id: Some(flow_id),
                    ..
                }) => break (message, source, flow_id),
                Some(_) => continue,
                None => panic!("WebSocket server events closed"),
            }
        }
    })
    .await
    .expect("no SIP message reached the WebSocket server")
}

/// A 200 OK built from the request's own header lines.
fn ok_for(request_text: &str, extra: &str) -> Message {
    let mut response = String::from("SIP/2.0 200 OK\r\n");
    for line in request_text.split("\r\n").skip(1) {
        let name = line
            .split(':')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        match name.as_str() {
            "via" | "from" | "call-id" | "cseq" => {
                response.push_str(line);
                response.push_str("\r\n");
            }
            "to" => {
                response.push_str(line);
                if !line.contains(";tag=") {
                    response.push_str(";tag=ws-server");
                }
                response.push_str("\r\n");
            }
            "contact" if !extra.is_empty() => {
                response.push_str(line);
                response.push_str(extra);
                response.push_str("\r\n");
            }
            _ => {}
        }
    }
    response.push_str("Content-Length: 0\r\n\r\n");
    rvoip_sip_core::parse_message(response.as_bytes()).expect("synthesized 200 OK parses")
}

#[tokio::test]
async fn register_and_inbound_requests_share_the_websocket_flow() {
    let (server, mut server_events) =
        WebSocketTransport::bind("127.0.0.1:0".parse().unwrap(), false, None, None, None)
            .await
            .expect("bind the in-tree WebSocket listener");
    let server_addr = server.local_addr().unwrap();
    let ws_port = server_addr.port();

    let outbound =
        WebSocketOutbound::new(format!("ws://127.0.0.1:{ws_port}/ws")).expect("valid ws:// URL");
    let (coordinator, sip_port) =
        coordinator_on_free_udp_port("start WebSocket outbound coordinator", |port| {
            Config::local("alice", port).with_websocket_outbound(outbound.clone())
        })
        .await;

    let registrar = format!("sip:127.0.0.1:{sip_port}");
    let register = tokio::spawn({
        let coordinator = coordinator.clone();
        async move {
            coordinator
                .register(registrar, "alice", test_password())
                .send()
                .await
        }
    });

    // REGISTER arrives over WebSocket with a SIP Request-URI, the URL as
    // its first Route, a WS Via and a transport=ws Contact.
    let (message, source, flow_id) = next_message(&mut server_events).await;
    let Message::Request(request) = &message else {
        panic!("expected REGISTER, got a response");
    };
    assert_eq!(request.method, rvoip_sip_core::Method::Register);
    let text = message.to_string();
    let lower = text.to_ascii_lowercase();
    assert!(
        text.starts_with(&format!("REGISTER sip:127.0.0.1:{sip_port} SIP/2.0\r\n")),
        "REGISTER Request-URI must stay a SIP URI: {text}"
    );
    assert!(
        lower.contains("\r\nvia: sip/2.0/ws "),
        "REGISTER must carry a WS Via: {text}"
    );
    assert!(
        lower.contains(&format!(
            "\r\nroute: <sip:127.0.0.1:{ws_port};transport=ws;lr>"
        )),
        "REGISTER must route through the WebSocket URL: {text}"
    );
    assert!(
        lower
            .lines()
            .any(|line| line.starts_with("contact:") && line.contains("transport=ws")),
        "REGISTER Contact must name the WebSocket transport: {text}"
    );

    let flow = TransportRoute::new(source)
        .with_transport_type(TransportType::Ws)
        .with_flow_id(flow_id);
    server
        .send_message_on_route(ok_for(&text, ";expires=300"), flow.clone())
        .await
        .expect("answer REGISTER on its flow");
    let handle = timeout(Duration::from_secs(10), register)
        .await
        .expect("REGISTER did not complete")
        .expect("register task")
        .expect("REGISTER succeeds over WebSocket");
    assert!(coordinator.is_registered(&handle).await.unwrap());

    // The server reaches the client over the same connection; the answer
    // comes back on it.
    let options = format!(
        "OPTIONS sip:alice@127.0.0.1:{sip_port};transport=ws SIP/2.0\r\n\
         Via: SIP/2.0/WS 127.0.0.1:{ws_port};branch=z9hG4bK-ws-outbound-options\r\n\
         Max-Forwards: 70\r\n\
         From: <sip:server@127.0.0.1>;tag=server\r\n\
         To: <sip:alice@127.0.0.1>\r\n\
         Call-ID: ws-outbound-options\r\n\
         CSeq: 1 OPTIONS\r\n\
         Content-Length: 0\r\n\r\n"
    );
    server
        .send_message_on_route(
            rvoip_sip_core::parse_message(options.as_bytes()).unwrap(),
            flow,
        )
        .await
        .expect("send OPTIONS on the client's flow");
    loop {
        let (message, _, answer_flow) = next_message(&mut server_events).await;
        if let Message::Response(response) = &message {
            if response
                .call_id()
                .is_some_and(|call_id| call_id.as_str() == "ws-outbound-options")
            {
                assert_eq!(response.status_code(), 200);
                assert_eq!(answer_flow, flow_id, "OPTIONS answered on another flow");
                break;
            }
        }
    }

    coordinator.shutdown();
    server.close().await.unwrap();
}

#[test]
fn websocket_outbound_sets_route_contact_mode_and_keepalive() {
    let config = Config::local("alice", 5060).with_websocket_outbound(
        WebSocketOutbound::new("wss://pbx.example.com:8089/ws")
            .unwrap()
            .with_keepalive(Duration::from_secs(40)),
    );
    assert_eq!(
        config.outbound_proxy_uri.as_deref(),
        Some("sip:pbx.example.com:8089;transport=wss;lr")
    );
    assert_eq!(
        config.sip_contact_mode,
        SipContactMode::RegisteredFlowSymmetric
    );
    assert_eq!(config.outbound_keepalive_interval_secs, 40);
    assert!(config.validate().is_ok());

    let disabled = Config::local("alice", 5060).with_websocket_outbound(
        WebSocketOutbound::new("ws://pbx.example.com/ws")
            .unwrap()
            .without_keepalive(),
    );
    assert_eq!(disabled.outbound_keepalive_interval_secs, 0);
}

#[tokio::test]
async fn endpoint_builder_rejects_a_second_proxy_or_transport() {
    let outbound = WebSocketOutbound::new("ws://127.0.0.1:9/ws").unwrap();
    let both = rvoip_sip::Endpoint::builder()
        .outbound_proxy("sip:proxy.example.com;lr")
        .websocket_outbound(outbound.clone())
        .build()
        .await;
    assert!(matches!(both, Err(rvoip_sip::SessionError::ConfigError(_))));

    let tcp = rvoip_sip::Endpoint::builder()
        .transport(rvoip_sip::EndpointTransport::Tcp)
        .websocket_outbound(outbound)
        .build()
        .await;
    assert!(matches!(tcp, Err(rvoip_sip::SessionError::ConfigError(_))));
}
