//! Native REGISTER authorization and same-AOR mutation ordering.

#![cfg(feature = "sip-policy")]

#[path = "support/free_port.rs"]
mod free_port;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use free_port::{probe_udp_port, retry_address_in_use};
use rvoip_sip::policy::auth_failure::{
    AuthFailureObserver, AuthFailureObserverConfig, AuthFailureScope,
};
use rvoip_sip::policy::telemetry::{
    SamplingRate, TelemetryConfig, TelemetryOutcome, TelemetrySink, TelemetryStage,
};
use rvoip_sip::policy::{
    PolicyEngine, PolicyPack, ProvisionedTrunk, ResolvedRoute, RouteAccess, RouteFacts,
    RouteOperation, RoutePermission, Rule, RuleCondition, Stage, VerifiedPrincipal,
};
use rvoip_sip::{
    Config, DigestAuth, DigestAuthenticator, MediaMode, SipDigestPolicyBindings,
    SipRegistrationPolicy, SipRegistrationRouteResolver, UnifiedCoordinator,
};
use rvoip_sip_core::builder::SimpleRequestBuilder;
use rvoip_sip_core::types::headers::{HeaderAccess, HeaderValue};
use rvoip_sip_core::{
    parse_message, HeaderName, Message, Method, Response, StatusCode, TypedHeader,
};
use rvoip_sip_registrar::{
    AddressOfRecord, ContactInfo, ContactReachability, RegistrarError, Transport,
};
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const REALM: &str = "registration-policy.invalid";
const ISSUER: &str = "test-trunk-provisioning";
const TENANT: &str = "tenant-local";
const FOREIGN_TENANT: &str = "tenant-foreign";
const LOCAL_ACCOUNT: &str = "local-account";
const FOREIGN_ACCOUNT: &str = "foreign-account";
const IO_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Default)]
struct RegistrarRoutes {
    observed: Arc<Mutex<Vec<(String, bool)>>>,
}

impl SipRegistrationRouteResolver for RegistrarRoutes {
    fn resolve<'a>(
        &'a self,
        aor: &'a AddressOfRecord,
        principal: Option<VerifiedPrincipal<'a>>,
    ) -> RouteFacts<'a> {
        let expected = match aor.user() {
            LOCAL_ACCOUNT => VerifiedPrincipal::new(ISSUER, TENANT, "local-trunk"),
            FOREIGN_ACCOUNT => VerifiedPrincipal::new(ISSUER, FOREIGN_TENANT, "foreign-trunk"),
            _ => return RouteFacts::new(None, None),
        };
        self.observed
            .lock()
            .unwrap()
            .push((aor.user().to_owned(), principal == Some(expected)));
        let route = ResolvedRoute::new(
            TENANT,
            aor.as_str(),
            RouteOperation::Register,
            RouteAccess::Protected,
        );
        // Try an exact grant even for the foreign identity to exercise tenant alignment.
        RouteFacts::new(
            Some(route),
            principal.map(|principal| RoutePermission::new(principal, route)),
        )
    }
}

struct RegistrarClient {
    socket: UdpSocket,
    server: SocketAddr,
}

impl RegistrarClient {
    async fn send(
        &self,
        aor: &AddressOfRecord,
        contact: &str,
        call_id: &str,
        cseq: u32,
        expires: u32,
        proof: Option<&str>,
    ) {
        let mut request =
            SimpleRequestBuilder::new(Method::Register, &format!("sip:{}", self.server))
                .unwrap()
                .call_id(call_id)
                .cseq(cseq)
                .via_socket_addr(
                    self.socket.local_addr().unwrap(),
                    "UDP",
                    Some(&format!("z9hG4bK-{call_id}-{cseq}")),
                )
                .from("Fixture", aor.as_str(), Some("registration-policy-origin"))
                .to("Fixture", aor.as_str(), None)
                .contact(contact, None)
                .max_forwards(70)
                .expires(expires)
                .header(TypedHeader::Other(
                    HeaderName::PAssertedIdentity,
                    HeaderValue::Raw(format!("<{}>", aor.as_str()).into_bytes()),
                ));
        if let Some(proof) = proof {
            request = request.header(TypedHeader::Other(
                HeaderName::Authorization,
                HeaderValue::Raw(proof.as_bytes().to_vec()),
            ));
        }
        let wire = Message::Request(request.build()).to_bytes();
        assert_eq!(
            self.socket.send_to(&wire, self.server).await.unwrap(),
            wire.len()
        );
    }

    async fn response(&self, call_id: &str, cseq: u32) -> Response {
        timeout(IO_TIMEOUT, async {
            let mut buf = [0; 8192];
            loop {
                let (len, remote) = self.socket.recv_from(&mut buf).await.unwrap();
                assert_eq!(remote, self.server);
                let Message::Response(response) = parse_message(&buf[..len]).unwrap() else {
                    panic!("expected SIP response");
                };
                if response.status_code() >= 200
                    && response.call_id().is_some_and(|id| id.as_str() == call_id)
                    && response.cseq().is_some_and(|header| {
                        header.sequence() == cseq && header.method() == &Method::Register
                    })
                {
                    return response;
                }
            }
        })
        .await
        .expect("final REGISTER response")
    }

    async fn authenticate(
        &self,
        aor: &AddressOfRecord,
        contact: &str,
        call_id: &str,
        expires: u32,
        password: &str,
    ) -> Response {
        self.send(aor, contact, call_id, 1, expires, None).await;
        let response = self.response(call_id, 1).await;
        assert_eq!(response.status(), StatusCode::Unauthorized);
        let challenge = DigestAuthenticator::parse_challenge(
            &response
                .raw_header_value(&HeaderName::WwwAuthenticate)
                .unwrap(),
        )
        .unwrap();
        let uri = format!("sip:{}", self.server);
        let response = DigestAuth::compute_response_with_state(
            aor.user(),
            password,
            &challenge,
            "REGISTER",
            &uri,
            1,
            None,
        )
        .expect("compute fixture REGISTER proof");
        let proof =
            DigestAuth::format_authorization_with_state(aor.user(), &challenge, &uri, &response);
        self.send(aor, contact, call_id, 2, expires, Some(&proof))
            .await;
        self.response(call_id, 2).await
    }
}

fn existing_contact(uri: &str) -> ContactInfo {
    ContactInfo {
        uri: uri.to_owned(),
        instance_id: "preserve-this-binding".to_owned(),
        transport: Transport::UDP,
        user_agent: "test-owned-contact".to_owned(),
        expires: chrono::Utc::now() + chrono::Duration::minutes(5),
        q_value: 1.0,
        received: None,
        path: Vec::new(),
        methods: vec!["INVITE".to_owned()],
        reg_id: None,
        flow_id: None,
        reachability: ContactReachability::Unknown,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registrar_authorizes_digest_bound_routes_before_preparing_mutations() {
    let local_password = Uuid::new_v4().to_string();
    let foreign_password = Uuid::new_v4().to_string();
    assert!(
        local_password != foreign_password,
        "fixture credentials must differ"
    );
    let (server, server_addr) = retry_address_in_use("start local policy registrar", || async {
        let addr = SocketAddr::from(([127, 0, 0, 1], probe_udp_port()));
        let mut config = Config::on("registrar", addr.ip(), addr.port());
        config.media_mode = MediaMode::SignalingOnly { sdp_rtp_port: 9 };
        Ok((UnifiedCoordinator::new(config).await?, addr))
    })
    .await;
    let client = RegistrarClient {
        socket: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
        server: server_addr,
    };
    let bindings = SipDigestPolicyBindings::new()
        .with_account(
            REALM,
            LOCAL_ACCOUNT,
            ProvisionedTrunk::new(ISSUER, TENANT, "local-trunk").unwrap(),
        )
        .unwrap()
        .with_account(
            REALM,
            FOREIGN_ACCOUNT,
            ProvisionedTrunk::new(ISSUER, FOREIGN_TENANT, "foreign-trunk").unwrap(),
        )
        .unwrap();
    let engine = PolicyEngine::compile(PolicyPack::single(
        1,
        Rule::new(
            "register-permission",
            Stage::Authorization,
            RuleCondition::RequireRoutePermission,
        ),
    ))
    .unwrap();
    let resolver = RegistrarRoutes::default();
    let (sink, _receiver) =
        TelemetrySink::channel(TelemetryConfig::new(1, SamplingRate::new(1, 1).unwrap()).unwrap());
    let telemetry = sink.scope(8).unwrap();
    let policy = SipRegistrationPolicy::new(Arc::new(engine), bindings, resolver.clone())
        .with_telemetry(telemetry.clone())
        .unwrap();
    let registrar = server
        .start_registration_server_with_policy(
            REALM,
            HashMap::from([
                (LOCAL_ACCOUNT.to_owned(), local_password.clone()),
                (FOREIGN_ACCOUNT.to_owned(), foreign_password.clone()),
            ]),
            policy,
        )
        .await
        .expect("install bundled registration policy");

    let local_aor = AddressOfRecord::from_user_domain(LOCAL_ACCOUNT, REALM).unwrap();
    let foreign_aor = AddressOfRecord::from_user_domain(FOREIGN_ACCOUNT, REALM).unwrap();
    let contact_host = client.socket.local_addr().unwrap();
    let local_contact = format!("sip:local@{contact_host}");
    let old_contact = format!("sip:original@{contact_host}");
    let replacement = format!("sip:replacement@{contact_host}");
    registrar
        .register_aor(&foreign_aor, existing_contact(&old_contact), Some(600))
        .await
        .unwrap();
    let before = registrar.lookup_aor(&foreign_aor).await.unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].uri, old_contact);

    // A denied response must arrive without waiting on this same-AOR mutation lease.
    let mutation_spy = registrar
        .prepare_register_aor(&foreign_aor, existing_contact(&replacement), Some(600))
        .await
        .unwrap();
    client
        .send(
            &local_aor,
            &local_contact,
            "anonymous-register",
            1,
            300,
            None,
        )
        .await;
    assert_eq!(
        client.response("anonymous-register", 1).await.status(),
        StatusCode::Unauthorized
    );
    assert!(matches!(
        registrar.lookup_aor(&local_aor).await,
        Err(RegistrarError::UserNotFound(_))
    ));
    assert!(resolver.observed.lock().unwrap().is_empty());

    for (contact, expires, call_id) in [
        (replacement.as_str(), 300, "foreign-update"),
        (old_contact.as_str(), 0, "foreign-removal"),
    ] {
        let response = client
            .authenticate(&foreign_aor, contact, call_id, expires, &foreign_password)
            .await;
        assert_eq!(response.status(), StatusCode::Forbidden);
        assert_eq!(registrar.lookup_aor(&foreign_aor).await.unwrap(), before);
    }
    drop(mutation_spy);

    let allowed = client
        .authenticate(
            &local_aor,
            &local_contact,
            "allowed-register",
            300,
            &local_password,
        )
        .await;
    assert_eq!(allowed.status(), StatusCode::Ok);
    timeout(IO_TIMEOUT, async {
        loop {
            match registrar.lookup_aor(&local_aor).await {
                Ok(bindings) => {
                    assert_eq!(bindings.len(), 1);
                    assert_eq!(bindings[0].uri, local_contact);
                    break;
                }
                Err(RegistrarError::UserNotFound(_)) => sleep(Duration::from_millis(5)).await,
                Err(error) => panic!("REGISTER binding lookup failed: {error:?}"),
            }
        }
    })
    .await
    .expect("one committed authorized binding");
    assert_eq!(
        *resolver.observed.lock().unwrap(),
        [
            (FOREIGN_ACCOUNT.to_owned(), true),
            (FOREIGN_ACCOUNT.to_owned(), true),
            (LOCAL_ACCOUNT.to_owned(), true),
        ]
    );
    let stats = telemetry.stats();
    assert_eq!(
        (stats.offered, stats.enqueued, stats.dropped_full),
        (10, 1, 9)
    );
    assert_eq!(
        stats.count(
            TelemetryStage::Authentication,
            TelemetryOutcome::InitialChallenge
        ),
        4
    );
    assert_eq!(
        stats.count(
            TelemetryStage::Authentication,
            TelemetryOutcome::Authenticated
        ),
        3
    );
    assert_eq!(
        stats.count(TelemetryStage::Authorization, TelemetryOutcome::Deny),
        2
    );
    assert_eq!(
        stats.count(TelemetryStage::Authorization, TelemetryOutcome::Continue),
        1
    );
    registrar.shutdown().await.unwrap();
    server.shutdown_gracefully(Some(IO_TIMEOUT)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registrar_observes_one_completed_digest_failure_for_a_retransmitted_request() {
    let local_password = Uuid::new_v4().to_string();
    let wrong_password = Uuid::new_v4().to_string();
    assert!(
        local_password != wrong_password,
        "fixture credentials must differ"
    );
    let (server, server_addr) = retry_address_in_use("start observed registrar", || async {
        let addr = SocketAddr::from(([127, 0, 0, 1], probe_udp_port()));
        let mut config = Config::on("registrar-observation", addr.ip(), addr.port());
        config.media_mode = MediaMode::SignalingOnly { sdp_rtp_port: 9 };
        Ok((UnifiedCoordinator::new(config).await?, addr))
    })
    .await;
    let client = RegistrarClient {
        socket: UdpSocket::bind("127.0.0.1:0").await.unwrap(),
        server: server_addr,
    };
    let observer = Arc::new(AuthFailureObserver::new(
        AuthFailureObserverConfig::default(),
        rand::random(),
    ));
    let bindings = SipDigestPolicyBindings::new()
        .with_account(
            REALM,
            LOCAL_ACCOUNT,
            ProvisionedTrunk::new(ISSUER, TENANT, "local-trunk").unwrap(),
        )
        .unwrap();
    let resolver = RegistrarRoutes::default();
    let scope = AuthFailureScope::new("registrar-observation", TENANT).unwrap();
    let policy = SipRegistrationPolicy::new(
        Arc::new(rvoip_sip::policy::baseline::route_permissions(1).unwrap()),
        bindings,
        resolver.clone(),
    )
    .with_auth_failure_observer(scope, Arc::clone(&observer))
    .unwrap();
    let registrar = server
        .start_registration_server_with_policy(
            REALM,
            HashMap::from([(LOCAL_ACCOUNT.to_owned(), local_password.clone())]),
            policy,
        )
        .await
        .unwrap();
    let aor = AddressOfRecord::from_user_domain(LOCAL_ACCOUNT, REALM).unwrap();
    let contact = format!("sip:local@{}", client.socket.local_addr().unwrap());
    let call_id = "observed-register";
    client.send(&aor, &contact, call_id, 1, 300, None).await;
    let initial = client.response(call_id, 1).await;
    assert_eq!(initial.status(), StatusCode::Unauthorized);
    assert_eq!(observer.stats().recorded, 0);

    let challenge = DigestAuthenticator::parse_challenge(
        &initial
            .raw_header_value(&HeaderName::WwwAuthenticate)
            .unwrap(),
    )
    .unwrap();
    let uri = format!("sip:{server_addr}");
    let response = DigestAuth::compute_response_with_state(
        LOCAL_ACCOUNT,
        &wrong_password,
        &challenge,
        "REGISTER",
        &uri,
        1,
        None,
    )
    .unwrap();
    let proof =
        DigestAuth::format_authorization_with_state(LOCAL_ACCOUNT, &challenge, &uri, &response);
    for _ in 0..2 {
        client
            .send(&aor, &contact, call_id, 2, 300, Some(&proof))
            .await;
        let response = client.response(call_id, 2).await;
        assert_eq!(response.status(), StatusCode::Unauthorized);
        assert!(response
            .raw_header_value(&HeaderName::WwwAuthenticate)
            .is_some());
    }
    assert_eq!(observer.stats().recorded, 1);
    assert_eq!(observer.stats().targets, 1);
    assert_eq!(observer.stats().volume_alerts, 0);
    assert_eq!(observer.stats().enumeration_alerts, 0);
    assert!(matches!(
        registrar.lookup_aor(&aor).await,
        Err(RegistrarError::UserNotFound(_))
    ));
    assert!(resolver.observed.lock().unwrap().is_empty());

    let granted = client
        .authenticate(
            &aor,
            &contact,
            "granted-after-failure",
            300,
            &local_password,
        )
        .await;
    assert_eq!(granted.status(), StatusCode::Ok);
    assert_eq!(
        *resolver.observed.lock().unwrap(),
        [(LOCAL_ACCOUNT.to_owned(), true)]
    );
    assert_eq!(observer.stats().recorded, 1);
    registrar.shutdown().await.unwrap();
    server.shutdown_gracefully(Some(IO_TIMEOUT)).await.unwrap();
}
