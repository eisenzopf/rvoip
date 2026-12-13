//! Outbound SIP over WebSocket (RFC 7118) through a `ws://` URL, against the
//! in-tree WebSocket listener standing in for the WebSocket SIP server.
//!
//! The URL is the outbound proxy: REGISTER keeps its `sip:` Request-URI,
//! carries the URL as its first Route, and travels over the one connection
//! the outbound-only transport opened. A request the server sends back on
//! that connection is answered on it. Per RFC 7118 §5 the client's Via
//! sent-by and Contact use one random `<token>.invalid` host, never the local
//! bind address.

#[path = "support/free_port.rs"]
mod free_port;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use free_port::coordinator_on_free_udp_port;
use rvoip_sip::{Config, SipContactMode, UnifiedCoordinator, WebSocketOutbound};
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

/// Next request of `method` from the server's event stream.
async fn next_request(
    events: &mut mpsc::Receiver<TransportEvent>,
    method: rvoip_sip_core::Method,
) -> (String, SocketAddr, TransportFlowId) {
    loop {
        let (message, source, flow_id) = next_message(events).await;
        if matches!(&message, Message::Request(request) if request.method == method) {
            break (message.to_string(), source, flow_id);
        }
    }
}

/// A 200 OK built from the request's own header lines.
fn ok_for(request_text: &str, contact_suffix: &str) -> Message {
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
            "contact" if !contact_suffix.is_empty() => {
                response.push_str(line);
                response.push_str(contact_suffix);
                response.push_str("\r\n");
            }
            _ => {}
        }
    }
    response.push_str("Content-Length: 0\r\n\r\n");
    rvoip_sip_core::parse_message(response.as_bytes()).expect("synthesized 200 OK parses")
}

/// The first header line named `name` in a rendered message.
fn header_line<'a>(text: &'a str, name: &str) -> &'a str {
    text.split("\r\n")
        .find(|line| {
            line.split(':')
                .next()
                .is_some_and(|header| header.trim().eq_ignore_ascii_case(name))
        })
        .unwrap_or_else(|| panic!("message has no {name}: {text}"))
}

/// The port-less `.invalid` sent-by host of a `SIP/2.0/WS <host>;…` Via.
fn invalid_sent_by(text: &str) -> String {
    let via = header_line(text, "via");
    let sent_by = via
        .split_once("SIP/2.0/WS ")
        .unwrap_or_else(|| panic!("Via must name the WS transport: {via}"))
        .1
        .split(';')
        .next()
        .unwrap()
        .trim()
        .to_string();
    let token = sent_by
        .strip_suffix(".invalid")
        .unwrap_or_else(|| panic!("Via sent-by must be an .invalid host: {via}"));
    assert!(
        !token.is_empty() && !token.contains(':') && !token.contains('.'),
        "Via sent-by must be one port-less token label: {via}"
    );
    sent_by
}

/// Via and Contact name the `.invalid` host and never the local bind address.
fn assert_invalid_identity(text: &str, sip_port: u16) -> String {
    let host = invalid_sent_by(text);
    let contact = header_line(text, "contact");
    assert!(
        contact.contains(&format!("<sip:alice@{host};transport=ws>")),
        "Contact must be the .invalid host with transport=ws: {text}"
    );
    for line in [header_line(text, "via"), contact] {
        assert!(
            !line.contains(&format!(":{sip_port}")) && !line.contains("127.0.0.1"),
            "the local bind address must not appear in Via or Contact: {line}"
        );
    }
    host
}

/// Start the in-tree WS listener and a coordinator whose outbound URL
/// points at it.
async fn start() -> (
    Arc<UnifiedCoordinator>,
    u16,
    WebSocketTransport,
    mpsc::Receiver<TransportEvent>,
    u16,
) {
    let (server, server_events) =
        WebSocketTransport::bind("127.0.0.1:0".parse().unwrap(), false, None, None, None)
            .await
            .expect("bind the in-tree WebSocket listener");
    let ws_port = server.local_addr().unwrap().port();
    let outbound =
        WebSocketOutbound::new(format!("ws://127.0.0.1:{ws_port}/ws")).expect("valid ws:// URL");
    let (coordinator, sip_port) =
        coordinator_on_free_udp_port("start WebSocket outbound coordinator", |port| {
            Config::local("alice", port).with_websocket_outbound(outbound.clone())
        })
        .await;
    (coordinator, sip_port, server, server_events, ws_port)
}

/// REGISTER over the URL's flow and answer it; returns the REGISTER text and
/// the flow route.
async fn register(
    coordinator: &Arc<UnifiedCoordinator>,
    sip_port: u16,
    server: &WebSocketTransport,
    server_events: &mut mpsc::Receiver<TransportEvent>,
) -> (String, TransportRoute, TransportFlowId) {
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
    let (text, source, flow_id) =
        next_request(server_events, rvoip_sip_core::Method::Register).await;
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
    (text, flow, flow_id)
}

#[tokio::test]
async fn register_and_inbound_requests_share_the_websocket_flow() {
    let (coordinator, sip_port, server, mut server_events, ws_port) = start().await;
    let (text, flow, flow_id) = register(&coordinator, sip_port, &server, &mut server_events).await;

    // REGISTER keeps a SIP Request-URI, routes through the URL, and names
    // the client only by its .invalid host (RFC 7118 §5).
    assert!(
        text.starts_with(&format!("REGISTER sip:127.0.0.1:{sip_port} SIP/2.0\r\n")),
        "REGISTER Request-URI must stay a SIP URI: {text}"
    );
    assert!(
        text.to_ascii_lowercase().contains(&format!(
            "\r\nroute: <sip:127.0.0.1:{ws_port};transport=ws;lr>"
        )),
        "REGISTER must route through the WebSocket URL: {text}"
    );
    let host = assert_invalid_identity(&text, sip_port);

    // The server reaches the client at its .invalid Contact over the same
    // connection; nothing resolves that host, and the answer comes back on
    // the flow.
    let options = format!(
        "OPTIONS sip:alice@{host};transport=ws SIP/2.0\r\n\
         Via: SIP/2.0/WS 127.0.0.1:{ws_port};branch=z9hG4bK-ws-outbound-options\r\n\
         Max-Forwards: 70\r\n\
         From: <sip:server@127.0.0.1>;tag=server\r\n\
         To: <sip:alice@{host}>\r\n\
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

/// One client keeps one `.invalid` host: REGISTER and a later INVITE carry
/// the same Via sent-by and Contact host, on the same flow.
#[tokio::test]
async fn invalid_host_is_stable_across_register_and_invite() {
    let (coordinator, sip_port, server, mut server_events, _ws_port) = start().await;
    let (register_text, _flow, register_flow) =
        register(&coordinator, sip_port, &server, &mut server_events).await;
    let register_host = assert_invalid_identity(&register_text, sip_port);

    let invite = tokio::spawn({
        let coordinator = coordinator.clone();
        async move {
            coordinator
                .invite(None, "sip:bob@pbx.example.invalid")
                .send()
                .await
        }
    });
    let (invite_text, _, invite_flow) =
        next_request(&mut server_events, rvoip_sip_core::Method::Invite).await;
    let invite_host = assert_invalid_identity(&invite_text, sip_port);
    assert_eq!(
        invite_host, register_host,
        "one client must keep one .invalid host"
    );
    assert_eq!(
        invite_flow, register_flow,
        "INVITE must reuse the REGISTER flow"
    );

    invite.abort();
    coordinator.shutdown();
    server.close().await.unwrap();
}

/// A response to `request_text` with `status_line`, the request's Via set
/// carrying `received=<public>;rport=<port>` on the top entry (what a real
/// WebSocket server reports for the connection), and `extra` header lines.
fn respond_with_rport(request_text: &str, status_line: &str, extra: &str) -> Message {
    let mut response = format!("SIP/2.0 {status_line}\r\n");
    let mut top_via = true;
    for line in request_text.split("\r\n").skip(1) {
        let name = line
            .split(':')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        match name.as_str() {
            "via" if top_via => {
                top_via = false;
                let params: Vec<&str> = line
                    .split(';')
                    .filter(|param| !param.trim().eq_ignore_ascii_case("rport"))
                    .collect();
                response.push_str(&params.join(";"));
                response.push_str(";received=203.0.113.5;rport=54012\r\n");
            }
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
            _ => {}
        }
    }
    response.push_str(extra);
    response.push_str("Content-Length: 0\r\n\r\n");
    rvoip_sip_core::parse_message(response.as_bytes()).expect("synthesized response parses")
}

/// Real WebSocket servers answer with `received`/`rport` naming the
/// connection's ephemeral TCP endpoint. That must never turn the `.invalid`
/// Contact back into an address: the auth-retried REGISTER keeps it, and the
/// CANCEL and ACK of a cancelled INVITE carry the `.invalid` WS Via on the
/// same flow.
#[tokio::test]
async fn auth_retry_keeps_the_invalid_contact_despite_rport() {
    let (coordinator, sip_port, server, mut server_events, _ws_port) = start().await;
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

    let (first, source, flow_id) =
        next_request(&mut server_events, rvoip_sip_core::Method::Register).await;
    let host = assert_invalid_identity(&first, sip_port);
    let flow = TransportRoute::new(source)
        .with_transport_type(TransportType::Ws)
        .with_flow_id(flow_id);
    server
        .send_message_on_route(
            respond_with_rport(
                &first,
                "401 Unauthorized",
                "WWW-Authenticate: Digest realm=\"ws.test\", nonce=\"ws-nonce-1\", algorithm=MD5, qop=\"auth\"\r\n",
            ),
            flow.clone(),
        )
        .await
        .expect("challenge REGISTER on its flow");

    let (retry, _, retry_flow) =
        next_request(&mut server_events, rvoip_sip_core::Method::Register).await;
    assert!(
        header_line(&retry, "authorization").contains("Digest"),
        "the retried REGISTER must answer the challenge: {retry}"
    );
    assert_eq!(assert_invalid_identity(&retry, sip_port), host);
    assert!(
        !retry.contains("203.0.113.5") && !retry.contains("54012"),
        "received/rport must not reach the retried REGISTER: {retry}"
    );
    assert_eq!(retry_flow, flow_id, "the retry must reuse the flow");
    let contact = header_line(&retry, "contact").to_string();
    server
        .send_message_on_route(
            respond_with_rport(&retry, "200 OK", &format!("{contact};expires=300\r\n")),
            flow.clone(),
        )
        .await
        .expect("accept REGISTER on its flow");
    let handle = timeout(Duration::from_secs(10), register)
        .await
        .expect("REGISTER did not complete")
        .expect("register task")
        .expect("REGISTER succeeds after the challenge");
    assert!(coordinator.is_registered(&handle).await.unwrap());

    // After two rport observations, an INVITE still names the .invalid host.
    let call_id = timeout(
        Duration::from_secs(10),
        coordinator
            .invite(None, "sip:bob@pbx.example.invalid")
            .send(),
    )
    .await
    .expect("INVITE send timed out")
    .expect("INVITE send");
    let (invite, _, invite_flow) =
        next_request(&mut server_events, rvoip_sip_core::Method::Invite).await;
    assert_eq!(assert_invalid_identity(&invite, sip_port), host);
    assert!(!invite.contains("203.0.113.5"), "{invite}");
    assert_eq!(invite_flow, flow_id);
    server
        .send_message_on_route(respond_with_rport(&invite, "180 Ringing", ""), flow.clone())
        .await
        .expect("ring on the flow");

    // Cancel the ringing call: CANCEL, then the ACK for the 487.
    tokio::time::sleep(Duration::from_millis(200)).await;
    coordinator.hangup(&call_id).await.expect("cancel the call");
    let (cancel, _, cancel_flow) =
        next_request(&mut server_events, rvoip_sip_core::Method::Cancel).await;
    assert_eq!(invalid_sent_by(&cancel), host, "CANCEL Via: {cancel}");
    assert_eq!(cancel_flow, flow_id);
    server
        .send_message_on_route(respond_with_rport(&cancel, "200 OK", ""), flow.clone())
        .await
        .expect("accept CANCEL");
    server
        .send_message_on_route(
            respond_with_rport(&invite, "487 Request Terminated", ""),
            flow.clone(),
        )
        .await
        .expect("terminate INVITE");
    let (ack, _, ack_flow) = next_request(&mut server_events, rvoip_sip_core::Method::Ack).await;
    assert_eq!(invalid_sent_by(&ack), host, "ACK Via: {ack}");
    assert!(!ack.contains("203.0.113.5"), "{ack}");
    assert_eq!(ack_flow, flow_id);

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

    // The WebSocket transport only carries requests routed to a ws/wss next
    // hop: a different (or missing) proxy is a configuration error.
    let mut rerouted = disabled.clone();
    rerouted.outbound_proxy_uri = Some("sip:proxy.example.com;transport=udp;lr".into());
    assert!(matches!(
        rerouted.validate(),
        Err(rvoip_sip::SessionError::ConfigError(_))
    ));
    let mut unrouted = disabled.clone();
    unrouted.outbound_proxy_uri = None;
    assert!(unrouted.validate().is_err());
    let mut secure_mismatch = config.clone();
    secure_mismatch.outbound_proxy_uri = Some("sip:pbx.example.com:8089;transport=ws;lr".into());
    assert!(secure_mismatch.validate().is_err());
    assert!(disabled.validate().is_ok());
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
