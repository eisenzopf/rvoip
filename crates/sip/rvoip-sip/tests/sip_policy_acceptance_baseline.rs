//! Policy-disabled wire oracle for the versioned SIP policy acceptance corpus.

#[path = "support/free_port.rs"]
mod free_port;
#[path = "support/sdp.rs"]
mod sdp;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::time::Duration;

use free_port::{probe_udp_port, retry_address_in_use};
use rvoip_sip::api::proxy_coordinator::{ProxyCoordinator, RouteDecision};
use rvoip_sip::{Config, Event, SipTraceConfig, SipTraceDirection, UnifiedCoordinator};
use rvoip_sip_core::builder::{SimpleRequestBuilder, SimpleResponseBuilder};
use rvoip_sip_core::types::headers::HeaderAccess;

use rvoip_sip_core::types::{HeaderName, TypedHeader};
use rvoip_sip_core::{parse_message, Message, Method, Request, StatusCode};
use rvoip_sip_registrar::AddressOfRecord;
use serde::Deserialize;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::timeout;

const IO_TIMEOUT: Duration = Duration::from_secs(5);
const LOOPBACK: &str = "127.0.0.1:0";
const TO_TAG: &str = "acceptance-peer";
const OFFER: &str = concat!(
    "v=0\r\n",
    "o=fixture 1 1 IN IP4 127.0.0.1\r\n",
    "s=-\r\n",
    "c=IN IP4 127.0.0.1\r\n",
    "t=0 0\r\n",
    "m=audio 4000 RTP/AVP 0\r\n"
);

#[derive(Deserialize)]
struct Corpus {
    schema_version: u8,
    proxy_profile: ProxyProfile,
    proxy_cases: Vec<ProxyCase>,
    registration_case: RegistrationCase,
}

#[derive(Deserialize)]
struct ProxyProfile {
    transport: String,
    published_destination: String,
    protected_destination: String,
}

#[derive(Deserialize)]
struct ProxyCase {
    id: String,
    flow: Flow,
    destination: String,
    user_agent: Option<String>,
    attempts: u32,
    known_good: bool,
    baseline: ProxyOutcome,
    enabled_policy: PolicyOutcome,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Flow {
    Dialog,
    Options,
    Invite,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PolicyOutcome {
    Allow,
    MatchScannerToken,
    DenyBeforeForwarding,
}

#[derive(Deserialize)]
struct ProxyOutcome {
    final_status: u16,
    downstream_requests: usize,
}

#[derive(Deserialize)]
struct RegistrationCase {
    transport: String,
    account: String,
    realm: String,
    expires: u32,
    renewal_expires: u32,
    baseline: RegistrationOutcome,
    enabled_policy: RegistrationPolicyOutcome,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RegistrationPolicyOutcome {
    AllowVerifiedRenewal,
}

#[derive(Deserialize)]
struct RegistrationOutcome {
    final_status: u16,
    bindings: usize,
}

fn corpus() -> Corpus {
    let corpus: Corpus =
        serde_json::from_str(include_str!("fixtures/sip_policy_acceptance_v1.json"))
            .expect("valid acceptance corpus");
    assert_eq!(corpus.schema_version, 1);
    assert_eq!(corpus.proxy_profile.transport, "udp");
    assert_eq!(corpus.registration_case.transport, "udp");
    let mut ids = HashSet::new();
    for case in &corpus.proxy_cases {
        assert!(ids.insert(&case.id), "duplicate case {}", case.id);
        if case.known_good {
            assert_eq!(case.baseline.final_status, 200);
        }
        if case.enabled_policy == PolicyOutcome::DenyBeforeForwarding {
            assert_eq!(case.destination, corpus.proxy_profile.protected_destination);
            assert_eq!(case.baseline.downstream_requests, 0);
        }
        assert!(case.attempts > 0, "empty case {}", case.id);
        assert_eq!(
            case.known_good,
            case.enabled_policy == PolicyOutcome::Allow,
            "known-good classification differs from policy oracle for {}",
            case.id
        );
    }
    corpus
}

fn request(case: &ProxyCase, source: SocketAddr, attempt: u32, method: Method) -> Request {
    let from = format!("sip:fixture@{source}");
    let target = format!("sip:{}@edge.invalid", case.destination);
    let to_tag = matches!(method, Method::Ack | Method::Bye).then_some(TO_TAG);
    let mut builder = SimpleRequestBuilder::new(method.clone(), &target)
        .unwrap()
        .from("Fixture", &from, Some("acceptance-origin"))
        .to("Destination", &target, to_tag)
        .call_id(&format!("{}-{attempt}@edge.invalid", case.id))
        .cseq(if method == Method::Bye { 2 } else { 1 })
        .via(
            &source.to_string(),
            "UDP",
            Some(&format!("z9hG4bK-{}-{attempt}-{method}", case.id)),
        )
        .max_forwards(70);
    if let Some(value) = &case.user_agent {
        builder = builder.header(TypedHeader::UserAgent(vec![value.clone()]));
    }
    if method == Method::Invite {
        builder = builder
            .contact(&from, None)
            .content_type("application/sdp")
            .body(OFFER);
    }
    builder.build()
}

async fn recv(socket: &UdpSocket) -> (Message, SocketAddr) {
    let mut buf = [0; 8192];
    let (size, source) = timeout(IO_TIMEOUT, socket.recv_from(&mut buf))
        .await
        .expect("loopback SIP receive deadline")
        .expect("read loopback datagram");
    (
        parse_message(&buf[..size]).expect("parse SIP datagram"),
        source,
    )
}

async fn send(socket: &UdpSocket, destination: SocketAddr, message: Message) {
    socket
        .send_to(&message.to_bytes(), destination)
        .await
        .expect("write loopback SIP datagram");
}

async fn serve_backend(socket: UdpSocket, observed: mpsc::Sender<Request>) {
    loop {
        let (message, source) = recv(&socket).await;
        let Message::Request(request) = message else {
            panic!("downstream backend expected a SIP request");
        };
        let method = request.method();
        if method != Method::Ack {
            let mut builder = SimpleResponseBuilder::response_from_request(
                &request,
                StatusCode::Ok,
                None,
            )
            .to("Destination", &request.uri().to_string(), Some(TO_TAG));
            if method == Method::Invite {
                builder = builder.contact(
                    &format!("sip:backend@{}", socket.local_addr().unwrap()),
                    None,
                );
            }
            let mut response = builder.build();
            if method == Method::Invite {
                sdp::attach_pcmu_sdp_answer(
                    &mut response,
                    sdp::fixture_media_port(socket.local_addr().unwrap().port()),
                );
            }
            send(&socket, source, Message::Response(response)).await;
        }
        observed
            .send(request)
            .await
            .expect("record backend ingress");
    }
}

async fn final_response(socket: &UdpSocket, expected: u16, method: Method, case: &str) -> String {
    timeout(IO_TIMEOUT, async {
        loop {
            let (message, _) = recv(socket).await;
            let Message::Response(response) = message else {
                panic!("{case}: origin did not receive a SIP response");
            };
            if response.status_code() < 200 {
                continue;
            }
            assert_eq!(response.status_code(), expected, "{case}: final status");
            assert_eq!(response.cseq().unwrap().method(), &method);
            return response.call_id().unwrap().to_string();
        }
    })
    .await
    .expect("loopback final response deadline")
}

#[tokio::test]
async fn acceptance_proxy_wire_baseline() {
    let workload = corpus();
    let backend = UdpSocket::bind(LOOPBACK).await.unwrap();
    let backend_addr = backend.local_addr().unwrap();
    let (tx, mut rx) = mpsc::channel(32);
    let backend_task = tokio::spawn(serve_backend(backend, tx));
    let published = workload.proxy_profile.published_destination;
    assert_ne!(published, workload.proxy_profile.protected_destination);
    let proxy = ProxyCoordinator::bind(
        LOOPBACK.parse().unwrap(),
        std::sync::Arc::new(move |request| {
            (request.uri().username() == Some(published.as_str()))
                .then_some(RouteDecision::to(backend_addr))
        }),
    )
    .await
    .expect("bind loopback proxy");
    let edge = proxy.local_addr();
    let origin = UdpSocket::bind(LOOPBACK).await.unwrap();
    let source = origin.local_addr().unwrap();

    for case in &workload.proxy_cases {
        let method = match case.flow {
            Flow::Dialog | Flow::Invite => Method::Invite,
            Flow::Options => Method::Options,
        };
        let mut outstanding = HashSet::new();
        for attempt in 1..=case.attempts {
            let request = request(case, source, attempt, method.clone());
            outstanding.insert(request.call_id().unwrap().to_string());
            send(&origin, edge, Message::Request(request)).await;
        }
        for _ in 0..case.attempts {
            let id = final_response(
                &origin,
                case.baseline.final_status,
                method.clone(),
                &case.id,
            )
            .await;
            assert!(outstanding.remove(&id), "{}: unexpected final", case.id);
        }
        if matches!(case.flow, Flow::Dialog) {
            for method in [Method::Ack, Method::Bye] {
                let request = request(case, source, 1, method);
                send(&origin, edge, Message::Request(request)).await;
            }
            final_response(&origin, 200, Method::Bye, &case.id).await;
        }

        let mut downstream_methods = Vec::new();
        let mut downstream_transactions = HashSet::new();
        for _ in 0..case.baseline.downstream_requests {
            let request = timeout(IO_TIMEOUT, rx.recv())
                .await
                .unwrap_or_else(|_| panic!("{}: downstream count", case.id))
                .expect("backend observation channel");
            let call_id = request.call_id().unwrap().to_string();
            assert!(call_id.starts_with(&format!("{}-", case.id)), "{call_id}");
            assert_eq!(
                request.raw_header_value(&HeaderName::UserAgent).as_deref(),
                case.user_agent.as_deref(),
                "{}: observed User-Agent",
                case.id
            );
            assert!(
                downstream_transactions.insert((call_id, request.method())),
                "{}: duplicate downstream transaction",
                case.id
            );
            downstream_methods.push(request.method());
        }
        if matches!(case.flow, Flow::Dialog) {
            assert_eq!(
                downstream_methods,
                [Method::Invite, Method::Ack, Method::Bye]
            );
        }
        assert!(
            timeout(Duration::from_millis(75), rx.recv()).await.is_err(),
            "{}: unexpected downstream delivery",
            case.id
        );
        eprintln!(
            "{}: {} final {}, {} downstream requests",
            case.id,
            case.attempts + u32::from(matches!(case.flow, Flow::Dialog)),
            case.baseline.final_status,
            downstream_methods.len()
        );
    }

    proxy.shutdown().await.expect("stop loopback proxy");
    backend_task.abort();
    assert!(backend_task.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn acceptance_registration_renewal_wire_baseline() {
    let case = corpus().registration_case;
    let RegistrationPolicyOutcome::AllowVerifiedRenewal = case.enabled_policy;
    assert_eq!(case.baseline.final_status, 200);
    let (server, port) = retry_address_in_use("acceptance registrar bind", || async {
        let port = probe_udp_port();
        let mut config = Config::local("registrar", port);
        config.sip_trace = SipTraceConfig::enabled();
        Ok((UnifiedCoordinator::new(config).await?, port))
    })
    .await;
    let caller = retry_address_in_use("acceptance client bind", || async {
        let mut config = Config::local(&case.account, probe_udp_port());
        config.registration_auto_refresh = false;
        UnifiedCoordinator::new(config).await
    })
    .await;
    let password = uuid::Uuid::new_v4().to_string();
    let registrar = server
        .start_registration_server(
            &case.realm,
            HashMap::from([(case.account.clone(), password.clone())]),
        )
        .await
        .expect("start loopback registrar");
    let aor_uri = format!("sip:{}@{}", case.account, case.realm);
    let aor = AddressOfRecord::parse(&aor_uri).unwrap();
    let mut events = server.events().await.expect("registrar SIP events");
    let handle = caller
        .register(format!("sip:127.0.0.1:{port}"), &case.account, password)
        .with_from_uri(aor_uri)
        .with_expires(case.expires)
        .send()
        .await
        .expect("send first REGISTER");

    let mut finals = Vec::new();
    for renewal in [false, true] {
        if renewal {
            caller
                .refresh(&handle)
                .with_expires(case.renewal_expires)
                .send()
                .await
                .expect("send renewal");
        }
        let (id, sequence) = timeout(IO_TIMEOUT, async {
            loop {
                let Event::SipTrace(trace) = events.next().await.expect("registrar trace") else {
                    continue;
                };
                if trace.direction != SipTraceDirection::Outbound {
                    continue;
                }
                let status = trace
                    .start_line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|status| status.parse::<u16>().ok());
                if status != Some(case.baseline.final_status) {
                    continue;
                }
                // Read only fields the default trace policy preserves.
                let mut cseq = trace
                    .raw_message
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("CSeq"))
                    .map(|(_, value)| value.split_whitespace())
                    .expect("response trace includes CSeq");
                let sequence = cseq.next().unwrap().parse::<u32>().unwrap();
                assert_eq!(cseq.next(), Some("REGISTER"));
                return (trace.sip_call_id.expect("response trace Call-ID"), sequence);
            }
        })
        .await
        .expect("REGISTER final response deadline");
        finals.push((id, sequence));
        timeout(IO_TIMEOUT, async {
            loop {
                if let Ok(bindings) = registrar.lookup_aor(&aor).await {
                    assert_eq!(bindings.len(), case.baseline.bindings);
                    let expected_expiry = if renewal {
                        case.renewal_expires
                    } else {
                        case.expires
                    };
                    let info = caller
                        .registration_info(&handle)
                        .await
                        .expect("registration info");
                    if info.expires_secs == Some(expected_expiry)
                        && caller
                            .is_registered(&handle)
                            .await
                            .expect("registration status")
                    {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("one committed registrar binding");
    }
    assert_eq!(finals[0].0, finals[1].0, "renewal preserves Call-ID");
    assert!(finals[1].1 > finals[0].1, "renewal increases CSeq");
    eprintln!(
        "registration renewal: {} then {}, CSeq {} → {}, one binding",
        case.baseline.final_status, case.baseline.final_status, finals[0].1, finals[1].1,
    );

    caller.shutdown_gracefully(Some(IO_TIMEOUT)).await.unwrap();
    server.shutdown_gracefully(Some(IO_TIMEOUT)).await.unwrap();
}
