//! Real loopback request and response baselines for the Endpoint receive path.

#[path = "support/free_port.rs"]
mod free_port;

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use free_port::{probe_tcp_port, probe_udp_port, retry_address_in_use};
use rvoip_sip::{
    Config, Endpoint, EndpointCallId, EndpointEvent, EndpointEvents, EndpointTransport,
    SipTraceDirection, UnifiedCoordinator,
};
use rvoip_sip_core::{CSeq, Method};
use tokio::time::timeout;

const STEP_TIMEOUT: Duration = Duration::from_secs(5);

async fn bounded<T>(step: &str, future: impl std::future::Future<Output = T>) -> T {
    timeout(STEP_TIMEOUT, future)
        .await
        .unwrap_or_else(|_| panic!("{step} timed out"))
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

struct Signal {
    direction: SipTraceDirection,
    cseq: CSeq,
    status: Option<u16>,
    call_id: String,
    local_addr: String,
    remote_addr: String,
}

impl Signal {
    fn from_trace(
        direction: SipTraceDirection,
        start_line: &str,
        raw_message: &str,
        call_id: Option<String>,
        local_addr: String,
        remote_addr: String,
    ) -> Self {
        let mut start = start_line.split_whitespace();
        let first = start.next().expect("SIP start line");
        let cseq: CSeq = raw_message
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("cseq"))
            .expect("trace CSeq")
            .1
            .trim()
            .parse()
            .expect("valid trace CSeq");
        let status = if first == "SIP/2.0" {
            Some(
                start
                    .next()
                    .expect("response status")
                    .parse()
                    .expect("valid response status"),
            )
        } else {
            assert_eq!(first, cseq.method().as_str());
            None
        };
        Self {
            direction,
            cseq,
            status,
            call_id: call_id.expect("trace Call-ID"),
            local_addr,
            remote_addr,
        }
    }

    fn assert_response_to(&self, request: &Self) {
        assert_eq!(self.direction, SipTraceDirection::Outbound);
        assert_eq!(request.direction, SipTraceDirection::Inbound);
        assert_eq!(self.cseq, request.cseq);
        assert_eq!(self.call_id, request.call_id);
        assert_eq!(self.local_addr, request.local_addr);
        assert_eq!(self.remote_addr, request.remote_addr);
    }
}

fn signal(
    messages: &[Signal],
    direction: SipTraceDirection,
    method: Method,
    status: Option<u16>,
) -> &Signal {
    let mut matches = messages.iter().filter(|message| {
        message.direction == direction
            && message.cseq.method() == &method
            && message.status == status
    });
    let found = matches.next().expect("expected SIP trace signal");
    assert!(
        matches.next().is_none(),
        "duplicate {direction:?} {method:?} {status:?} trace"
    );
    found
}

#[derive(Default)]
struct Observed {
    incoming: Vec<EndpointCallId>,
    ended: Vec<EndpointCallId>,
    messages: Vec<Signal>,
}

impl Observed {
    fn record(&mut self, event: EndpointEvent, transport: &str) {
        match event {
            EndpointEvent::IncomingCall(call) => self.incoming.push(call.id()),
            EndpointEvent::CallEnded { call_id, .. } => self.ended.push(call_id),
            EndpointEvent::SipTrace(trace) => {
                let mut start = trace.start_line.split_whitespace();
                let first = start.next().expect("SIP start line");
                if first == "SIP/2.0" && start.next() != Some("200") {
                    return;
                }
                assert!(
                    trace.transport.eq_ignore_ascii_case(transport),
                    "{first} used {} instead of {transport}",
                    trace.transport
                );
                self.messages.push(Signal::from_trace(
                    trace.direction,
                    &trace.start_line,
                    &trace.raw_message,
                    trace.sip_call_id,
                    trace.local_addr,
                    trace.remote_addr,
                ));
            }
            _ => {}
        }
    }

    async fn next(&mut self, events: &mut EndpointEvents, transport: &str) {
        let event = events
            .next()
            .await
            .expect("endpoint event delivery")
            .expect("endpoint event stream open");
        self.record(event, transport);
    }
}

async fn endpoint_flow(transport: EndpointTransport, transport_name: &str) {
    let (mut callee, callee_port) = retry_address_in_use("listen on callee", || {
        let callee_port = probe_tcp_port();
        async move {
            let callee = Endpoint::builder()
                .name("callee")
                .bind_addr(loopback(callee_port))
                .transport(transport)
                .signaling_only_media(4000)
                .enable_sip_trace()
                .build()
                .await?;
            Ok((callee, callee_port))
        }
    })
    .await;
    let caller = retry_address_in_use("listen on caller", || async {
        UnifiedCoordinator::new(
            Config::local("caller", probe_udp_port()).with_signaling_only_media(4002),
        )
        .await
    })
    .await;

    let mut events = callee.events().await.expect("subscribe before sending");
    let target = format!(
        "sip:callee@{};transport={transport_name}",
        loopback(callee_port)
    );
    let options = bounded("OPTIONS/200", caller.options(&target).send())
        .await
        .expect("OPTIONS response");
    assert_eq!(options.status_code, 200);

    let call = bounded("send INVITE", caller.invite(None, &target).send())
        .await
        .expect("INVITE sent");
    let incoming = bounded("deliver INVITE", callee.wait_for_incoming())
        .await
        .expect("incoming endpoint call");
    let callee_id = incoming.id();
    bounded("answer INVITE", incoming.answer())
        .await
        .expect("answer from endpoint");
    let active = bounded(
        "confirm answer",
        caller.session(&call).wait_for_answered(None),
    )
    .await
    .expect("caller observed the answer");

    let mut observed = Observed::default();
    bounded("observe ACK", async {
        while !observed.messages.iter().any(|message| {
            message.direction == SipTraceDirection::Inbound
                && message.cseq.method() == &Method::Ack
                && message.status.is_none()
        }) {
            observed.next(&mut events, transport_name).await;
        }
    })
    .await;
    bounded("send BYE", active.hangup_and_wait(Some(STEP_TIMEOUT)))
        .await
        .expect("caller observed teardown");
    bounded("observe BYE and call end", async {
        while observed.messages.len() < 7 || observed.ended.is_empty() {
            observed.next(&mut events, transport_name).await;
        }
    })
    .await;

    use SipTraceDirection::{Inbound, Outbound};
    // Transport traces publish in separate tasks. The wire awaits above
    // enforce call sequencing, while these assertions correlate observations
    // without relying on their arrival order in the event subscription.
    let messages = &observed.messages;
    assert_eq!(messages.len(), 7);
    for method in [Method::Options, Method::Invite, Method::Bye] {
        let request = signal(messages, Inbound, method.clone(), None);
        signal(messages, Outbound, method, Some(200)).assert_response_to(request);
    }
    let options_request = signal(messages, Inbound, Method::Options, None);
    assert_eq!(options_request.call_id, options.call_id.as_str());
    let invite = signal(messages, Inbound, Method::Invite, None);
    let ack = signal(messages, Inbound, Method::Ack, None);
    let bye = signal(messages, Inbound, Method::Bye, None);
    assert_ne!(options_request.call_id, invite.call_id);
    assert_eq!(ack.call_id, invite.call_id);
    assert_eq!(ack.cseq.sequence(), invite.cseq.sequence());
    assert_eq!(bye.call_id, invite.call_id);
    assert!(bye.cseq.sequence() > invite.cseq.sequence());
    let expected_call = std::slice::from_ref(&callee_id);
    assert_eq!(observed.incoming.as_slice(), expected_call);
    assert_eq!(observed.ended.as_slice(), expected_call);

    bounded("stop callee", callee.shutdown())
        .await
        .expect("callee shutdown");
    bounded(
        "stop caller",
        caller.shutdown_gracefully(Some(STEP_TIMEOUT)),
    )
    .await
    .expect("caller shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn endpoint_receives_options_and_complete_udp_dialog() {
    endpoint_flow(EndpointTransport::Udp, "udp").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn endpoint_receives_options_and_complete_tcp_dialog() {
    endpoint_flow(EndpointTransport::Tcp, "tcp").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bundled_registrar_challenges_then_commits_one_udp_binding() {
    use std::collections::HashMap;

    use rvoip_sip::{Event, SipTraceConfig};
    use rvoip_sip_registrar::{AddressOfRecord, RegistrarError};
    use SipTraceDirection::{Inbound, Outbound};

    let (server, server_port) = retry_address_in_use("listen on registrar", || {
        let port = probe_udp_port();
        let mut config = Config::local("registrar", port);
        config.sip_trace = SipTraceConfig::enabled();
        async move { Ok((UnifiedCoordinator::new(config).await?, port)) }
    })
    .await;
    let (caller, caller_port) = retry_address_in_use("listen on registrar client", || {
        let port = probe_udp_port();
        async move {
            Ok((
                UnifiedCoordinator::new(Config::local("alice", port)).await?,
                port,
            ))
        }
    })
    .await;

    let realm = "registrar.invalid";
    let password = uuid::Uuid::new_v4().to_string();
    let mut events = server.events().await.expect("observe registrar ingress");
    let registrar = server
        .start_registration_server(
            realm,
            HashMap::from([("alice".to_owned(), password.clone())]),
        )
        .await
        .expect("start bundled registrar");
    let aor_uri = format!("sip:alice@{realm}");
    let aor = AddressOfRecord::parse(&aor_uri).expect("AOR");
    assert!(matches!(
        registrar.lookup_aor(&aor).await,
        Err(RegistrarError::UserNotFound(_))
    ));

    let contact = format!("sip:alice@{}", loopback(caller_port));
    let handle = bounded(
        "register over UDP",
        caller
            .register(format!("sip:{}", loopback(server_port)), "alice", password)
            .with_from_uri(aor_uri)
            .with_contact_uri(&contact)
            .send(),
    )
    .await
    .expect("send REGISTER");
    let wire = bounded("observe challenge and success", async {
        let mut wire = Vec::new();
        while wire.len() < 4 {
            if let Event::SipTrace(trace) = events.next().await.expect("registrar event stream") {
                assert_eq!(trace.transport, "UDP");
                assert_eq!(trace.local_addr, loopback(server_port).to_string());
                assert_eq!(trace.remote_addr, loopback(caller_port).to_string());
                wire.push(Signal::from_trace(
                    trace.direction,
                    &trace.start_line,
                    &trace.raw_message,
                    trace.sip_call_id,
                    trace.local_addr,
                    trace.remote_addr,
                ));
            }
        }
        wire
    })
    .await;
    assert_eq!(wire.len(), 4);
    let challenge = signal(&wire, Outbound, Method::Register, Some(401));
    let success = signal(&wire, Outbound, Method::Register, Some(200));
    assert_eq!(challenge.call_id, success.call_id);
    assert!(success.cseq.sequence() > challenge.cseq.sequence());
    for response in [challenge, success] {
        let mut requests = wire.iter().filter(|message| {
            message.direction == Inbound
                && message.status.is_none()
                && message.cseq == response.cseq
        });
        response.assert_response_to(requests.next().expect("matching REGISTER"));
        assert!(requests.next().is_none(), "duplicate REGISTER trace");
    }

    bounded("confirm registration and live binding", async {
        loop {
            if caller
                .is_registered(&handle)
                .await
                .expect("registration status")
            {
                match registrar.lookup_aor(&aor).await {
                    Ok(bindings) => {
                        assert_eq!(bindings.len(), 1);
                        assert_eq!(bindings[0].uri, contact);
                        break;
                    }
                    Err(RegistrarError::UserNotFound(_)) => {}
                    Err(err) => panic!("binding lookup failed: {err:?}"),
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;

    // Graceful client shutdown unregisters the binding over the live listener.
    bounded(
        "stop registrar client",
        caller.shutdown_gracefully(Some(STEP_TIMEOUT)),
    )
    .await
    .expect("registrar client shutdown");
    registrar.shutdown().await.expect("stop registrar service");
    bounded(
        "stop registrar",
        server.shutdown_gracefully(Some(STEP_TIMEOUT)),
    )
    .await
    .expect("registrar shutdown");
}
