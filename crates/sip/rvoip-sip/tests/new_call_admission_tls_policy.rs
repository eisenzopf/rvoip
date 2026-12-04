#![cfg(feature = "sip-policy")]

#[path = "support/free_port.rs"]
mod free_port;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rvoip_sip::api::unified::{Config, SipTlsMode, UnifiedCoordinator};
use rvoip_sip::policy::{Mode, PolicyEngine, PolicyPack, Rule, RuleCondition, Stage};
use rvoip_sip::IngressPolicy;
use rvoip_sip_core::{parse_message, Message, Method, Response};
use rvoip_sip_dialog::transaction::{AdmissionLevel, AdmissionMode, NewCallAdmissionConfig};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_rustls::client::TlsStream;

const STEP: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_millis(75);
const MARKER: &str = "fixture-tls-policy/2.0";
const ORDINARY: &str = "fixture-tls-policy-compatible/2.0";
const RETRY_AFTER: u32 = 8;
const SDP: &str = concat!(
    "v=0\r\n",
    "o=- 14 14 IN IP4 127.0.0.1\r\n",
    "s=fixture\r\n",
    "c=IN IP4 127.0.0.1\r\n",
    "t=0 0\r\n",
    "m=audio 45000 RTP/AVP 0\r\n",
    "a=rtpmap:0 PCMU/8000\r\n",
);

struct TestIdentity {
    _directory: tempfile::TempDir,
    root: rustls::pki_types::CertificateDer<'static>,
    cert: std::path::PathBuf,
    key: std::path::PathBuf,
}

impl TestIdentity {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let identity = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert = directory.path().join("localhost.pem");
        let key = directory.path().join("localhost-key.pem");
        std::fs::write(&cert, identity.cert.pem()).unwrap();
        std::fs::write(&key, identity.signing_key.serialize_pem()).unwrap();
        Self {
            _directory: directory,
            root: identity.cert.der().clone(),
            cert,
            key,
        }
    }

    async fn connect(&self, address: SocketAddr) -> TlsStream<TcpStream> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.root.clone()).unwrap();
        let client = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let tcp = TcpStream::connect(address).await.unwrap();
        timeout(
            STEP,
            tokio_rustls::TlsConnector::from(Arc::new(client)).connect(
                rustls::pki_types::ServerName::try_from("localhost").unwrap(),
                tcp,
            ),
        )
        .await
        .expect("verified TLS connect deadline")
        .expect("verified TLS loopback")
    }
}

fn policy_configuration() -> (Arc<PolicyEngine>, IngressPolicy) {
    let condition = RuleCondition::UserAgentProduct {
        product: "fixture-tls-policy".into(),
        version: None,
    };
    let engine = Arc::new(
        PolicyEngine::compile(PolicyPack::single(
            1,
            Rule::new("fixture.tls-ingress", Stage::Ingress, condition),
        ))
        .unwrap(),
    );
    let policy = IngressPolicy::new(Arc::clone(&engine), "fixture-verified-tls");
    (engine, policy)
}

struct Fixture {
    identity: TestIdentity,
    coordinator: Arc<UnifiedCoordinator>,
    wire: SipWire,
    engine: Arc<PolicyEngine>,
    policy: IngressPolicy,
}

impl Fixture {
    async fn start(configure: impl Fn(Config) -> Config) -> Self {
        let identity = TestIdentity::new();
        let (engine, policy) = policy_configuration();
        let (coordinator, stream, port) = free_port::start_with_tls_connection(
            "SIP policy admission appliance",
            identity.root.clone(),
            |port| {
                let mut config = Config::local("appliance", free_port::probe_udp_port());
                config.sip_tls_mode = SipTlsMode::ClientAndServer;
                config.tls_bind_addr = Some(([127, 0, 0, 1], port).into());
                config.tls_cert_path = Some(identity.cert.clone());
                config.tls_key_path = Some(identity.key.clone());
                configure(
                    config
                        .with_sip_ingress_policy(policy.clone())
                        .with_sip_new_call_admission(NewCallAdmissionConfig::new(
                            AdmissionMode::Enforce,
                        )),
                )
            },
        )
        .await;
        coordinator
            .new_call_admission()
            .set_level(AdmissionLevel::closed(Some(RETRY_AFTER)));
        let wire = SipWire::new(stream, ([127, 0, 0, 1], port).into());
        Self {
            identity,
            coordinator,
            wire,
            engine,
            policy,
        }
    }
}

struct SipWire {
    io: BufReader<TlsStream<TcpStream>>,
    local: SocketAddr,
    destination: SocketAddr,
}

impl SipWire {
    fn new(stream: TlsStream<TcpStream>, destination: SocketAddr) -> Self {
        let local = stream.get_ref().0.local_addr().unwrap();
        Self {
            io: BufReader::new(stream),
            local,
            destination,
        }
    }

    fn request(&self, method: Method, call: &str, product: &str, to_tag: Option<&str>) -> Vec<u8> {
        let destination = self.destination;
        let local = self.local;
        let to_tag = to_tag.map_or_else(String::new, |tag| format!(";tag={tag}"));
        let (content_type, body) = if method == Method::Invite {
            ("Content-Type: application/sdp\r\n", SDP)
        } else {
            ("", "")
        };
        format!(
            "{method} sips:appliance@{destination} SIP/2.0\r\n\
             Via: SIP/2.0/TLS {local};branch=z9hG4bK-{call}\r\n\
             From: <sips:caller@{local}>;tag=fixture-{call}\r\n\
             To: <sips:appliance@{destination}>{to_tag}\r\n\
             Contact: <sips:caller@{local}>\r\n\
             Call-ID: {call}@example.invalid\r\n\
             CSeq: 1 {method}\r\n\
             Max-Forwards: 70\r\n\
             User-Agent: {product}\r\n\
             {content_type}Content-Length: {}\r\n\r\n{body}",
            body.len(),
        )
        .into_bytes()
    }

    async fn send(&mut self, wire: &[u8]) {
        timeout(STEP, async {
            self.io.write_all(wire).await.unwrap();
            self.io.flush().await.unwrap();
        })
        .await
        .expect("test TLS request write deadline");
    }

    async fn receive_rejection(&mut self, call: &str) -> (Vec<u8>, Response) {
        let bytes = timeout(STEP, async {
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                assert!(
                    self.io.read_until(b'\n', &mut bytes).await.unwrap() > 0,
                    "TLS peer closed before 503"
                );
            }
            bytes
        })
        .await
        .expect("early rejection response deadline");
        let Message::Response(response) = parse_message(&bytes).unwrap() else {
            panic!("expected SIP response");
        };
        assert_eq!(response.status_code(), 503);
        assert_eq!(
            response.call_id().unwrap().value(),
            format!("{call}@example.invalid")
        );
        assert_eq!(response.cseq().unwrap().method(), &Method::Invite);
        let retry_after = String::from_utf8_lossy(&bytes)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("Retry-After")
                    .then_some(value.trim())
            })
            .map(str::to_owned);
        assert_eq!(retry_after.as_deref(), Some("8"));
        assert!(response.to_tag().unwrap().starts_with("rvoip-ovl-"));
        (bytes, response)
    }

    async fn ack(&mut self, call: &str, rejection: &Response) {
        let tag = rejection.to_tag().unwrap();
        self.send(&self.request(Method::Ack, call, ORDINARY, Some(&tag)))
            .await;
    }

    async fn expect_silent(&mut self) {
        assert!(
            timeout(QUIET, self.io.fill_buf()).await.is_err(),
            "unexpected SIP response or transport closure"
        );
    }
}

async fn wait_for(mut condition: impl FnMut() -> bool) {
    timeout(STEP, async {
        while !condition() {
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("gate and ingress observations became visible");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingress_policy_and_automatic_tls_admission_keep_their_decisions_distinct() {
    let mut fixture = Fixture::start(|config| config).await;
    let gate = fixture.coordinator.new_call_admission();
    assert!(gate.stats().tls_ingress_attached);

    let discarded = fixture
        .wire
        .request(Method::Invite, "fixture-policy-discard", MARKER, None);
    fixture.wire.send(&discarded).await;
    wait_for(|| fixture.policy.stats().discarded == 1).await;
    fixture.wire.expect_silent().await;
    assert_eq!(gate.stats().invite_packets, 0);
    assert_eq!(gate.stats().decisions, 0);
    assert_eq!(gate.stats().rejected, 0);
    assert!(fixture.coordinator.list_sessions().await.is_empty());

    let invite = fixture
        .wire
        .request(Method::Invite, "fixture-gate-reject", ORDINARY, None);
    fixture.wire.send(&invite).await;
    let (initial, rejection) = fixture.wire.receive_rejection("fixture-gate-reject").await;
    assert_eq!(gate.stats().decisions, 1);
    assert_eq!(gate.stats().rejected, 1);
    assert_eq!(gate.stats().tls_ingress_rejected, 1);
    fixture.wire.send(&invite).await;
    let (replay, _) = fixture.wire.receive_rejection("fixture-gate-reject").await;
    assert_eq!(replay, initial);
    assert_eq!(gate.stats().invite_packets, 2);
    assert_eq!(gate.stats().decisions, 1);
    assert_eq!(gate.stats().rejected, 1);
    assert_eq!(gate.stats().tls_ingress_rejected, 1);
    fixture.wire.ack("fixture-gate-reject", &rejection).await;
    wait_for(|| gate.stats().acks_absorbed == 1).await;
    fixture.wire.expect_silent().await;

    fixture.engine.set_mode(Mode::Observe).unwrap();
    let observed = fixture
        .wire
        .request(Method::Invite, "fixture-observe-reject", MARKER, None);
    fixture.wire.send(&observed).await;
    let (_, rejection) = fixture
        .wire
        .receive_rejection("fixture-observe-reject")
        .await;
    fixture.wire.ack("fixture-observe-reject", &rejection).await;
    wait_for(|| gate.stats().acks_absorbed == 2).await;
    fixture.wire.expect_silent().await;
    let policy = fixture.policy.stats();
    assert_eq!(
        (policy.evaluated, policy.discarded, policy.would_discard),
        (6, 1, 1)
    );
    let stats = gate.stats();
    assert_eq!(stats.invite_packets, 3);
    assert_eq!(stats.invite_transactions, 0);
    assert_eq!(
        (stats.decisions, stats.rejected, stats.tls_ingress_rejected),
        (2, 2, 2)
    );
    assert!(fixture.coordinator.list_sessions().await.is_empty());
    fixture.coordinator.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_legacy_pass_still_uses_dispatch_when_the_same_gate_serves_another_flow() {
    use rvoip_sip_transport::transport::tls::TlsRole;
    use rvoip_sip_transport::{
        HandshakeAdmissionConfig, IngressAdmissionHook, IngressVerdict, TlsFlowConfig,
        TlsTransport, Transport,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let legacy_calls = Arc::new(AtomicUsize::new(0));
    let mut fixture = Fixture::start(|config| {
        let calls = Arc::clone(&legacy_calls);
        let hook = IngressAdmissionHook::new(move |_, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            IngressVerdict::Pass
        });
        config.with_sip_tls_flow(TlsFlowConfig::default().with_ingress_admission(hook))
    })
    .await;
    let gate = fixture.coordinator.new_call_admission();
    assert!(!gate.stats().tls_ingress_attached);

    // Model one application using the same gate on different legitimate TLS listeners.
    let flow = TlsFlowConfig::default()
        .with_ingress_policy(fixture.policy.clone())
        .with_ingress_admission(gate.tls_ingress_hook());
    let (reader_listener, mut reader_events) = TlsTransport::bind_with_role_and_flow_config(
        ([127, 0, 0, 1], 0).into(),
        &fixture.identity.cert,
        &fixture.identity.key,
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
    let reader_address = reader_listener.local_addr().unwrap();
    let mut reader = SipWire::new(
        fixture.identity.connect(reader_address).await,
        reader_address,
    );
    let reader_request = reader.request(Method::Invite, "fixture-same-gate-reader", ORDINARY, None);
    reader.send(&reader_request).await;
    let (_, reader_rejection) = reader.receive_rejection("fixture-same-gate-reader").await;
    reader
        .ack("fixture-same-gate-reader", &reader_rejection)
        .await;
    wait_for(|| gate.stats().acks_absorbed == 1).await;
    assert!(gate.stats().tls_ingress_attached);
    assert_eq!(gate.stats().tls_ingress_rejected, 1);
    assert!(timeout(QUIET, reader_events.recv()).await.is_err());

    let request = fixture
        .wire
        .request(Method::Invite, "fixture-legacy-path", ORDINARY, None);
    fixture.wire.send(&request).await;
    let (_, rejection) = fixture.wire.receive_rejection("fixture-legacy-path").await;
    fixture.wire.ack("fixture-legacy-path", &rejection).await;
    wait_for(|| gate.stats().acks_absorbed == 2).await;
    fixture.wire.expect_silent().await;
    assert_eq!(legacy_calls.load(Ordering::Relaxed), 2);
    assert_eq!(fixture.policy.stats().evaluated, 4);
    let stats = gate.stats();
    assert_eq!(stats.invite_packets, 2);
    assert_eq!(stats.invite_transactions, 0);
    assert_eq!(
        (stats.decisions, stats.rejected, stats.tls_ingress_rejected),
        (2, 2, 1)
    );
    assert!(fixture.coordinator.list_sessions().await.is_empty());
    reader_listener.close().await.unwrap();
    fixture.coordinator.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admitted_tls_invite_is_not_charged_again_by_dispatch_or_exact_replay() {
    let mut fixture = Fixture::start(|config| config).await;
    let gate = fixture.coordinator.new_call_admission();
    gate.set_level(AdmissionLevel::open());
    let mut events = fixture.coordinator.events_with_control().await.unwrap();
    let invite = fixture
        .wire
        .request(Method::Invite, "fixture-first-admitted", ORDINARY, None);
    fixture.wire.send(&invite).await;
    let incoming = timeout(STEP, fixture.coordinator.next_incoming_call(&mut events))
        .await
        .expect("allowed TLS INVITE reached the application")
        .unwrap()
        .unwrap();
    assert_eq!(gate.stats().invite_packets, 1);
    assert_eq!(gate.stats().invite_transactions, 1);
    assert_eq!(gate.stats().decisions, 1);
    assert_eq!(gate.stats().rejected, 0);
    assert_eq!(fixture.coordinator.list_sessions().await.len(), 1);

    gate.set_level(AdmissionLevel::closed(Some(RETRY_AFTER)));
    fixture.wire.send(&invite).await;
    wait_for(|| gate.stats().invite_packets == 2).await;
    assert!(
        timeout(QUIET, fixture.coordinator.next_incoming_call(&mut events))
            .await
            .is_err()
    );
    let stats = gate.stats();
    assert_eq!(
        (stats.invite_packets, stats.decisions, stats.rejected),
        (2, 1, 0)
    );
    assert_eq!(stats.invite_transactions, 1);
    assert_eq!(fixture.policy.stats().evaluated, 2);
    assert_eq!(fixture.coordinator.list_sessions().await.len(), 1);
    incoming.reject_builder().send().await.unwrap();
    fixture.coordinator.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automatic_tls_rejection_and_matching_ack_stay_before_the_transport_event_lane() {
    use rvoip_sip_dialog::transaction::transport::{TransportManager, TransportManagerConfig};
    use rvoip_sip_transport::transport::{tls::TlsRole, TransportType};

    let identity = TestIdentity::new();
    let (_engine, policy) = policy_configuration();
    let bind = ([127, 0, 0, 1], 0).into();
    let (manager, mut events) = TransportManager::new(TransportManagerConfig {
        enable_udp: false,
        enable_tcp: false,
        enable_ws: false,
        enable_tls: true,
        tls_role: TlsRole::ServerOnly,
        tls_bind_addresses: vec![bind],
        tls_cert_path: Some(identity.cert.to_str().unwrap().into()),
        tls_key_path: Some(identity.key.to_str().unwrap().into()),
        new_call_admission: NewCallAdmissionConfig::new(AdmissionMode::Enforce),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut manager = manager.with_ingress_policy(TransportType::Tls, bind, policy.clone());
    manager.initialize().await.unwrap();
    let transports = manager.transports_by_flavour().await;
    let address = transports[&TransportType::Tls].local_addr().unwrap();
    let gate = manager.new_call_admission();
    assert!(gate.stats().tls_ingress_attached);
    gate.set_level(AdmissionLevel::closed(Some(RETRY_AFTER)));
    let mut wire = SipWire::new(identity.connect(address).await, address);
    let request = wire.request(Method::Invite, "fixture-reader-ack", ORDINARY, None);
    wire.send(&request).await;
    let (_, rejection) = wire.receive_rejection("fixture-reader-ack").await;
    wire.ack("fixture-reader-ack", &rejection).await;
    wait_for(|| gate.stats().acks_absorbed == 1).await;
    assert!(timeout(QUIET, events.recv()).await.is_err());
    wire.expect_silent().await;
    let stats = gate.stats();
    assert_eq!(
        (
            stats.invite_packets,
            stats.decisions,
            stats.rejected,
            stats.tls_ingress_rejected
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(stats.invite_transactions, 0);
    assert_eq!(policy.stats().evaluated, 2);
    manager.close().await.unwrap();
}
