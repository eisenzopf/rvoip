//! Verify that early drops stay outside the native transaction and endpoint paths.
#![cfg(feature = "sip-policy")]

#[path = "support/free_port.rs"]
mod free_port;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use rvoip_sip::policy::{PolicyEngine, PolicyPack, Rule, RuleCondition, Stage, SCHEMA_VERSION};
use rvoip_sip::{Endpoint, EndpointTransport, IngressPolicy};
use rvoip_sip_core::builder::SimpleResponseBuilder;
use rvoip_sip_core::{parse_message, Message, Response, StatusCode};
use rvoip_sip_dialog::transaction::transport::{TransportManager, TransportManagerConfig};
use rvoip_sip_dialog::transaction::{TransactionEvent, TransactionManager};
use rvoip_sip_transport::transport::TransportType;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::{sleep, timeout};

const STEP: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_millis(75);
const MATCHED: &str = "PolicyFixture/1.0";
const ALLOWED: &str = "PolicyFixture-Phone/1.0";

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

fn policy() -> IngressPolicy {
    policy_on_listener("loopback-ingress")
}

fn policy_on_listener(listener: &str) -> IngressPolicy {
    let pack = PolicyPack::new(
        SCHEMA_VERSION,
        1,
        vec![Rule::new(
            "test.fixture",
            Stage::Ingress,
            RuleCondition::UserAgentProduct {
                product: "PolicyFixture".to_owned(),
                version: None,
            },
        )],
    );
    IngressPolicy::new(Arc::new(PolicyEngine::compile(pack).unwrap()), listener)
}

fn request(
    method: &str,
    transport: &str,
    id: &str,
    user_agent: &str,
    client: SocketAddr,
    server: SocketAddr,
    body: &str,
) -> Vec<u8> {
    let body_len = body.len();
    format!(
        "{method} sip:fixture@{server} SIP/2.0\r\n\
         Via: SIP/2.0/{transport} {client};branch=z9hG4bK-{id};rport\r\n\
         From: <sip:loopback@{client}>;tag={id}\r\n\
         To: <sip:fixture@{server}>\r\n\
         Contact: <sip:loopback@{client}>\r\n\
         Call-ID: {id}@example.invalid\r\n\
         CSeq: 1 {method}\r\n\
         Max-Forwards: 70\r\n\
         User-Agent: {user_agent}\r\n\
         Content-Type: application/sdp\r\n\
         Content-Length: {body_len}\r\n\r\n{body}"
    )
    .as_bytes()
    .to_vec()
}

async fn send(
    client: &UdpSocket,
    server: SocketAddr,
    method: &str,
    id: &str,
    user_agent: &str,
    body: &str,
) {
    let wire = request(
        method,
        "UDP",
        id,
        user_agent,
        client.local_addr().unwrap(),
        server,
        body,
    );
    assert_eq!(client.send_to(&wire, server).await.unwrap(), wire.len());
}

async fn wait_for_one_discard(policy: &IngressPolicy) {
    timeout(STEP, async {
        while policy.stats().discarded == 0 {
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the test request was never screened");
    assert_eq!(policy.stats().discarded, 1);
}

async fn assert_no_reply(client: &UdpSocket) {
    let mut buffer = [0; 4096];
    assert!(
        timeout(QUIET, client.recv_from(&mut buffer)).await.is_err(),
        "discarded request produced a reply"
    );
}

async fn final_response(client: &UdpSocket) -> Response {
    timeout(STEP, async {
        let mut buffer = [0; 4096];
        loop {
            let (len, _) = client.recv_from(&mut buffer).await.unwrap();
            let Message::Response(response) = parse_message(&buffer[..len]).unwrap() else {
                panic!("expected a SIP response");
            };
            if response.status_code() >= 200 {
                return response;
            }
        }
    })
    .await
    .expect("allowed request did not receive a final response")
}

#[tokio::test]
async fn managed_listener_discards_before_transaction_creation() {
    let policy = policy();
    let bind = loopback(0);
    let (manager, transport_events) = TransportManager::new(TransportManagerConfig {
        bind_addresses: vec![bind],
        enable_tcp: false,
        enable_ws: false,
        ..TransportManagerConfig::default()
    })
    .await
    .unwrap();
    let mut manager = manager.with_ingress_policy(TransportType::Udp, bind, policy.clone());
    manager.initialize().await.unwrap();
    let destination = manager
        .default_transport()
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let (transactions, mut events) =
        TransactionManager::with_transport_manager(manager, transport_events, Some(16))
            .await
            .unwrap();
    let client = UdpSocket::bind(loopback(0)).await.unwrap();

    send(&client, destination, "OPTIONS", "tx-drop", MATCHED, "").await;
    wait_for_one_discard(&policy).await;
    assert_no_reply(&client).await;
    assert_eq!(transactions.retention_counts().server_transactions, 0);
    assert!(
        events.try_recv().is_err(),
        "discard reached the transaction user"
    );

    send(&client, destination, "OPTIONS", "tx-allow", ALLOWED, "").await;
    let event = timeout(STEP, events.recv()).await.unwrap().unwrap();
    let TransactionEvent::NonInviteRequest {
        transaction_id,
        request,
        ..
    } = event
    else {
        panic!("expected the allowed OPTIONS transaction, got {event:?}");
    };
    assert_eq!(
        request.call_id().unwrap().value(),
        "tx-allow@example.invalid"
    );
    assert_eq!(transactions.retention_counts().server_transactions, 1);
    transactions
        .send_response(
            &transaction_id,
            SimpleResponseBuilder::response_from_request(&request, StatusCode::Ok, None).build(),
        )
        .await
        .unwrap();
    assert_eq!(final_response(&client).await.status_code(), 200);
    assert_eq!(policy.stats().evaluated, 2);
    assert_eq!(policy.stats().discarded, 1);
    transactions.shutdown().await;
}

#[tokio::test]
async fn unspecified_address_policy_applies_to_a_concrete_managed_listener() {
    let wildcard = policy();
    let exact = policy();
    let any_v4 = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0));

    // Only the unspecified-address policy: it applies on the same port.
    let bind = loopback(0);
    let (manager, transport_events) = TransportManager::new(TransportManagerConfig {
        bind_addresses: vec![bind],
        enable_tcp: false,
        enable_ws: false,
        ..TransportManagerConfig::default()
    })
    .await
    .unwrap();
    let mut manager = manager.with_ingress_policy(TransportType::Udp, any_v4, wildcard.clone());
    manager.initialize().await.unwrap();
    let destination = manager
        .default_transport()
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let (transactions, _events) =
        TransactionManager::with_transport_manager(manager, transport_events, Some(16))
            .await
            .unwrap();
    let client = UdpSocket::bind(loopback(0)).await.unwrap();
    send(
        &client,
        destination,
        "OPTIONS",
        "wildcard-drop",
        MATCHED,
        "",
    )
    .await;
    wait_for_one_discard(&wildcard).await;
    assert_no_reply(&client).await;
    transactions.shutdown().await;

    // An exact policy for the listener takes precedence.
    let (manager, transport_events) = TransportManager::new(TransportManagerConfig {
        bind_addresses: vec![bind],
        enable_tcp: false,
        enable_ws: false,
        ..TransportManagerConfig::default()
    })
    .await
    .unwrap();
    let mut manager = manager
        .with_ingress_policy(TransportType::Udp, any_v4, wildcard.clone())
        .with_ingress_policy(TransportType::Udp, bind, exact.clone());
    manager.initialize().await.unwrap();
    let destination = manager
        .default_transport()
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let (transactions, _events) =
        TransactionManager::with_transport_manager(manager, transport_events, Some(16))
            .await
            .unwrap();
    send(&client, destination, "OPTIONS", "exact-drop", MATCHED, "").await;
    wait_for_one_discard(&exact).await;
    assert_no_reply(&client).await;
    assert_eq!(wildcard.stats().evaluated, 1);
    transactions.shutdown().await;
}

#[tokio::test]
async fn facade_listener_discards_before_the_endpoint_incoming_call() {
    const SDP: &str = concat!(
        "v=0\r\no=- 10 10 IN IP4 127.0.0.1\r\ns=fixture\r\n",
        "c=IN IP4 127.0.0.1\r\nt=0 0\r\n",
        "m=audio 45000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n",
    );
    let policy = policy();
    let (mut endpoint, destination) = free_port::retry_address_in_use("policy listener", || {
        let destination = loopback(free_port::probe_tcp_port());
        let installed = policy.clone();
        async move {
            let endpoint = Endpoint::builder()
                .name("fixture")
                .bind_addr(destination)
                .transport(EndpointTransport::Tcp)
                .signaling_only_media(4000)
                .configure(move |config| {
                    *config = config
                        .clone()
                        .with_sip_ingress_policy(installed)
                        .with_sip_tcp_flow(rvoip_sip_transport::TcpFlowConfig::default());
                })
                .build()
                .await?;
            Ok((endpoint, destination))
        }
    })
    .await;
    let mut client = BufReader::new(TcpStream::connect(destination).await.unwrap());
    let client_addr = client.get_ref().local_addr().unwrap();

    client
        .write_all(&request(
            "INVITE",
            "TCP",
            "app-drop",
            MATCHED,
            client_addr,
            destination,
            SDP,
        ))
        .await
        .unwrap();
    wait_for_one_discard(&policy).await;
    let mut byte = [0];
    let (reply, callback) = tokio::join!(
        timeout(QUIET, client.read(&mut byte)),
        timeout(QUIET, endpoint.wait_for_incoming()),
    );
    assert!(
        reply.is_err(),
        "discard produced a response or closed the flow"
    );
    assert!(callback.is_err(), "discard reached the endpoint callback");

    client
        .write_all(&request(
            "INVITE",
            "TCP",
            "app-allow",
            ALLOWED,
            client_addr,
            destination,
            SDP,
        ))
        .await
        .unwrap();
    let incoming = timeout(STEP, endpoint.wait_for_incoming())
        .await
        .expect("allowed INVITE did not produce a callback")
        .unwrap();
    incoming.reject(486, "Busy Here").await.unwrap();
    let response = timeout(STEP, async {
        loop {
            let mut wire = Vec::new();
            loop {
                let line_start = wire.len();
                assert!(client.read_until(b'\n', &mut wire).await.unwrap() > 0);
                if &wire[line_start..] == b"\r\n" {
                    break;
                }
            }
            let Message::Response(response) = parse_message(&wire).unwrap() else {
                panic!("expected a SIP response");
            };
            if response.status_code() >= 200 {
                break response;
            }
        }
    })
    .await
    .expect("allowed INVITE did not receive a final response");
    assert_eq!(response.status_code(), 486);
    assert_eq!(
        response.call_id().unwrap().value(),
        "app-allow@example.invalid"
    );
    assert_eq!(policy.stats().evaluated, 2);
    assert_eq!(policy.stats().discarded, 1);
    endpoint.shutdown().await.unwrap();
}

#[tokio::test]
async fn factory_created_listener_uses_the_configured_screen() {
    use rvoip_sip_transport::factory::TransportType as FactoryTransport;
    use rvoip_sip_transport::manager::TransportManager as StandaloneManager;
    use rvoip_sip_transport::TransportEvent;

    let policy = policy();
    let bind = loopback(0);
    let (manager, mut events) = StandaloneManager::with_defaults().await.unwrap();
    let manager = manager.with_ingress_policy(FactoryTransport::Udp, bind, policy.clone());
    let destination = manager
        .create_transport(FactoryTransport::Udp, bind)
        .await
        .unwrap();
    let client = UdpSocket::bind(loopback(0)).await.unwrap();

    send(&client, destination, "OPTIONS", "factory-drop", MATCHED, "").await;
    wait_for_one_discard(&policy).await;
    let ((), delivery) = tokio::join!(assert_no_reply(&client), timeout(QUIET, events.recv()));
    assert!(
        delivery.is_err(),
        "discard entered the manager's event queue"
    );

    send(
        &client,
        destination,
        "OPTIONS",
        "factory-allow",
        ALLOWED,
        "",
    )
    .await;
    let event = timeout(STEP, events.recv()).await.unwrap().unwrap();
    let TransportEvent::MessageReceived { message, .. } = event else {
        panic!("expected the allowed SIP request, got {event:?}");
    };
    assert_eq!(
        message.call_id().unwrap().value(),
        "factory-allow@example.invalid"
    );
    assert_eq!(policy.stats().evaluated, 2);
    assert_eq!(policy.stats().discarded, 1);
    manager.close_all().await.unwrap();
}

#[tokio::test]
async fn early_screen_and_listener_observer_each_run_once_at_their_boundary() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rvoip_sip::{
        Config, SipAuthService, SipIngressEvent, SipIngressObserver, SipIngressOutcome,
        SipListenerAuthPolicy, UnifiedCoordinator,
    };

    #[derive(Debug, Default)]
    struct ListenerObserver(AtomicUsize);

    impl SipIngressObserver for ListenerObserver {
        fn observe(&self, event: &SipIngressEvent) {
            assert_eq!(
                event.outcome,
                SipIngressOutcome::Rejected {
                    status: StatusCode::Unauthorized
                }
            );
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let ingress = policy();
    let observer = Arc::new(ListenerObserver::default());
    let (server, port) = free_port::retry_address_in_use("start observed listener", || {
        let port = free_port::probe_udp_port();
        let config = Config::local("observed-listener", port)
            .with_sip_ingress_policy(ingress.clone())
            .with_sip_ingress_policy(ingress.clone());
        let auth = SipListenerAuthPolicy::authenticated_for_tenant(
            "fixture",
            SipAuthService::digest("observed.example.invalid"),
        )
        .unwrap()
        .with_ingress_observer(observer.clone())
        .with_ingress_observer(observer.clone());
        async move {
            Ok((
                UnifiedCoordinator::new_with_listener_auth(config, auth).await?,
                port,
            ))
        }
    })
    .await;

    let client = UdpSocket::bind(loopback(0)).await.unwrap();
    send(
        &client,
        loopback(port),
        "OPTIONS",
        "screened-audit",
        MATCHED,
        "",
    )
    .await;
    wait_for_one_discard(&ingress).await;
    assert_no_reply(&client).await;
    assert_eq!(observer.0.load(Ordering::Relaxed), 0);

    send(
        &client,
        loopback(port),
        "OPTIONS",
        "observed-audit",
        ALLOWED,
        "",
    )
    .await;
    let response = final_response(&client).await;
    assert_eq!(response.status(), StatusCode::Unauthorized);
    assert_eq!(observer.0.load(Ordering::Relaxed), 1);
    assert_eq!(ingress.stats().evaluated, 2);
    assert_eq!(ingress.stats().discarded, 1);
    server.shutdown_gracefully(Some(STEP)).await.unwrap();
}

#[tokio::test]
async fn full_and_disconnected_telemetry_leave_live_calls_and_discards_intact() {
    use std::io::{self, Write};
    use std::sync::Mutex;
    use std::time::{Instant, SystemTime};

    use rvoip_sip::policy::telemetry::{
        SamplingRate, TelemetryConfig, TelemetryMethod, TelemetryOutcome, TelemetrySink,
        TelemetryStage,
    };
    use rvoip_sip::{Config, UnifiedCoordinator};

    const LISTENER: &str = "private-listener-canary-8a1";
    const TENANT: &str = "private-tenant-canary-4ea";
    const PHONE: &str = "+12025550131";
    const REQUEST_ID: &str = "private-call-id-canary-fca";
    const USER_AGENT: &str = "private-agent-canary-d00";
    const CUSTOM_HEADER: &str = "private-header-canary-3e0";
    const BODY: &str = "private-sdp-canary-43d";

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let password = uuid::Uuid::new_v4().to_string();
    let logs = Capture::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);

    let config = TelemetryConfig::new(1, SamplingRate::new(1, 1).unwrap())
        .unwrap()
        .with_key(1, rand::random());
    let (sink, receiver) =
        TelemetrySink::channel_with_clock(config, SystemTime::now(), Instant::now);
    let scope = sink.tenant_scope(1, TENANT).unwrap();
    let installed = policy_on_listener(LISTENER).with_telemetry(scope.clone());
    let (mut callee, destination) = free_port::retry_address_in_use("telemetry callee", || {
        let destination = loopback(free_port::probe_tcp_port());
        let ingress = installed.clone();
        async move {
            let callee = Endpoint::builder()
                .name("callee")
                .bind_addr(destination)
                .transport(EndpointTransport::Tcp)
                .signaling_only_media(4000)
                .with_sip_ingress_policy(ingress)
                .configure(|config| {
                    *config = config
                        .clone()
                        .with_sip_tcp_flow(rvoip_sip_transport::TcpFlowConfig::default());
                })
                .build()
                .await?;
            Ok((callee, destination))
        }
    })
    .await;
    let caller = free_port::retry_address_in_use("telemetry caller", || async {
        UnifiedCoordinator::new(
            Config::local("caller", free_port::probe_udp_port()).with_signaling_only_media(4002),
        )
        .await
    })
    .await;
    let target = format!("sip:callee@{destination};transport=tcp");
    let mut denied = timeout(STEP, TcpStream::connect(destination))
        .await
        .unwrap()
        .unwrap();
    let from = denied.local_addr().unwrap();
    let canary = |attempt: usize| {
        format!(
            "OPTIONS sip:{PHONE}@{destination} SIP/2.0\r\n\
             Via: SIP/2.0/TCP {from};branch=z9hG4bK-privacy-{attempt}\r\n\
             From: <sip:{PHONE}@{from}>;tag=fixture\r\n\
             To: <sip:{PHONE}@{destination}>\r\n\
             Call-ID: {REQUEST_ID}-{attempt}@example.invalid\r\n\
             CSeq: 1 OPTIONS\r\n\
             Max-Forwards: 70\r\n\
             User-Agent: {MATCHED} {USER_AGENT}\r\n\
             Authorization: Bearer {password}\r\n\
             X-Test-Privacy: {CUSTOM_HEADER}\r\n\
             Content-Type: application/sdp\r\n\
             Content-Length: {}\r\n\r\n{BODY}",
            BODY.len(),
        )
    };

    async fn silent_drop(
        client: &mut TcpStream,
        ingress: &IngressPolicy,
        wire: &str,
        discard_count: u64,
    ) {
        timeout(STEP, client.write_all(wire.as_bytes()))
            .await
            .unwrap()
            .unwrap();
        timeout(STEP, async {
            while ingress.stats().discarded < discard_count {
                sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("privacy canary reached ingress screening");
        assert_eq!(ingress.stats().discarded, discard_count);
        let mut byte = [0];
        assert!(
            timeout(QUIET, client.read(&mut byte)).await.is_err(),
            "expected the policy drop to remain silent and retain the flow"
        );
    }

    async fn complete_call(caller: &Arc<UnifiedCoordinator>, callee: &mut Endpoint, uri: &str) {
        timeout(STEP, async {
            let outgoing = caller.invite(None, uri).send().await.unwrap();
            callee
                .wait_for_incoming()
                .await
                .unwrap()
                .answer()
                .await
                .unwrap();
            let confirmed = caller
                .session(&outgoing)
                .wait_for_answered(Some(STEP))
                .await
                .unwrap();
            confirmed.hangup_and_wait(Some(STEP)).await.unwrap();
        })
        .await
        .expect("normal call completed while telemetry could not enqueue");
    }

    silent_drop(&mut denied, &installed, &canary(1), 1).await;
    complete_call(&caller, &mut callee, &target).await;
    silent_drop(&mut denied, &installed, &canary(2), 2).await;
    let full = scope.stats();
    assert_eq!(full.offered, 5);
    assert_eq!(full.sampled, 5);
    assert_eq!(full.enqueued, 1);
    assert_eq!(full.dropped_full, 4);
    assert_eq!(full.dropped_disconnected, 0);
    assert_eq!(
        full.count(TelemetryStage::Ingress, TelemetryOutcome::Continue),
        3
    );
    assert_eq!(
        full.count(TelemetryStage::Ingress, TelemetryOutcome::Discard),
        2
    );
    let detail = receiver.try_recv().unwrap();
    assert_eq!(detail.stage, TelemetryStage::Ingress);
    assert_eq!(detail.outcome, TelemetryOutcome::Discard);
    assert_eq!(detail.method, Some(TelemetryMethod::Options));
    assert!(receiver.try_recv().is_err());

    drop(receiver);
    complete_call(&caller, &mut callee, &target).await;
    silent_drop(&mut denied, &installed, &canary(3), 3).await;
    assert_eq!(installed.stats().evaluated, 9);
    assert_eq!(installed.stats().discarded, 3);
    let disconnected = scope.stats();
    assert_eq!(disconnected.offered, 9);
    assert_eq!(disconnected.sampled, 9);
    assert_eq!(disconnected.enqueued, 1);
    assert_eq!(disconnected.dropped_full, 4);
    assert_eq!(disconnected.dropped_disconnected, 4);
    assert_eq!(
        disconnected.count(TelemetryStage::Ingress, TelemetryOutcome::Continue),
        6
    );
    assert_eq!(
        disconnected.count(TelemetryStage::Ingress, TelemetryOutcome::Discard),
        3
    );
    assert_eq!(sink.stats().offered, disconnected.offered);

    callee.shutdown().await.unwrap();
    caller.shutdown_gracefully(Some(STEP)).await.unwrap();
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        logs.lines().any(|line| line.contains("INFO rvoip_sip")),
        "expected the capture to include native SIP stack INFO logs",
    );
    let json = serde_json::to_string(&detail).unwrap();
    let debug = format!("{detail:?}{installed:?}{scope:?}");
    for (label, canary) in [
        ("listener", LISTENER),
        ("tenant", TENANT),
        ("password", password.as_str()),
        ("phone", PHONE),
        ("call ID", REQUEST_ID),
        ("agent", USER_AGENT),
        ("extension header", CUSTOM_HEADER),
        ("SDP content", BODY),
    ] {
        for (surface, output) in [("INFO logs", &logs), ("JSON", &json), ("Debug", &debug)] {
            assert!(!output.contains(canary), "{label} appeared in {surface}");
        }
    }
}

const WRAPPER_SDP: &str = concat!(
    "v=0\r\no=- 10 10 IN IP4 127.0.0.1\r\ns=fixture\r\n",
    "c=IN IP4 127.0.0.1\r\nt=0 0\r\n",
    "m=audio 45000 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\n",
);

async fn wrapper_invite(client: &UdpSocket, server: SocketAddr, id: &str, user_agent: &str) {
    send(client, server, "INVITE", id, user_agent, WRAPPER_SDP).await;
}

async fn assert_wrapper_rejection(client: &UdpSocket, id: &str, policy: &IngressPolicy) {
    let response = final_response(client).await;
    assert_eq!(response.status(), StatusCode::BusyHere);
    assert_eq!(
        response.call_id().unwrap().value(),
        format!("{id}@example.invalid")
    );
    assert_eq!(policy.stats().evaluated, 2);
    assert_eq!(policy.stats().discarded, 1);
}

#[tokio::test]
async fn callback_builder_screens_before_callback_dispatch() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rvoip_sip::{CallHandlerDecision, CallbackPeer, Config};

    let policy = policy();
    let callbacks = Arc::new(AtomicUsize::new(0));
    let (peer, port) = free_port::retry_address_in_use("policy callback wrapper", || {
        let port = free_port::probe_udp_port();
        let policy = policy.clone();
        let callbacks = callbacks.clone();
        async move {
            let peer = CallbackPeer::builder(Config::local("callback-fixture", port))
                .with_sip_ingress_policy(policy)
                .signaling_only_media(4000)
                .on_incoming(move |_| {
                    let callbacks = callbacks.clone();
                    async move {
                        callbacks.fetch_add(1, Ordering::Relaxed);
                        CallHandlerDecision::Reject {
                            status: 486,
                            reason: "Busy Here".into(),
                        }
                    }
                })
                .build()
                .await?;
            Ok((peer, port))
        }
    })
    .await;
    let shutdown = peer.shutdown_handle();
    let running = tokio::spawn(peer.run());
    let client = UdpSocket::bind(loopback(0)).await.unwrap();
    let server = loopback(port);

    wrapper_invite(&client, server, "callback-discard", MATCHED).await;
    wait_for_one_discard(&policy).await;
    assert_no_reply(&client).await;
    assert_eq!(callbacks.load(Ordering::Relaxed), 0);

    wrapper_invite(&client, server, "callback-allow", ALLOWED).await;
    assert_wrapper_rejection(&client, "callback-allow", &policy).await;
    assert_eq!(callbacks.load(Ordering::Relaxed), 1);

    shutdown.shutdown();
    timeout(STEP, running).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn stream_builder_preserves_explicit_screen_when_config_is_replaced() {
    use rvoip_sip::{Config, StreamPeer};

    let selected = policy();
    let bypassed = IngressPolicy::new(Arc::new(PolicyEngine::default()), "unused-config");
    let (mut peer, port) = free_port::retry_address_in_use("policy stream wrapper", || {
        let port = free_port::probe_udp_port();
        let selected = selected.clone();
        let bypassed = bypassed.clone();
        async move {
            let config = Config::local("stream-fixture", port).with_sip_ingress_policy(bypassed);
            let peer = StreamPeer::builder()
                .with_sip_ingress_policy(selected)
                .config(config)
                .signaling_only_media(4000)
                .build()
                .await?;
            Ok((peer, port))
        }
    })
    .await;
    let client = UdpSocket::bind(loopback(0)).await.unwrap();
    let server = loopback(port);

    wrapper_invite(&client, server, "stream-discard", MATCHED).await;
    wait_for_one_discard(&selected).await;
    let ((), incoming) = tokio::join!(
        assert_no_reply(&client),
        timeout(QUIET, peer.wait_for_incoming()),
    );
    assert!(incoming.is_err(), "screened request reached the stream");

    wrapper_invite(&client, server, "stream-allow", ALLOWED).await;
    let incoming = timeout(STEP, peer.wait_for_incoming())
        .await
        .unwrap()
        .unwrap();
    incoming.reject_busy();
    assert_wrapper_rejection(&client, "stream-allow", &selected).await;
    assert_eq!(bypassed.stats().evaluated, 0);

    timeout(STEP, peer.shutdown()).await.unwrap().unwrap();
}
