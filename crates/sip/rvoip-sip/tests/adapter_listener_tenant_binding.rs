//! End-to-end tenant binding at the SIP listener -> SipAdapter boundary.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket as StdUdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};
use std::time::Duration;

use ipnet::IpNet;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose,
};
use rvoip_core::adapter::OrchestratorAdapterEvent;
use rvoip_core::identity::{
    AuthenticatedPrincipal, AuthenticationMethod, CredentialKind, IdentityAssurance,
};
use rvoip_sip::{
    AuthAttemptAdmission, AuthAttemptReservation, AuthAuditOutcome, AuthRateLimitKey,
    AuthRateLimitVerdict, AuthRateLimiter, Config, CredentialAuthError, DigestAuth,
    DigestAuthenticator, MediaMode, SipAdapter, SipAuthService, SipListenerAuthPolicy,
};
use rvoip_sip_core::types::headers::HeaderAccess;
use rvoip_sip_core::{parse_message, HeaderName, Message, StatusCode};
use rvoip_sip_transport::transport::tls::{TlsClientConfig, TlsTransport};
use rvoip_sip_transport::{Transport, TransportEvent};
use serial_test::serial;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::net::UdpSocket;
use uuid::Uuid;

const TENANT: &str = "bridgefu-test";

fn install_crypto_provider() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn reserve_udp_addr() -> SocketAddr {
    let socket = StdUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("reserve UDP port");
    socket.local_addr().expect("reserved UDP address")
}

fn reserve_tcp_addr() -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("reserve TCP port");
    listener.local_addr().expect("reserved TCP address")
}

fn signaling_config(bind: SocketAddr) -> Config {
    let mut config = Config::on("bridge", bind.ip(), bind.port());
    config.bind_addr = bind;
    config.media_mode = MediaMode::SignalingOnly { sdp_rtp_port: 9 };
    config
}

fn principal(subject: &str, tenant: Option<&str>) -> AuthenticatedPrincipal {
    AuthenticatedPrincipal {
        subject: subject.to_string(),
        tenant: tenant.map(str::to_string),
        scopes: vec!["call:attach".to_string()],
        issuer: Some("adapter-listener-test".to_string()),
        expires_at: None,
        method: AuthenticationMethod::ApiKey,
        assurance: IdentityAssurance::Identified {
            credential_kind: CredentialKind::SipDigest,
        },
        trusted_network: None,
    }
}

fn invite_wire(
    destination: SocketAddr,
    transport: &str,
    call_id: &str,
    cseq: u32,
    branch: &str,
    authorization: Option<&str>,
) -> Vec<u8> {
    let scheme = if transport.eq_ignore_ascii_case("TLS") {
        "sips"
    } else {
        "sip"
    };
    let authority = if transport.eq_ignore_ascii_case("TLS") {
        format!("localhost:{}", destination.port())
    } else {
        destination.to_string()
    };
    let advertised = if destination.is_ipv6() {
        "[::1]:5099"
    } else {
        "127.0.0.1:5099"
    };
    // These UDP clients bind an ephemeral source port but advertise the fixed
    // sent-by port 5099. RFC 3261 routes a response to sent-by unless the
    // client requests symmetric response routing with RFC 3581 `rport`.
    let rport = if transport.eq_ignore_ascii_case("UDP") {
        ";rport"
    } else {
        Default::default()
    };
    let mut wire = format!(
        "INVITE {scheme}:bridge@{authority};transport={} SIP/2.0\r\n\
         Via: SIP/2.0/{transport} {advertised};branch={branch}{rport}\r\n\
         From: <sip:caller@example.test>;tag=tenant-binding\r\n\
         To: <{scheme}:bridge@{authority}>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: {cseq} INVITE\r\n\
         Max-Forwards: 70\r\n\
         Contact: <{scheme}:caller@{advertised}>\r\n",
        transport.to_ascii_lowercase(),
    );
    if let Some(authorization) = authorization {
        wire.push_str("Authorization: ");
        wire.push_str(authorization);
        wire.push_str("\r\n");
    }
    wire.push_str("Content-Length: 0\r\n\r\n");
    wire.into_bytes()
}

async fn next_authenticated_principal(
    events: &mut tokio::sync::mpsc::Receiver<OrchestratorAdapterEvent>,
) -> AuthenticatedPrincipal {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await.expect("adapter event stream closed") {
                OrchestratorAdapterEvent::AuthenticatedInboundConnection { principal, .. } => {
                    return principal;
                }
                _ => continue,
            }
        }
    })
    .await
    .expect("timed out waiting for authenticated adapter handoff")
}

async fn assert_no_authenticated_event(
    events: &mut tokio::sync::mpsc::Receiver<OrchestratorAdapterEvent>,
) {
    let received = tokio::time::timeout(Duration::from_millis(400), async {
        loop {
            match events.recv().await {
                Some(OrchestratorAdapterEvent::AuthenticatedInboundConnection { .. }) => {
                    return true;
                }
                Some(_) => continue,
                None => return false,
            }
        }
    })
    .await;
    assert!(!matches!(received, Ok(true)));
}

async fn await_rejected_tls_flow(
    events: &mut tokio::sync::mpsc::Receiver<TransportEvent>,
    destination: SocketAddr,
) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match events.recv().await.expect("TLS client event stream closed") {
                TransportEvent::ConnectionClosed { remote_addr, .. }
                    if remote_addr == destination =>
                {
                    return;
                }
                TransportEvent::MessageReceived { .. } => {
                    panic!("certificate-rejected TLS flow received a SIP message")
                }
                _ => continue,
            }
        }
    })
    .await
    .expect("timed out waiting for certificate-rejected TLS flow to close");
}

struct AlwaysDenyAuthRateLimiter {
    retry_after: Option<Duration>,
}

#[async_trait::async_trait]
impl AuthRateLimiter for AlwaysDenyAuthRateLimiter {
    async fn check_auth_attempt(
        &self,
        _key: &AuthRateLimitKey,
    ) -> Result<AuthRateLimitVerdict, CredentialAuthError> {
        Ok(AuthRateLimitVerdict::Denied {
            retry_after: self.retry_after,
        })
    }

    async fn record_auth_result(
        &self,
        _key: &AuthRateLimitKey,
        _outcome: &AuthAuditOutcome,
    ) -> Result<(), CredentialAuthError> {
        panic!("denied listener admission must not record an auth result")
    }

    async fn reserve_auth_attempt(
        &self,
        _key: &AuthRateLimitKey,
    ) -> Result<AuthAttemptAdmission, CredentialAuthError> {
        Ok(AuthAttemptAdmission::Denied {
            retry_after: self.retry_after,
        })
    }

    async fn complete_auth_attempt(
        &self,
        _reservation: &AuthAttemptReservation,
        _outcome: &AuthAuditOutcome,
    ) -> Result<(), CredentialAuthError> {
        panic!("denied listener admission must not complete a reservation")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn trusted_cidr_reaches_sip_adapter_with_exact_policy_tenant() {
    let bind = reserve_udp_addr();
    let expected = principal("trusted-edge", Some(TENANT));
    let policy = SipListenerAuthPolicy::enabled_for_tenant(TENANT)
        .expect("tenant policy")
        .with_trusted_cidr(
            IpNet::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 32).expect("loopback CIDR"),
            expected.clone(),
        );
    let adapter = SipAdapter::from_config_with_listener_auth(signaling_config(bind), policy)
        .await
        .expect("tenant-bound SIP adapter");
    let mut events = adapter
        .try_subscribe_atomic_events()
        .expect("adapter event stream");
    let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("UDP client");

    client
        .send_to(
            &invite_wire(
                bind,
                "UDP",
                "trusted-cidr@adapter.test",
                1,
                "z9hG4bK.cidrt",
                None,
            ),
            bind,
        )
        .await
        .expect("send trusted INVITE");
    let admitted = next_authenticated_principal(&mut events).await;
    assert_eq!(admitted.ownership_key(), expected.ownership_key());
    assert_eq!(admitted.tenant.as_deref(), Some(TENANT));

    adapter
        .coordinator()
        .shutdown_gracefully(Some(Duration::from_secs(1)))
        .await
        .expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn digest_reaches_sip_adapter_stamped_with_policy_tenant() {
    let bind = reserve_udp_addr();
    let password = Uuid::new_v4().to_string();
    let policy = SipListenerAuthPolicy::authenticated_for_tenant(
        TENANT,
        SipAuthService::digest("bridgefu-listener").with_digest_user("alice", password.as_str()),
    )
    .expect("tenant policy");
    let adapter = SipAdapter::from_config_with_listener_auth(signaling_config(bind), policy)
        .await
        .expect("tenant-bound SIP adapter");
    let mut events = adapter
        .try_subscribe_atomic_events()
        .expect("adapter event stream");
    let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("UDP client");

    client
        .send_to(
            &invite_wire(
                bind,
                "UDP",
                "digest@adapter.test",
                1,
                "z9hG4bK.digest1",
                None,
            ),
            bind,
        )
        .await
        .expect("send unauthenticated INVITE");

    let mut buffer = vec![0_u8; 16 * 1024];
    let challenge = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (len, _) = client
                .recv_from(&mut buffer)
                .await
                .expect("receive challenge");
            let Message::Response(response) =
                parse_message(&buffer[..len]).expect("parse response")
            else {
                continue;
            };
            if response.status_code() == StatusCode::Unauthorized.as_u16() {
                let value = response
                    .raw_header_value(&HeaderName::WwwAuthenticate)
                    .expect("WWW-Authenticate");
                return DigestAuthenticator::parse_challenge(&value).expect("Digest challenge");
            }
        }
    })
    .await
    .expect("timed out waiting for Digest challenge");

    let uri = format!("sip:bridge@{}:{};transport=udp", bind.ip(), bind.port());
    let computed = DigestAuth::compute_response_with_state(
        "alice", &password, &challenge, "INVITE", &uri, 1, None,
    )
    .expect("Digest response");
    let authorization =
        DigestAuth::format_authorization_with_state("alice", &challenge, &uri, &computed);
    client
        .send_to(
            &invite_wire(
                bind,
                "UDP",
                "digest@adapter.test",
                2,
                "z9hG4bK.digest2",
                Some(&authorization),
            ),
            bind,
        )
        .await
        .expect("send authenticated INVITE");

    let admitted = next_authenticated_principal(&mut events).await;
    assert_eq!(admitted.subject, "alice");
    assert_eq!(admitted.tenant.as_deref(), Some(TENANT));
    assert_eq!(admitted.method, AuthenticationMethod::SipDigest);

    adapter
        .coordinator()
        .shutdown_gracefully(Some(Duration::from_secs(1)))
        .await
        .expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn rate_limited_listener_emits_bounded_503_retry_after_on_wire() {
    let bind = reserve_udp_addr();
    let service = SipAuthService::digest("bridgefu-listener")
        .with_digest_user("alice", Uuid::new_v4().to_string())
        .with_rate_limiter(Arc::new(AlwaysDenyAuthRateLimiter {
            retry_after: Some(Duration::from_secs(86_400)),
        }));
    let policy =
        SipListenerAuthPolicy::authenticated_for_tenant(TENANT, service).expect("tenant policy");
    let adapter = SipAdapter::from_config_with_listener_auth(signaling_config(bind), policy)
        .await
        .expect("rate-limited SIP adapter");
    let mut events = adapter
        .try_subscribe_atomic_events()
        .expect("adapter event stream");
    let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("UDP client");

    client
        .send_to(
            &invite_wire(
                bind,
                "UDP",
                "rate-limited@adapter.test",
                1,
                "z9hG4bK.rate-limited",
                None,
            ),
            bind,
        )
        .await
        .expect("send rate-limited INVITE");

    let mut buffer = vec![0_u8; 16 * 1024];
    let response = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (len, _) = client
                .recv_from(&mut buffer)
                .await
                .expect("receive rate-limit response");
            let Message::Response(response) =
                parse_message(&buffer[..len]).expect("parse rate-limit response")
            else {
                continue;
            };
            if response.status_code() == StatusCode::ServiceUnavailable.as_u16() {
                return response;
            }
        }
    })
    .await
    .expect("timed out waiting for rate-limit response");

    assert_eq!(
        response
            .raw_header_value(&HeaderName::RetryAfter)
            .as_deref(),
        Some("3600")
    );
    assert!(response
        .raw_header_value(&HeaderName::WwwAuthenticate)
        .is_none());
    assert!(response
        .raw_header_value(&HeaderName::ProxyAuthenticate)
        .is_none());
    assert_no_authenticated_event(&mut events).await;

    adapter
        .coordinator()
        .shutdown_gracefully(Some(Duration::from_secs(1)))
        .await
        .expect("shutdown");
}

struct TestPki {
    _dir: TempDir,
    ca_cert: PathBuf,
    server_cert: PathBuf,
    server_key: PathBuf,
    client_cert: PathBuf,
    client_key: PathBuf,
    untrusted_cert: PathBuf,
    untrusted_key: PathBuf,
    client_fingerprint: String,
}

impl TestPki {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temporary PKI directory");
        let ca_key = KeyPair::generate().expect("CA key");
        let mut ca_params =
            CertificateParams::new(vec!["Bridgefu Test CA".into()]).expect("CA parameters");
        ca_params.distinguished_name = DistinguishedName::new();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "Bridgefu Test CA");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca_cert = ca_params.self_signed(&ca_key).expect("self-signed CA");
        let issuer = Issuer::from_params(&ca_params, &ca_key);

        let server_key = KeyPair::generate().expect("server key");
        let mut server_params =
            CertificateParams::new(vec!["localhost".into()]).expect("server parameters");
        server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let server_cert = server_params
            .signed_by(&server_key, &issuer)
            .expect("server certificate");

        let client_key = KeyPair::generate().expect("client key");
        let mut client_params =
            CertificateParams::new(vec!["trusted-client.test".into()]).expect("client parameters");
        client_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let client_cert = client_params
            .signed_by(&client_key, &issuer)
            .expect("client certificate");

        let untrusted_key = KeyPair::generate().expect("untrusted key");
        let mut untrusted_params = CertificateParams::new(vec!["untrusted-client.test".into()])
            .expect("untrusted parameters");
        untrusted_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let untrusted_cert = untrusted_params
            .self_signed(&untrusted_key)
            .expect("untrusted certificate");

        let ca_cert_path = dir.path().join("ca.pem");
        let server_cert_path = dir.path().join("server.pem");
        let server_key_path = dir.path().join("server-key.pem");
        let client_cert_path = dir.path().join("client.pem");
        let client_key_path = dir.path().join("client-key.pem");
        let untrusted_cert_path = dir.path().join("untrusted.pem");
        let untrusted_key_path = dir.path().join("untrusted-key.pem");
        write(&ca_cert_path, &ca_cert.pem());
        write(&server_cert_path, &server_cert.pem());
        write(&server_key_path, &server_key.serialize_pem());
        write(&client_cert_path, &client_cert.pem());
        write(&client_key_path, &client_key.serialize_pem());
        write(&untrusted_cert_path, &untrusted_cert.pem());
        write(&untrusted_key_path, &untrusted_key.serialize_pem());

        Self {
            _dir: dir,
            ca_cert: ca_cert_path,
            server_cert: server_cert_path,
            server_key: server_key_path,
            client_cert: client_cert_path,
            client_key: client_key_path,
            untrusted_cert: untrusted_cert_path,
            untrusted_key: untrusted_key_path,
            client_fingerprint: Sha256::digest(client_cert.der().as_ref())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        }
    }

    fn client_config(&self, identity: Option<(&Path, &Path)>) -> TlsClientConfig {
        TlsClientConfig {
            extra_ca_path: Some(self.ca_cert.clone()),
            client_cert_path: identity.map(|(cert, _)| cert.to_path_buf()),
            client_key_path: identity.map(|(_, key)| key.to_path_buf()),
            ..Default::default()
        }
    }
}

fn write(path: &Path, contents: &str) {
    std::fs::write(path, contents).expect("write test PKI material");
}

fn tls_invite(destination: SocketAddr, call_id: &str) -> Message {
    parse_message(&invite_wire(
        destination,
        "TLS",
        call_id,
        1,
        &format!("z9hG4bK.{call_id}"),
        None,
    ))
    .expect("parse TLS INVITE")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial]
async fn verified_mtls_certificate_reaches_adapter_and_unverified_peers_do_not() {
    install_crypto_provider();
    let pki = TestPki::new();
    let sip_bind = reserve_udp_addr();
    let tls_bind = reserve_tcp_addr();
    let mut config = signaling_config(sip_bind).tls_reachable_contact(
        tls_bind,
        &pki.server_cert,
        &pki.server_key,
    );
    config = config.require_tls_client_certificate(&pki.ca_cert);
    let expected = principal("mtls-edge", Some(TENANT));
    let policy = SipListenerAuthPolicy::enabled_for_tenant(TENANT)
        .expect("tenant policy")
        .with_verified_mtls_peer(pki.client_fingerprint.clone(), expected.clone());
    let adapter = SipAdapter::from_config_with_listener_auth(config, policy)
        .await
        .expect("mTLS SIP adapter");
    let mut events = adapter
        .try_subscribe_atomic_events()
        .expect("adapter event stream");

    let (anonymous, mut anonymous_events) = TlsTransport::client_only(
        "127.0.0.1:0".parse().unwrap(),
        None,
        pki.client_config(None),
    )
    .await
    .expect("anonymous TLS client");
    // A TLS 1.3 client may finish its first write before observing the
    // server's certificate-required alert. The security boundary is that no
    // request from that connection reaches the authenticated adapter handoff.
    let anonymous_send = tokio::time::timeout(
        Duration::from_secs(3),
        anonymous.send_message(tls_invite(tls_bind, "anonymous"), tls_bind),
    )
    .await
    .expect("anonymous handshake deadline");
    if anonymous_send.is_ok() {
        await_rejected_tls_flow(&mut anonymous_events, tls_bind).await;
    }
    assert_no_authenticated_event(&mut events).await;

    let (untrusted, mut untrusted_events) = TlsTransport::client_only(
        "127.0.0.1:0".parse().unwrap(),
        None,
        pki.client_config(Some((&pki.untrusted_cert, &pki.untrusted_key))),
    )
    .await
    .expect("untrusted TLS client configuration");
    let untrusted_send = tokio::time::timeout(
        Duration::from_secs(3),
        untrusted.send_message(tls_invite(tls_bind, "untrusted"), tls_bind),
    )
    .await
    .expect("untrusted handshake deadline");
    if untrusted_send.is_ok() {
        await_rejected_tls_flow(&mut untrusted_events, tls_bind).await;
    }
    assert_no_authenticated_event(&mut events).await;

    // Retain the transport's event receiver for the whole positive handoff.
    // Dropping it closes the test client as soon as the server's first SIP
    // response is delivered, racing the later adapter observation.
    let (trusted, _trusted_events) = TlsTransport::client_only(
        "127.0.0.1:0".parse().unwrap(),
        None,
        pki.client_config(Some((&pki.client_cert, &pki.client_key))),
    )
    .await
    .expect("trusted mTLS client");
    tokio::time::timeout(
        Duration::from_secs(3),
        trusted.send_message(tls_invite(tls_bind, "trusted"), tls_bind),
    )
    .await
    .expect("trusted handshake deadline")
    .expect("send verified mTLS INVITE");
    let admitted = next_authenticated_principal(&mut events).await;
    assert_eq!(admitted.ownership_key(), expected.ownership_key());
    assert_eq!(admitted.method, AuthenticationMethod::MutualTls);
    assert_eq!(admitted.tenant.as_deref(), Some(TENANT));

    adapter
        .coordinator()
        .shutdown_gracefully(Some(Duration::from_secs(1)))
        .await
        .expect("shutdown");
}

#[tokio::test]
#[serial]
async fn invalid_or_unverified_tenant_policy_is_rejected_before_listener_start() {
    let bind = reserve_udp_addr();
    let mut mismatched = principal("trusted-edge", Some("other-tenant"));
    mismatched.method = AuthenticationMethod::MutualTls;
    let mismatch_policy = SipListenerAuthPolicy::enabled_for_tenant(TENANT)
        .expect("tenant policy")
        .with_verified_mtls_peer("ab".repeat(32), mismatched);
    assert!(
        SipAdapter::from_config_with_listener_auth(signaling_config(bind), mismatch_policy,)
            .await
            .is_err()
    );

    let exact = principal("trusted-edge", Some(TENANT));
    let unverified_policy = SipListenerAuthPolicy::enabled_for_tenant(TENANT)
        .expect("tenant policy")
        .with_verified_mtls_peer("ab".repeat(32), exact);
    assert!(SipAdapter::from_config_with_listener_auth(
        signaling_config(reserve_udp_addr()),
        unverified_policy,
    )
    .await
    .is_err());

    assert!(SipListenerAuthPolicy::enabled_for_tenant(" tenant").is_err());
    assert!(SipListenerAuthPolicy::enabled_for_tenant("").is_err());
}

#[cfg(feature = "sip-policy")]
mod provisioned_digest {
    use super::*;
    use rvoip_sip::auth::SipDigestPolicyBindings;
    use rvoip_sip::{DigestAlgorithm, DigestChallenge, SipDigestAuthService};
    use rvoip_sip_core::Response;
    use rvoip_sip_policy::auth_failure::{AuthFailureObserver, AuthFailureObserverConfig};
    use rvoip_sip_policy::telemetry::{
        SamplingRate, TelemetryConfig, TelemetryOutcome, TelemetryScope, TelemetrySink,
        TelemetryStage,
    };
    use rvoip_sip_policy::ProvisionedTrunk;
    use std::net::Ipv6Addr;

    const REALM: &str = "digest-fixture-stale=true";
    const ISSUER: &str = "fixture-trunk-registry";
    const ACCOUNT: &str = "fixture-digest-a";
    const TRUNK: &str = "fixture-trunk-a";
    const OTHER_TENANT: &str = "fixture-tenant-b";
    const OTHER_ACCOUNT: &str = "fixture-digest-b";
    const OTHER_TRUNK: &str = "fixture-trunk-b";

    fn digest_fixture() -> (SipAuthService, String, String) {
        let password = Uuid::new_v4().to_string();
        let other_password = Uuid::new_v4().to_string();
        assert!(
            password != other_password,
            "fixture credentials must differ"
        );
        let service = SipAuthService::new()
            .with_digest_service(
                SipDigestAuthService::new(REALM).with_algorithm(DigestAlgorithm::SHA256),
            )
            .with_digest_user(ACCOUNT, password.as_str())
            .with_digest_user(OTHER_ACCOUNT, other_password.as_str());
        (service, password, other_password)
    }

    fn bindings(account: &str, tenant: &str, trunk: &str) -> SipDigestPolicyBindings {
        SipDigestPolicyBindings::new()
            .with_account(
                REALM,
                account,
                ProvisionedTrunk::new(ISSUER, tenant, trunk).unwrap(),
            )
            .expect("provision fixture account")
    }

    async fn start(
        ip: IpAddr,
        tenant: &str,
        service: &SipAuthService,
        bindings: &SipDigestPolicyBindings,
        observer: Option<Arc<AuthFailureObserver>>,
        telemetry: Option<TelemetryScope>,
    ) -> (
        Arc<SipAdapter>,
        SocketAddr,
        tokio::sync::mpsc::Receiver<OrchestratorAdapterEvent>,
    ) {
        let bind = StdUdpSocket::bind((ip, 0)).unwrap().local_addr().unwrap();
        let policy = SipListenerAuthPolicy::authenticated_for_tenant(tenant, service.clone())
            .unwrap()
            .with_digest_policy_bindings(bindings.clone())
            .unwrap();
        let policy = if let Some(observer) = observer {
            policy
                .with_auth_failure_observer("fixture-native-digest", observer)
                .unwrap()
        } else {
            policy
        };
        let policy = if let Some(telemetry) = telemetry {
            policy.with_telemetry(telemetry).unwrap()
        } else {
            policy
        };
        let adapter = SipAdapter::from_config_with_listener_auth(signaling_config(bind), policy)
            .await
            .expect("start tenant-bound loopback Digest listener");
        let events = adapter
            .try_subscribe_atomic_events()
            .expect("adapter control events");
        (adapter, bind, events)
    }

    async fn send(
        socket: &UdpSocket,
        destination: SocketAddr,
        call_id: &str,
        cseq: u32,
        proof: Option<&str>,
    ) {
        let branch = format!("z9hG4bK-{call_id}-{cseq}");
        let wire = invite_wire(destination, "UDP", call_id, cseq, &branch, proof);
        assert_eq!(
            socket.send_to(&wire, destination).await.unwrap(),
            wire.len()
        );
    }

    async fn final_response(socket: &UdpSocket, call_id: &str, sequence: u32) -> Response {
        tokio::time::timeout(Duration::from_secs(4), async {
            let mut buffer = vec![0u8; 16 * 1024];
            loop {
                let (size, _) = socket.recv_from(&mut buffer).await.unwrap();
                let Message::Response(response) = parse_message(&buffer[..size]).unwrap() else {
                    continue;
                };
                if response.status_code() >= 200
                    && response.call_id().is_some_and(|id| id.as_str() == call_id)
                    && response.cseq().is_some_and(|cseq| {
                        cseq.sequence() == sequence
                            && cseq.method() == &rvoip_sip_core::Method::Invite
                    })
                {
                    break response;
                }
            }
        })
        .await
        .expect("expected final auth response")
    }

    fn challenge(response: &Response) -> DigestChallenge {
        assert_eq!(response.status_code(), StatusCode::Unauthorized.as_u16());
        let header = response
            .raw_header_value(&HeaderName::WwwAuthenticate)
            .expect("Digest challenge header");
        DigestAuthenticator::parse_challenge(&header).expect("valid server Digest challenge")
    }

    fn answer(
        challenge: &DigestChallenge,
        destination: SocketAddr,
        account: &str,
        password: &str,
    ) -> String {
        let uri = format!("sip:bridge@{destination};transport=udp");
        let response = DigestAuth::compute_response_with_state(
            account, password, challenge, "INVITE", &uri, 1, None,
        )
        .expect("compute fixture Digest proof");
        DigestAuth::format_authorization_with_state(account, challenge, &uri, &response)
    }

    async fn shut_down(adapter: &SipAdapter) {
        adapter
            .coordinator()
            .shutdown_gracefully(Some(Duration::from_secs(1)))
            .await
            .expect("shutdown test listener");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn final_digest_failure_is_observed_once_without_changing_native_authentication() {
        let (service, password, other_password) = digest_fixture();
        let account_bindings = bindings(ACCOUNT, TENANT, TRUNK);
        let observer = Arc::new(AuthFailureObserver::new(
            AuthFailureObserverConfig::default(),
            rand::random(),
        ));
        let (sink, _receiver) = TelemetrySink::channel(
            TelemetryConfig::new(1, SamplingRate::new(1, 1).unwrap())
                .unwrap()
                .with_key(1, rand::random()),
        );
        let telemetry = sink.tenant_scope(7, TENANT).unwrap();
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (adapter, address, mut events) = start(
            loopback,
            TENANT,
            &service,
            &account_bindings,
            Some(observer.clone()),
            Some(telemetry.clone()),
        )
        .await;
        let client = UdpSocket::bind((loopback, 0)).await.unwrap();
        const CALL: &str = "fixture-digest-behavior";

        send(&client, address, CALL, 1, None).await;
        let issued = challenge(&final_response(&client, CALL, 1).await);
        assert_eq!(observer.stats().recorded, 0);

        let wrong = answer(&issued, address, ACCOUNT, &other_password);
        let (prefix, value) = wrong.split_once("response=\"").unwrap();
        let (_, suffix) = value.split_once('"').unwrap();
        let malformed = format!("{prefix}response=\"fixture-short-proof\"{suffix}");
        send(&client, address, CALL, 2, Some(&malformed)).await;
        let retry = challenge(&final_response(&client, CALL, 2).await);
        assert_no_authenticated_event(&mut events).await;
        assert_eq!(observer.stats().recorded, 0);

        let wrong = answer(&retry, address, ACCOUNT, &other_password);
        send(&client, address, CALL, 3, Some(&wrong)).await;
        let retry = challenge(&final_response(&client, CALL, 3).await);
        for _ in 0..3 {
            send(&client, address, CALL, 3, Some(&wrong)).await;
            challenge(&final_response(&client, CALL, 3).await);
        }
        assert_no_authenticated_event(&mut events).await;
        let failed = observer.stats();
        assert_eq!(
            (failed.recorded, failed.transactions, failed.targets),
            (1, 1, 1)
        );
        assert_eq!((failed.volume_alerts, failed.enumeration_alerts), (0, 0));

        let valid = answer(&retry, address, ACCOUNT, &password);
        send(&client, address, CALL, 4, Some(&valid)).await;
        let verified = next_authenticated_principal(&mut events).await;
        assert_eq!(verified.method, AuthenticationMethod::SipDigest);
        assert_eq!(verified.issuer.as_deref(), Some(ISSUER));
        assert_eq!(verified.tenant.as_deref(), Some(TENANT));
        assert_eq!(verified.subject, TRUNK);

        send(&client, address, CALL, 5, Some(&valid)).await;
        let replay_challenge = challenge(&final_response(&client, CALL, 5).await);
        let foreign = answer(&replay_challenge, address, OTHER_ACCOUNT, &other_password);
        send(&client, address, CALL, 6, Some(&foreign)).await;
        assert_eq!(
            final_response(&client, CALL, 6).await.status(),
            StatusCode::Forbidden
        );
        assert_no_authenticated_event(&mut events).await;
        assert_eq!(observer.stats().recorded, 1);
        let stats = telemetry.stats();
        assert_eq!(
            (stats.offered, stats.enqueued, stats.dropped_full),
            (6, 1, 5)
        );
        let count = |outcome| stats.count(TelemetryStage::Authentication, outcome);
        assert_eq!(count(TelemetryOutcome::InitialChallenge), 1);
        assert_eq!(count(TelemetryOutcome::VerifiedFailure), 1);
        assert_eq!(count(TelemetryOutcome::Authenticated), 1);
        assert_eq!(count(TelemetryOutcome::Rejected), 3);
        shut_down(&adapter).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn correct_digest_from_a_changed_source_binds_the_provisioned_trunk() {
        let (service, password, other_password) = digest_fixture();
        let bindings = bindings(ACCOUNT, TENANT, TRUNK);
        let ipv4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let (first, first_addr, mut first_events) =
            start(ipv4, TENANT, &service, &bindings, None, None).await;
        let (moved, moved_addr, mut moved_events) =
            start(ipv6, TENANT, &service, &bindings, None, None).await;
        let first_client = UdpSocket::bind((ipv4, 0)).await.unwrap();
        let moved_client = UdpSocket::bind((ipv6, 0)).await.unwrap();
        assert_ne!(
            first_client.local_addr().unwrap().ip(),
            moved_client.local_addr().unwrap().ip()
        );
        const CALL: &str = "fixture-address-mobility";

        send(&first_client, first_addr, CALL, 1, None).await;
        let first_challenge = challenge(&final_response(&first_client, CALL, 1).await);
        let stats = bindings.stats();
        assert_eq!(
            (
                stats.initial_challenges,
                stats.invalid_proofs,
                stats.bound,
                stats.unbound
            ),
            (1, 0, 0, 0)
        );

        let incorrect = answer(&first_challenge, first_addr, ACCOUNT, &other_password);
        send(&first_client, first_addr, CALL, 2, Some(&incorrect)).await;
        let retry = challenge(&final_response(&first_client, CALL, 2).await);
        let stats = bindings.stats();
        assert_eq!(
            (
                stats.initial_challenges,
                stats.invalid_proofs,
                stats.bound,
                stats.unbound
            ),
            (1, 1, 0, 0)
        );
        assert_no_authenticated_event(&mut first_events).await;

        let correct = answer(&retry, moved_addr, ACCOUNT, &password);
        send(&moved_client, moved_addr, CALL, 3, Some(&correct)).await;
        let verified = next_authenticated_principal(&mut moved_events).await;
        assert_eq!(verified.method, AuthenticationMethod::SipDigest);
        assert_eq!(verified.issuer.as_deref(), Some(ISSUER));
        assert_eq!(verified.tenant.as_deref(), Some(TENANT));
        assert_eq!(verified.subject, TRUNK);
        let stats = bindings.stats();
        assert_eq!(
            (
                stats.initial_challenges,
                stats.invalid_proofs,
                stats.bound,
                stats.unbound,
                stats.stale_challenges
            ),
            (1, 1, 1, 0, 0)
        );
        shut_down(&first).await;
        shut_down(&moved).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn another_tenants_valid_digest_proof_is_authentic_but_never_bound_locally() {
        let (service, _, other_password) = digest_fixture();
        let local = bindings(ACCOUNT, TENANT, TRUNK);
        let foreign = bindings(OTHER_ACCOUNT, OTHER_TENANT, OTHER_TRUNK);
        assert!(
            SipListenerAuthPolicy::authenticated_for_tenant(TENANT, service.clone())
                .unwrap()
                .with_digest_policy_bindings(foreign.clone())
                .is_err()
        );
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let (restricted, address, mut blocked_events) =
            start(loopback, TENANT, &service, &local, None, None).await;
        let client = UdpSocket::bind((loopback, 0)).await.unwrap();
        const BLOCKED: &str = "fixture-foreign-denied";
        send(&client, address, BLOCKED, 1, None).await;
        let denied_challenge = challenge(&final_response(&client, BLOCKED, 1).await);
        let denied_proof = answer(&denied_challenge, address, OTHER_ACCOUNT, &other_password);
        send(&client, address, BLOCKED, 2, Some(&denied_proof)).await;
        assert_eq!(
            final_response(&client, BLOCKED, 2).await.status_code(),
            StatusCode::Forbidden.as_u16()
        );
        let stats = local.stats();
        assert_eq!(
            (
                stats.initial_challenges,
                stats.invalid_proofs,
                stats.bound,
                stats.unbound
            ),
            (1, 0, 0, 1)
        );
        assert_no_authenticated_event(&mut blocked_events).await;

        let (authorized, own_address, mut own_events) =
            start(loopback, OTHER_TENANT, &service, &foreign, None, None).await;
        const ALLOWED: &str = "fixture-foreign-own-listener";
        send(&client, own_address, ALLOWED, 1, None).await;
        let allowed_challenge = challenge(&final_response(&client, ALLOWED, 1).await);
        let allowed_proof = answer(
            &allowed_challenge,
            own_address,
            OTHER_ACCOUNT,
            &other_password,
        );
        send(&client, own_address, ALLOWED, 2, Some(&allowed_proof)).await;
        let verified = next_authenticated_principal(&mut own_events).await;
        assert_eq!(verified.method, AuthenticationMethod::SipDigest);
        assert_eq!(verified.issuer.as_deref(), Some(ISSUER));
        assert_eq!(verified.tenant.as_deref(), Some(OTHER_TENANT));
        assert_eq!(verified.subject, OTHER_TRUNK);
        let stats = foreign.stats();
        assert_eq!(
            (
                stats.initial_challenges,
                stats.invalid_proofs,
                stats.bound,
                stats.unbound
            ),
            (1, 0, 1, 0)
        );
        shut_down(&restricted).await;
        shut_down(&authorized).await;
    }
}
