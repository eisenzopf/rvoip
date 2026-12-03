//! Two independent Edge instances exercised through public APIs and local SIP.
#![cfg(feature = "edge")]

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use rvoip_sip::{DigestAuth, DigestAuthenticator};
use rvoip_sip_core::builder::{SimpleRequestBuilder, SimpleResponseBuilder};
use rvoip_sip_core::types::headers::{HeaderAccess, HeaderValue};
use rvoip_sip_core::{
    parse_message, HeaderName, Message, Method, Response, StatusCode, TypedHeader,
};
use rvoip_sip_policy::telemetry::{TelemetryOutcome, TelemetryStage};
use rvoip_sip_policy::{Action, Mode};
use sip_policy_examples::edge::{
    EdgeConfig, EdgeNode, DIGEST_REALM, INITIAL_SCANNER_REVISION, PROTECTED_URI, PUBLIC_LABEL,
    PUBLIC_URI, ROUTE_REVISION, SCREENED_PRODUCT, TRUNK_LABEL,
};
use tokio::net::UdpSocket;
use tokio::time::timeout;

const USER: &str = "staging-digest-trunk";
const LEGITIMATE_PRODUCT: &str = "StagingPhone/1.0";
const REPLACEMENT_PRODUCT: &str = "EdgeRevisionTwoFixture";
const DEADLINE: Duration = Duration::from_secs(3);
const QUIET: Duration = Duration::from_millis(40);

struct LocalClients {
    bind: SocketAddr,
    original: UdpSocket,
    moved: UdpSocket,
}

async fn local_clients() -> LocalClients {
    if let Ok(moved) = UdpSocket::bind("127.0.0.2:0").await {
        let bind = "127.0.0.1:0".parse().unwrap();
        return LocalClients {
            bind,
            original: UdpSocket::bind(bind).await.unwrap(),
            moved,
        };
    }

    #[cfg(target_os = "macos")]
    {
        use std::net::{Ipv6Addr, SocketAddrV6};
        use std::process::Command;

        // Some macOS hosts have only one configured IPv4 address on lo0.
        // Use the IPv6 link-local address on that same loopback interface.
        let output = Command::new("/sbin/ifconfig").arg("lo0").output().unwrap();
        assert!(output.status.success());
        let loopback = String::from_utf8(output.stdout).unwrap();
        let moved = loopback
            .lines()
            .find_map(|line| {
                let mut fields = line.split_whitespace();
                if fields.next()? != "inet6" {
                    return None;
                }
                let ip: Ipv6Addr = fields.next()?.strip_suffix("%lo0")?.parse().ok()?;
                if !ip.is_unicast_link_local() {
                    return None;
                }
                let scope = fields.skip_while(|field| *field != "scopeid").nth(1)?;
                let index = u32::from_str_radix(scope.strip_prefix("0x")?, 16).ok()?;
                Some(SocketAddrV6::new(ip, 0, 0, index))
            })
            .expect("lo0 provides an alternate scoped IPv6 loopback source");
        let bind = "[::1]:0".parse().unwrap();
        LocalClients {
            bind,
            original: UdpSocket::bind(bind).await.unwrap(),
            moved: UdpSocket::bind(moved).await.unwrap(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    panic!("this staging test requires a second local loopback source address");
}

async fn send_options(
    client: &UdpSocket,
    server: SocketAddr,
    call: &str,
    cseq: u32,
    destination: &str,
    product: &str,
    proof: Option<&str>,
) {
    let local = client.local_addr().unwrap();
    let sent_by = SocketAddr::new(local.ip(), local.port());
    let via = format!("SIP/2.0/UDP {sent_by};branch=z9hG4bK-{call}-{cseq};rport");
    let mut request = SimpleRequestBuilder::new(Method::Options, destination)
        .unwrap()
        .from(
            "Staging fixture",
            "sip:caller@example.invalid",
            Some("edge-test"),
        )
        .to("Provisioned destination", destination, None)
        .call_id(call)
        .cseq(cseq)
        .max_forwards(70)
        .header(TypedHeader::Via(via.parse().unwrap()))
        .header(TypedHeader::Other(
            HeaderName::UserAgent,
            HeaderValue::Raw(product.as_bytes().to_vec()),
        ));
    if let Some(proof) = proof {
        request = request.header(TypedHeader::Other(
            HeaderName::Authorization,
            HeaderValue::Raw(proof.as_bytes().to_vec()),
        ));
    }
    let wire = Message::Request(request.build()).to_bytes();
    assert_eq!(client.send_to(&wire, server).await.unwrap(), wire.len());
}

async fn response(
    client: &UdpSocket,
    server: SocketAddr,
    call: &str,
    cseq: u32,
    expected: StatusCode,
) -> Response {
    let response = timeout(DEADLINE, async {
        let mut wire = [0; 8192];
        loop {
            let (len, source) = client.recv_from(&mut wire).await.unwrap();
            let Message::Response(reply) = parse_message(&wire[..len]).unwrap() else {
                panic!("expected a SIP response");
            };
            if reply.call_id().is_some_and(|id| id.as_str() == call)
                && reply.cseq().is_some_and(|seq| seq.sequence() == cseq)
                && reply.status_code() >= 200
            {
                assert_eq!(source, server);
                return reply;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{call} CSeq {cseq}: missing final response"));
    assert_eq!(response.status(), expected, "{call} CSeq {cseq}");
    response
}

async fn no_datagram(socket: &UdpSocket) {
    let mut wire = [0; 8192];
    assert!(
        timeout(QUIET, socket.recv_from(&mut wire)).await.is_err(),
        "unexpected datagram on the quiet local socket"
    );
}

struct Backend {
    socket: UdpSocket,
    arrivals: usize,
}

impl Backend {
    async fn bind(bind: SocketAddr) -> Self {
        Self {
            socket: UdpSocket::bind(bind).await.unwrap(),
            arrivals: 0,
        }
    }

    async fn answer(&mut self, edge: SocketAddr, destination: &str, call: &str, cseq: u32) {
        let mut wire = [0; 8192];
        let (len, source) = timeout(DEADLINE, self.socket.recv_from(&mut wire))
            .await
            .unwrap_or_else(|_| panic!("{call} CSeq {cseq}: no backend arrival"))
            .unwrap();
        assert_eq!(source, edge);
        let Message::Request(request) = parse_message(&wire[..len]).unwrap() else {
            panic!("expected a forwarded SIP request");
        };
        assert_eq!(request.method(), Method::Options);
        assert_eq!(request.uri().to_string(), destination);
        assert_eq!(request.call_id().unwrap().as_str(), call);
        assert_eq!(request.cseq().unwrap().sequence(), cseq);
        self.arrivals += 1;
        let reply =
            SimpleResponseBuilder::response_from_request(&request, StatusCode::Ok, None).build();
        let wire = Message::Response(reply).to_bytes();
        assert_eq!(self.socket.send_to(&wire, edge).await.unwrap(), wire.len());
    }
}

struct StagedNode {
    name: &'static str,
    edge: EdgeNode,
    published: Backend,
    protected: Backend,
}

impl StagedNode {
    async fn start(name: &'static str, bind: SocketAddr, password: &str) -> Self {
        let published = Backend::bind(bind).await;
        let protected = Backend::bind(bind).await;
        let mut config = EdgeConfig::loopback(
            published.socket.local_addr().unwrap(),
            protected.socket.local_addr().unwrap(),
            USER,
            password,
        );
        config.public_bind = bind;
        config.trunk_bind = bind;
        let edge = EdgeNode::start(config).await.unwrap();
        assert_ne!(edge.public_addr(), edge.trunk_addr());
        Self {
            name,
            edge,
            published,
            protected,
        }
    }

    async fn public_options(
        &mut self,
        id: &str,
        caller: &UdpSocket,
        product: &str,
        destination: &str,
        status: Option<StatusCode>,
    ) {
        let addr = self.edge.public_addr();
        send_options(caller, addr, id, 1, destination, product, None).await;
        match status {
            Some(StatusCode::Ok) => {
                self.published.answer(addr, PUBLIC_URI, id, 1).await;
                response(caller, addr, id, 1, StatusCode::Ok).await;
            }
            Some(StatusCode::Forbidden) => {
                response(caller, addr, id, 1, StatusCode::Forbidden).await;
                tokio::join!(
                    no_datagram(&self.published.socket),
                    no_datagram(&self.protected.socket)
                );
            }
            None => {
                tokio::join!(
                    no_datagram(caller),
                    no_datagram(&self.published.socket),
                    no_datagram(&self.protected.socket),
                );
            }
            _ => unreachable!("public staging cases are allow, deny or silent"),
        }
    }

    async fn trunk_options(
        &mut self,
        id: &str,
        original: &UdpSocket,
        proof_socket: &UdpSocket,
        password: &str,
        expected: StatusCode,
    ) {
        let addr = self.edge.trunk_addr();
        send_options(
            original,
            addr,
            id,
            1,
            PROTECTED_URI,
            LEGITIMATE_PRODUCT,
            None,
        )
        .await;
        let challenge_reply = response(original, addr, id, 1, StatusCode::Unauthorized).await;
        let challenge = DigestAuthenticator::parse_challenge(
            &challenge_reply
                .raw_header_value(&HeaderName::WwwAuthenticate)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(challenge.realm, DIGEST_REALM);
        no_datagram(&self.protected.socket).await;
        let digest = DigestAuth::compute_response_with_state(
            USER,
            password,
            &challenge,
            "OPTIONS",
            PROTECTED_URI,
            1,
            None,
        )
        .unwrap();
        let proof =
            DigestAuth::format_authorization_with_state(USER, &challenge, PROTECTED_URI, &digest);
        send_options(
            proof_socket,
            addr,
            id,
            2,
            PROTECTED_URI,
            LEGITIMATE_PRODUCT,
            Some(&proof),
        )
        .await;
        if expected == StatusCode::Ok {
            self.protected.answer(addr, PROTECTED_URI, id, 2).await;
        }
        let reply = response(proof_socket, addr, id, 2, expected).await;
        let observed_source = proof_socket.local_addr().unwrap();
        let top_via = reply.first_via().unwrap();
        assert_eq!(top_via.received(), Some(observed_source.ip()));
        assert_eq!(top_via.rport(), Some(Some(observed_source.port())));
        if expected != StatusCode::Ok {
            no_datagram(&self.protected.socket).await;
        }
    }

    async fn phase(
        &mut self,
        label: &str,
        clients: &LocalClients,
        revision: u64,
        mode: Mode,
        active_product: &str,
        proofs: &[(&UdpSocket, &str, StatusCode)],
    ) {
        let prefix = format!("{}-{label}", self.name);
        let before = self.edge.snapshot();
        assert_eq!(
            (before.scanner_revision, before.scanner_mode),
            (Some(revision), mode)
        );
        assert_eq!(
            (before.route_revision, before.route_mode),
            (Some(ROUTE_REVISION), Mode::Enforce)
        );

        for (name, product) in [("old", SCREENED_PRODUCT), ("new", REPLACEMENT_PRODUCT)] {
            let verdict =
                (mode == Mode::Observe || product != active_product).then_some(StatusCode::Ok);
            self.public_options(
                &format!("{prefix}-{name}"),
                &clients.original,
                &format!("{product}/1.0"),
                PUBLIC_URI,
                verdict,
            )
            .await;
        }
        self.public_options(
            &format!("{prefix}-published"),
            &clients.original,
            LEGITIMATE_PRODUCT,
            PUBLIC_URI,
            Some(StatusCode::Ok),
        )
        .await;
        self.public_options(
            &format!("{prefix}-anonymous"),
            &clients.original,
            LEGITIMATE_PRODUCT,
            PROTECTED_URI,
            Some(StatusCode::Forbidden),
        )
        .await;
        for (index, (client, password, status)) in proofs.iter().enumerate() {
            self.trunk_options(
                &format!("{prefix}-trunk-{index}"),
                &clients.original,
                client,
                password,
                *status,
            )
            .await;
        }
        tokio::join!(
            no_datagram(&self.published.socket),
            no_datagram(&self.protected.socket)
        );

        let after = self.edge.snapshot();
        assert_eq!(
            (after.scanner_revision, after.scanner_mode),
            (Some(revision), mode)
        );
        assert_eq!(
            (after.route_revision, after.route_mode),
            (Some(ROUTE_REVISION), Mode::Enforce)
        );
        assert_eq!(
            after.public_ingress.evaluated - before.public_ingress.evaluated,
            4
        );
        assert_eq!(
            after.trunk_ingress.evaluated - before.trunk_ingress.evaluated,
            2 * proofs.len() as u64
        );
        assert_eq!(
            after.public_ingress.discarded - before.public_ingress.discarded,
            u64::from(mode == Mode::Enforce)
        );
        assert_eq!(
            after.public_ingress.would_discard - before.public_ingress.would_discard,
            u64::from(mode == Mode::Observe)
        );

        let details = self.edge.drain_details();
        let ingress: Vec<_> = details
            .iter()
            .filter(|event| event.stage == TelemetryStage::Ingress)
            .collect();
        assert_eq!(ingress.len(), 4 + 2 * proofs.len());
        assert!(ingress
            .iter()
            .all(|event| event.revision == Some(revision) && event.mode == Some(mode)));
        let matched: Vec<_> = ingress
            .iter()
            .filter(|event| {
                event.outcome == TelemetryOutcome::Discard
                    || event.would_action == Some(Action::Discard)
            })
            .collect();
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].listener, PUBLIC_LABEL);
        match mode {
            Mode::Observe => {
                assert_eq!(matched[0].outcome, TelemetryOutcome::Continue);
                assert_eq!(matched[0].would_action, Some(Action::Discard));
            }
            Mode::Enforce => {
                assert_eq!(matched[0].outcome, TelemetryOutcome::Discard);
                assert_eq!(matched[0].would_action, None);
            }
            _ => unreachable!("Edge staging uses Observe and Enforce"),
        }
        let routes: Vec<_> = details
            .iter()
            .filter(|event| event.stage == TelemetryStage::Authorization)
            .collect();
        assert!(routes.iter().all(
            |event| event.revision == Some(ROUTE_REVISION) && event.mode == Some(Mode::Enforce)
        ));
        for (listener, outcome, expected) in [
            (
                PUBLIC_LABEL,
                TelemetryOutcome::Continue,
                if mode == Mode::Observe { 3 } else { 2 },
            ),
            (PUBLIC_LABEL, TelemetryOutcome::Deny, 1),
            (
                TRUNK_LABEL,
                TelemetryOutcome::Continue,
                proofs
                    .iter()
                    .filter(|(_, _, status)| *status == StatusCode::Ok)
                    .count(),
            ),
            (TRUNK_LABEL, TelemetryOutcome::Deny, 0),
        ] {
            assert_eq!(
                routes
                    .iter()
                    .filter(|event| event.listener == listener && event.outcome == outcome)
                    .count(),
                expected,
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_edge_nodes_preserve_route_authorization_during_scanner_skew_and_rollback() {
    let clients = local_clients().await;
    let original_ip: IpAddr = clients.original.local_addr().unwrap().ip();
    let moved_ip: IpAddr = clients.moved.local_addr().unwrap().ip();
    assert_ne!(
        original_ip, moved_ip,
        "the test must actually change the source IP"
    );

    let password = uuid::Uuid::new_v4().to_string();
    let wrong_password = format!("wrong-{password}");
    let mut a = StagedNode::start("a", clients.bind, &password).await;
    let mut b = StagedNode::start("b", clients.bind, &password).await;
    assert_ne!(a.edge.public_addr(), b.edge.public_addr());
    assert_ne!(a.edge.trunk_addr(), b.edge.trunk_addr());
    let initial = INITIAL_SCANNER_REVISION;
    let moved = (&clients.moved, password.as_str(), StatusCode::Ok);
    let passive = [
        (&clients.original, password.as_str(), StatusCode::Ok),
        moved,
    ];
    for node in [&mut a, &mut b] {
        node.phase(
            "passive",
            &clients,
            initial,
            Mode::Observe,
            SCREENED_PRODUCT,
            &passive,
        )
        .await;
    }
    assert_eq!(a.edge.snapshot(), b.edge.snapshot());

    a.edge
        .reload_scanner(initial + 1, REPLACEMENT_PRODUCT)
        .unwrap();
    a.edge.set_scanner_mode(Mode::Enforce).unwrap();
    let skew = [
        moved,
        (
            &clients.original,
            wrong_password.as_str(),
            StatusCode::Unauthorized,
        ),
    ];
    a.phase(
        "skew",
        &clients,
        initial + 1,
        Mode::Enforce,
        REPLACEMENT_PRODUCT,
        &skew,
    )
    .await;
    b.phase(
        "skew",
        &clients,
        initial,
        Mode::Observe,
        SCREENED_PRODUCT,
        &skew,
    )
    .await;

    // Keep Enforce active during the rollback to isolate the pack-content
    // change from the later restoration of the approved Observe mode.
    a.edge.rollback_scanner().unwrap();
    a.phase(
        "rollback",
        &clients,
        initial,
        Mode::Enforce,
        SCREENED_PRODUCT,
        &[moved],
    )
    .await;
    b.phase(
        "rollback",
        &clients,
        initial,
        Mode::Observe,
        SCREENED_PRODUCT,
        &[moved],
    )
    .await;
    a.edge.set_scanner_mode(Mode::Observe).unwrap();
    for node in [&mut a, &mut b] {
        node.phase(
            "approved",
            &clients,
            initial,
            Mode::Observe,
            SCREENED_PRODUCT,
            &[moved],
        )
        .await;
        let stats = node.edge.snapshot();
        assert_eq!(stats.public_ingress.evaluated, 16);
        assert_eq!(stats.trunk_ingress.evaluated, 12);
        assert_eq!(stats.digest.initial_challenges, 6);
        assert_eq!(stats.digest.bound, 5);
        assert_eq!(stats.digest.invalid_proofs, 1);
        assert_eq!(stats.digest.unbound, 0);
        assert_eq!(stats.digest.stale_challenges, 0);
        assert_eq!(node.protected.arrivals, 5);
        for telemetry in [stats.public_telemetry, stats.trunk_telemetry] {
            assert_eq!(telemetry.offered, telemetry.enqueued);
            assert_eq!(telemetry.dropped_full, 0);
            assert_eq!(telemetry.dropped_disconnected, 0);
        }
    }
    assert_eq!((a.published.arrivals, b.published.arrivals), (10, 12));
    assert_eq!(
        (
            a.edge.snapshot().public_telemetry.offered,
            b.edge.snapshot().public_telemetry.offered,
        ),
        (30, 32)
    );
    assert_eq!(
        (
            a.edge.snapshot().trunk_telemetry.offered,
            b.edge.snapshot().trunk_telemetry.offered,
        ),
        (29, 29)
    );
    println!(
        "two Edge nodes: Digest source changed {original_ip} -> {moved_ip}; protected arrivals 5/5, published arrivals 10/12; rev {} Enforce matched the replacement token, rollback to {initial} Enforce matched the original token, and both nodes returned to {initial} Observe",
        initial + 1
    );
    timeout(DEADLINE, async {
        tokio::join!(a.edge.stop(), b.edge.stop());
    })
    .await
    .unwrap();
}
