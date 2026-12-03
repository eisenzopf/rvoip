//! Authorization before the native proxy resolves or creates a downstream leg.

use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rvoip_core_traits::identity::{
    AuthenticatedPrincipal, AuthenticationMethod, CredentialKind, IdentityAssurance,
};
use rvoip_sip_core::builder::{SimpleRequestBuilder, SimpleResponseBuilder};
use rvoip_sip_core::types::headers::{HeaderName, HeaderValue};
use rvoip_sip_core::types::refer_to::ReferTo;
use rvoip_sip_core::{parse_message, Message, Method, Request, StatusCode, TypedHeader};
use rvoip_sip_dialog::transaction::transport::{TransportManager, TransportManagerConfig};
use rvoip_sip_dialog::transaction::{
    SipRequestAuthorization, SipRequestIngressAuthorizer, SipRequestIngressContext,
    TransactionManager,
};
use rvoip_sip_policy::telemetry::{
    SamplingRate, TelemetryConfig, TelemetryOutcome, TelemetrySink, TelemetryStage,
};
use rvoip_sip_policy::{
    DecisionReason, Mode, PolicyEngine, PolicyPack, ResolvedRoute, RouteAccess, RouteFacts,
    RouteOperation, RoutePermission, Rule, RuleCondition, Stage, VerifiedPrincipal,
};
use rvoip_sip_proxy::{
    ProxyConfig, ProxyRouteLookup, ProxyRouteOperation, ProxyRoutePolicy, ProxyRouteResolver,
    ProxyRouteTarget, ProxyRuntimeOptions, ProxyTarget, StatefulProxy, UriRouteDecision,
    UriRouteFn,
};
use rvoip_sip_transport::{resolver::ResolvedTarget, transport::TransportType};
use tokio::net::UdpSocket;
use tokio::time::timeout;

#[path = "support/routing.rs"]
mod routing;
use routing::{CannedResolver, FixedRedirectTargets};

const LOOPBACK: &str = "127.0.0.1:0";
const DEADLINE: Duration = Duration::from_secs(3);
const TENANT: &str = "routing-tenant";
const FOREIGN_TENANT: &str = "other-routing-tenant";
const ISSUER: &str = "fixture-verifier";
const TRUNK: &str = "fixture-trunk";
const PUBLIC: &str = "sip:published@route.invalid";
const PROTECTED: &str = "sip:private@route.invalid";
const RELAY: &str = "sip:relay@route.invalid";
const UNCLASSIFIED: &str = "sip:unclassified@route.invalid";
const TRANSFER_RELAY: &str = "sip:transfer-relay@route.invalid";
const ALLOWED_REFER_TO: &str = "sip:published-transfer@route.invalid";
const DENIED_REFER_TO: &str = "sip:private-transfer@route.invalid";

#[derive(Debug)]
struct FixtureAuthorizer(&'static str, AuthenticationMethod);

#[async_trait]
impl SipRequestIngressAuthorizer for FixtureAuthorizer {
    async fn authorize(
        &self,
        _request: &Request,
        _context: &SipRequestIngressContext,
    ) -> SipRequestAuthorization {
        // The fixture supplies an already verified identity independent of SIP fields.
        SipRequestAuthorization::Authorized {
            principal: AuthenticatedPrincipal {
                subject: TRUNK.to_owned(),
                tenant: Some(self.0.to_owned()),
                issuer: Some(ISSUER.to_owned()),
                scopes: Vec::new(),
                expires_at: None,
                method: self.1,
                assurance: if self.1 == AuthenticationMethod::Anonymous {
                    IdentityAssurance::Anonymous
                } else {
                    IdentityAssurance::Identified {
                        credential_kind: CredentialKind::SipDigest,
                    }
                },
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Lookup {
    operation: ProxyRouteOperation,
    target: String,
    verified: Option<&'static str>,
}

struct RouteOracle {
    allowed_socket: SocketAddr,
    redirect_socket: Mutex<Option<SocketAddr>>,
    observed: Mutex<Vec<Lookup>>,
}

impl RouteOracle {
    fn calls(&self) -> Vec<Lookup> {
        self.observed.lock().unwrap().clone()
    }
}

impl ProxyRouteResolver for RouteOracle {
    fn resolve<'a>(&'a self, query: ProxyRouteLookup<'a>) -> RouteFacts<'a> {
        let target = match query.target {
            ProxyRouteTarget::Uri { next_hop, .. } => next_hop.to_string(),
            ProxyRouteTarget::Socket(route) => route.destination.to_string(),
            ProxyRouteTarget::ReferTo(refer_to) => refer_to.to_string(),
            _ => return RouteFacts::new(None, None),
        };
        let verified = [TENANT, FOREIGN_TENANT]
            .into_iter()
            .find(|tenant| query.principal == Some(VerifiedPrincipal::new(ISSUER, tenant, TRUNK)));
        let lookup_destination = match query.target {
            ProxyRouteTarget::Socket(route) if route.destination == self.allowed_socket => {
                query.request.uri().to_string()
            }
            _ => target.clone(),
        };
        let (operation, id, access, grant) = match (query.operation, lookup_destination.as_str()) {
            (ProxyRouteOperation::Forward, PUBLIC) => {
                (RouteOperation::Inbound, PUBLIC, RouteAccess::Public, false)
            }
            (ProxyRouteOperation::Forward, PROTECTED) => (
                RouteOperation::Inbound,
                PROTECTED,
                RouteAccess::Protected,
                true,
            ),
            (ProxyRouteOperation::Forward, RELAY) => {
                (RouteOperation::Relay, RELAY, RouteAccess::Protected, true)
            }
            (ProxyRouteOperation::Redirect, _) => (
                RouteOperation::Redirect,
                "protected-redirect",
                RouteAccess::Protected,
                matches!(query.target, ProxyRouteTarget::Socket(route)
                    if Some(route.destination) == *self.redirect_socket.lock().unwrap()),
            ),
            (ProxyRouteOperation::Transfer, TRANSFER_RELAY) => (
                RouteOperation::Transfer,
                TRANSFER_RELAY,
                RouteAccess::Protected,
                true,
            ),
            (ProxyRouteOperation::Transfer, ALLOWED_REFER_TO) => (
                RouteOperation::Transfer,
                ALLOWED_REFER_TO,
                RouteAccess::Protected,
                true,
            ),
            (ProxyRouteOperation::Transfer, DENIED_REFER_TO) => (
                RouteOperation::Transfer,
                DENIED_REFER_TO,
                RouteAccess::Protected,
                false,
            ),
            _ => (
                RouteOperation::Relay,
                UNCLASSIFIED,
                RouteAccess::Protected,
                false,
            ),
        };
        self.observed.lock().unwrap().push(Lookup {
            operation: query.operation,
            target,
            verified,
        });
        if id == UNCLASSIFIED {
            return RouteFacts::new(None, None);
        }
        let route = ResolvedRoute::new(TENANT, id, operation, access);
        // The deliberately exact foreign grant still requires tenant alignment.
        let permission = query
            .principal
            .filter(|_| grant)
            .map(|p| RoutePermission::new(p, route));
        RouteFacts::new(Some(route), permission)
    }
}

struct WireHarness {
    proxy: Arc<StatefulProxy>,
    engine: Arc<PolicyEngine>,
    address: SocketAddr,
    caller: UdpSocket,
    target: UdpSocket,
    dns: Arc<CannedResolver>,
    routes: Arc<RouteOracle>,
    task: tokio::task::JoinHandle<()>,
}

impl WireHarness {
    async fn start(tenant: Option<&'static str>) -> Self {
        Self::with_authorizer(
            tenant.map(|tenant| FixtureAuthorizer(tenant, AuthenticationMethod::SipDigest)),
        )
        .await
    }

    async fn with_authorizer(authorizer: Option<FixtureAuthorizer>) -> Self {
        let (mut transport, input) = TransportManager::new(TransportManagerConfig {
            enable_udp: true,
            enable_tcp: false,
            enable_ws: false,
            enable_tls: false,
            bind_addresses: vec![LOOPBACK.parse().unwrap()],
            ..Default::default()
        })
        .await
        .unwrap();
        transport.initialize().await.unwrap();
        let address = transport
            .default_transport()
            .await
            .unwrap()
            .local_addr()
            .unwrap();
        let authorizer = authorizer
            .map(|authorizer| Arc::new(authorizer) as Arc<dyn SipRequestIngressAuthorizer>);
        let (tm, events) = TransactionManager::with_transport_manager_and_index_capacity_and_dispatch_and_authorizer(
            transport, input, Some(32), None, None, None, authorizer,
        ).await.unwrap();
        let target = UdpSocket::bind(LOOPBACK).await.unwrap();
        let dns = Arc::new(CannedResolver::default());
        for destination in [PUBLIC, PROTECTED, RELAY, UNCLASSIFIED, TRANSFER_RELAY] {
            dns.set(
                destination,
                vec![ResolvedTarget::immediate(
                    target.local_addr().unwrap(),
                    TransportType::Udp,
                )],
            )
            .await;
        }
        let route_fn: UriRouteFn = Arc::new(|request| {
            Some(UriRouteDecision::to(ProxyTarget::new(
                request.uri().clone(),
            )))
        });
        let proxy = StatefulProxy::with_uri_routes(
            Arc::new(tm),
            route_fn,
            ProxyConfig::default(),
            ProxyRuntimeOptions::default().with_resolver(dns.clone()),
        );
        let routes = Arc::new(RouteOracle {
            allowed_socket: target.local_addr().unwrap(),
            redirect_socket: Mutex::default(),
            observed: Mutex::default(),
        });
        let engine = Arc::new(PolicyEngine::compile(require_permission(1)).unwrap());
        proxy.set_route_policy(Some(ProxyRoutePolicy::new(engine.clone(), routes.clone())));
        let task = proxy.clone().run(events);
        Self {
            proxy,
            engine,
            address,
            caller: UdpSocket::bind(LOOPBACK).await.unwrap(),
            target,
            dns,
            routes,
            task,
        }
    }

    async fn send(&self, method: Method, call_id: &str, destination: &str, refer_to: Option<&str>) {
        let caller = self.caller.local_addr().unwrap();
        let mut builder = SimpleRequestBuilder::new(method, destination)
            .unwrap()
            .from(
                "Fixture",
                &format!("sip:sender@{caller}"),
                Some("route-policy-fixture"),
            )
            .to("Destination", destination, None)
            .call_id(call_id)
            .cseq(1)
            .contact(&format!("sip:sender@{caller}"), None)
            .via_socket_addr(caller, "UDP", Some(&format!("z9hG4bK-{call_id}")))
            .max_forwards(70)
            .header(TypedHeader::Other(
                HeaderName::PAssertedIdentity,
                HeaderValue::Raw(b"<sip:fixture-trunk@trusted.invalid>".to_vec()),
            ));
        if let Some(refer_to) = refer_to {
            builder = builder.header(TypedHeader::ReferTo(ReferTo::from_str(refer_to).unwrap()));
        }
        let bytes = Message::Request(builder.build()).to_bytes();
        assert_eq!(
            self.caller.send_to(&bytes, self.address).await.unwrap(),
            bytes.len()
        );
    }

    async fn forwarded(&self, call_id: &str, method: Method, destination: &str) -> Request {
        receive_request(&self.target, self.address, call_id, method, destination).await
    }

    async fn reply(&self, request: &Request, status: StatusCode, contact: Option<&str>) {
        send_response(&self.target, self.address, request, status, contact).await;
    }

    async fn upstream_final(&self, call_id: &str, expected: StatusCode) {
        timeout(DEADLINE, async {
            let mut buf = [0; 8192];
            loop {
                let (len, from) = self.caller.recv_from(&mut buf).await.unwrap();
                assert_eq!(from, self.address);
                let Message::Response(response) = parse_message(&buf[..len]).unwrap() else {
                    panic!("expected upstream response");
                };
                if response.status_code() >= 200
                    && response.call_id().is_some_and(|id| id.as_str() == call_id)
                {
                    assert_eq!(response.status(), expected, "call {call_id}");
                    return;
                }
            }
        })
        .await
        .expect("upstream final response deadline");
    }

    async fn no_branches(&self) {
        let retention = self.proxy.retention_snapshot();
        assert_eq!(retention.downstream_invite_indexes, 0);
        assert_eq!(retention.downstream_slot_reservations, 0);
        assert!(self.dns.calls().await.is_empty());
        no_datagram(&self.target).await;
    }
}

impl Drop for WireHarness {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn require_permission(revision: u64) -> PolicyPack {
    PolicyPack::single(
        revision,
        Rule::new(
            "proxy-permission",
            Stage::Authorization,
            RuleCondition::RequireRoutePermission,
        ),
    )
}

async fn receive_request(
    socket: &UdpSocket,
    proxy: SocketAddr,
    call_id: &str,
    method: Method,
    destination: &str,
) -> Request {
    let mut buf = [0; 8192];
    let (len, from) = timeout(DEADLINE, socket.recv_from(&mut buf))
        .await
        .expect("forwarded SIP request deadline")
        .unwrap();
    assert_eq!(from, proxy);
    let Message::Request(request) = parse_message(&buf[..len]).unwrap() else {
        panic!("expected downstream request");
    };
    assert_eq!(request.method(), method);
    assert_eq!(request.uri().to_string(), destination);
    assert_eq!(request.call_id().unwrap().as_str(), call_id);
    request
}

async fn send_response(
    socket: &UdpSocket,
    proxy: SocketAddr,
    request: &Request,
    status: StatusCode,
    contact: Option<&str>,
) {
    let mut builder = SimpleResponseBuilder::response_from_request(request, status, None);
    if let Some(contact) = contact {
        builder = builder.contact(contact, None);
    }
    let bytes = Message::Response(builder.build()).to_bytes();
    assert_eq!(socket.send_to(&bytes, proxy).await.unwrap(), bytes.len());
}

async fn no_datagram(socket: &UdpSocket) {
    let mut buf = [0; 8192];
    assert!(
        timeout(Duration::from_millis(60), socket.recv_from(&mut buf))
            .await
            .is_err(),
        "denied destination received SIP traffic"
    );
}

#[tokio::test]
async fn anonymous_public_inbound_only_and_wrong_tenant_protected_routes() {
    let anonymous = WireHarness::start(None).await;
    for (call_id, target) in [
        ("anonymous-protected", PROTECTED),
        ("anonymous-relay", RELAY),
        ("unknown-classification", UNCLASSIFIED),
    ] {
        anonymous.send(Method::Invite, call_id, target, None).await;
        anonymous
            .upstream_final(call_id, StatusCode::Forbidden)
            .await;
    }
    anonymous.no_branches().await;
    assert_eq!(anonymous.routes.calls().len(), 3);
    assert!(anonymous
        .routes
        .calls()
        .iter()
        .all(|call| call.verified.is_none()));

    let call_id = "anonymous-published";
    anonymous.send(Method::Invite, call_id, PUBLIC, None).await;
    let downstream = anonymous.forwarded(call_id, Method::Invite, PUBLIC).await;
    anonymous.reply(&downstream, StatusCode::Ok, None).await;
    anonymous.upstream_final(call_id, StatusCode::Ok).await;
    assert_eq!(anonymous.dns.calls().await, [PUBLIC]);

    let foreign = WireHarness::start(Some(FOREIGN_TENANT)).await;
    for (call_id, destination) in [("foreign-protected", PROTECTED), ("foreign-relay", RELAY)] {
        foreign
            .send(Method::Invite, call_id, destination, None)
            .await;
        foreign.upstream_final(call_id, StatusCode::Forbidden).await;
    }
    foreign.no_branches().await;
    assert_eq!(foreign.routes.calls().len(), 2);
    assert!(foreign
        .routes
        .calls()
        .iter()
        .all(|call| call.verified == Some(FOREIGN_TENANT)));

    let named_anonymous = WireHarness::with_authorizer(Some(FixtureAuthorizer(
        TENANT,
        AuthenticationMethod::Anonymous,
    )))
    .await;
    let call_id = "named-but-anonymous";
    named_anonymous
        .send(Method::Invite, call_id, PROTECTED, None)
        .await;
    named_anonymous
        .upstream_final(call_id, StatusCode::Forbidden)
        .await;
    named_anonymous.no_branches().await;
    assert_eq!(named_anonymous.routes.calls().len(), 1);
    assert_eq!(named_anonymous.routes.calls()[0].verified, None);
}

#[tokio::test]
async fn route_decision_counts_and_forwarding_survive_a_full_and_disconnected_detail_queue() {
    let harness = WireHarness::start(None).await;
    let (telemetry, details) =
        TelemetrySink::channel(TelemetryConfig::new(1, SamplingRate::new(1, 1).unwrap()).unwrap());
    let scope = telemetry.scope(1).unwrap();
    harness.proxy.set_route_policy(Some(
        ProxyRoutePolicy::new(harness.engine.clone(), harness.routes.clone())
            .with_telemetry(scope.clone()),
    ));

    for (call_id, target) in [
        ("denied-fill-queue", PROTECTED),
        ("denied-while-full", RELAY),
    ] {
        harness.send(Method::Invite, call_id, target, None).await;
        harness.upstream_final(call_id, StatusCode::Forbidden).await;
    }
    harness.no_branches().await;

    let call_id = "allowed-while-full";
    harness.send(Method::Options, call_id, PUBLIC, None).await;
    let request = harness.forwarded(call_id, Method::Options, PUBLIC).await;
    harness.reply(&request, StatusCode::Ok, None).await;
    harness.upstream_final(call_id, StatusCode::Ok).await;

    let full = telemetry.stats();
    assert_eq!(
        full.count(TelemetryStage::Authorization, TelemetryOutcome::Deny),
        2
    );
    assert_eq!(
        full.count(TelemetryStage::Authorization, TelemetryOutcome::Continue),
        2
    );
    assert_eq!((full.offered, full.sampled, full.not_sampled), (4, 4, 0));
    assert_eq!(
        (full.enqueued, full.dropped_full, full.dropped_disconnected),
        (1, 3, 0)
    );

    let detail = details.try_recv().unwrap();
    assert_eq!(detail.stage, TelemetryStage::Authorization);
    assert_eq!(detail.outcome, TelemetryOutcome::Deny);
    assert_eq!(detail.route_operation, Some(RouteOperation::Inbound));
    assert_eq!(detail.route_access, Some(RouteAccess::Protected));
    assert_eq!(
        detail.reason,
        Some(DecisionReason::MissingVerifiedPrincipal)
    );
    assert!(matches!(
        details.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    drop(details);

    let call_id = "denied-after-disconnect";
    harness.send(Method::Invite, call_id, PROTECTED, None).await;
    harness.upstream_final(call_id, StatusCode::Forbidden).await;
    assert_eq!(harness.dns.calls().await, [PUBLIC]);
    no_datagram(&harness.target).await;

    let call_id = "allowed-after-disconnect";
    harness.send(Method::Options, call_id, PUBLIC, None).await;
    let request = harness.forwarded(call_id, Method::Options, PUBLIC).await;
    harness.reply(&request, StatusCode::Ok, None).await;
    harness.upstream_final(call_id, StatusCode::Ok).await;
    assert_eq!(harness.dns.calls().await, [PUBLIC, PUBLIC]);
    no_datagram(&harness.target).await;

    // A permitted URI route evaluates the next-hop URI and the concrete
    // socket. A denied URI stops after its first check, before DNS.
    let stats = telemetry.stats();
    assert_eq!(stats, scope.stats());
    assert_eq!(
        stats.count(TelemetryStage::Authorization, TelemetryOutcome::Deny),
        3
    );
    assert_eq!(
        stats.count(TelemetryStage::Authorization, TelemetryOutcome::Continue),
        4
    );
    assert_eq!((stats.offered, stats.sampled, stats.not_sampled), (7, 7, 0));
    assert_eq!(
        (
            stats.enqueued,
            stats.dropped_full,
            stats.dropped_disconnected
        ),
        (1, 3, 3)
    );
    assert_eq!(harness.routes.calls().len(), 7);
}

#[tokio::test]
async fn permitted_relay_does_not_extend_its_grant_to_a_redirect_destination() {
    let harness = WireHarness::start(Some(TENANT)).await;
    let forbidden = UdpSocket::bind(LOOPBACK).await.unwrap();
    let forbidden_address = forbidden.local_addr().unwrap();
    harness
        .proxy
        .set_redirect_interceptor(Some(Arc::new(FixedRedirectTargets {
            targets: vec![forbidden_address],
        })));

    let call_id = "allowed-relay-denied-redirect";
    harness.send(Method::Invite, call_id, RELAY, None).await;
    let downstream = harness.forwarded(call_id, Method::Invite, RELAY).await;
    assert_eq!(
        harness
            .proxy
            .retention_snapshot()
            .downstream_slot_reservations,
        1
    );
    // Activate a different revision and mode while the first leg is still
    // active. Its redirect must continue with the original enforce snapshot.
    harness
        .engine
        .reload(require_permission(2), Mode::Disabled)
        .unwrap();
    assert_eq!(harness.engine.begin_request().revision(), Some(2));
    harness
        .reply(
            &downstream,
            StatusCode::MovedTemporarily,
            Some(&format!("sip:redirect@{forbidden_address}")),
        )
        .await;
    harness.upstream_final(call_id, StatusCode::Forbidden).await;
    let ack = harness.forwarded(call_id, Method::Ack, RELAY).await;
    assert_eq!(
        ack.cseq().unwrap().sequence(),
        downstream.cseq().unwrap().sequence()
    );
    assert_eq!(
        ack.via_headers()[0].branch().unwrap(),
        downstream.via_headers()[0].branch().unwrap()
    );
    no_datagram(&forbidden).await;
    assert_eq!(harness.dns.calls().await, [RELAY]);
    assert_eq!(
        harness.routes.calls(),
        [
            Lookup {
                operation: ProxyRouteOperation::Forward,
                target: RELAY.to_owned(),
                verified: Some(TENANT)
            },
            Lookup {
                operation: ProxyRouteOperation::Forward,
                target: harness.target.local_addr().unwrap().to_string(),
                verified: Some(TENANT),
            },
            Lookup {
                operation: ProxyRouteOperation::Redirect,
                target: forbidden_address.to_string(),
                verified: Some(TENANT),
            },
        ]
    );
}

#[tokio::test]
async fn refer_requires_a_separate_grant_for_the_new_target_before_forwarding() {
    let harness = WireHarness::start(Some(TENANT)).await;
    let denied = "denied-refer-target";
    harness
        .send(Method::Refer, denied, TRANSFER_RELAY, Some(DENIED_REFER_TO))
        .await;
    harness.upstream_final(denied, StatusCode::Forbidden).await;
    harness.no_branches().await;
    assert_eq!(
        harness.routes.calls(),
        [Lookup {
            operation: ProxyRouteOperation::Transfer,
            target: DENIED_REFER_TO.to_owned(),
            verified: Some(TENANT),
        }]
    );

    let allowed = "allowed-refer-target";
    harness
        .send(
            Method::Refer,
            allowed,
            TRANSFER_RELAY,
            Some(ALLOWED_REFER_TO),
        )
        .await;
    let downstream = harness
        .forwarded(allowed, Method::Refer, TRANSFER_RELAY)
        .await;
    assert!(downstream.to_string().contains(ALLOWED_REFER_TO));
    harness.reply(&downstream, StatusCode::Accepted, None).await;
    harness.upstream_final(allowed, StatusCode::Accepted).await;
    assert_eq!(harness.dns.calls().await, [TRANSFER_RELAY]);
    assert_eq!(
        harness.routes.calls()[1..],
        [
            Lookup {
                operation: ProxyRouteOperation::Transfer,
                target: ALLOWED_REFER_TO.to_owned(),
                verified: Some(TENANT),
            },
            Lookup {
                operation: ProxyRouteOperation::Transfer,
                target: TRANSFER_RELAY.to_owned(),
                verified: Some(TENANT),
            },
            Lookup {
                operation: ProxyRouteOperation::Transfer,
                target: harness.target.local_addr().unwrap().to_string(),
                verified: Some(TENANT),
            },
        ]
    );
}

#[tokio::test]
async fn approved_relay_uri_cannot_dial_an_unapproved_resolver_candidate() {
    let harness = WireHarness::start(Some(TENANT)).await;
    let forbidden = UdpSocket::bind(LOOPBACK).await.unwrap();
    let forbidden_address = forbidden.local_addr().unwrap();
    let allowed_address = harness.target.local_addr().unwrap();
    harness
        .dns
        .set(
            RELAY,
            vec![
                ResolvedTarget::immediate(forbidden_address, TransportType::Udp),
                ResolvedTarget::immediate(allowed_address, TransportType::Udp),
            ],
        )
        .await;

    let call_id = "approved-uri-denied-candidate";
    harness.send(Method::Invite, call_id, RELAY, None).await;
    let downstream = harness.forwarded(call_id, Method::Invite, RELAY).await;
    harness.reply(&downstream, StatusCode::Ok, None).await;
    harness.upstream_final(call_id, StatusCode::Ok).await;
    no_datagram(&forbidden).await;
    assert_eq!(harness.dns.calls().await, [RELAY]);
    assert_eq!(
        harness
            .routes
            .calls()
            .iter()
            .map(|call| call.target.clone())
            .collect::<Vec<_>>(),
        [
            RELAY.to_owned(),
            forbidden_address.to_string(),
            allowed_address.to_string()
        ]
    );
}

#[tokio::test]
async fn explicitly_granted_redirect_creates_one_new_branch() {
    let harness = WireHarness::start(Some(TENANT)).await;
    let redirect = UdpSocket::bind(LOOPBACK).await.unwrap();
    let redirect_address = redirect.local_addr().unwrap();
    *harness.routes.redirect_socket.lock().unwrap() = Some(redirect_address);
    harness
        .proxy
        .set_redirect_interceptor(Some(Arc::new(FixedRedirectTargets {
            targets: vec![redirect_address],
        })));

    let call_id = "explicitly-permitted-redirect";
    harness.send(Method::Invite, call_id, RELAY, None).await;
    let original = harness.forwarded(call_id, Method::Invite, RELAY).await;
    harness
        .reply(
            &original,
            StatusCode::MovedTemporarily,
            Some(&format!("sip:redirect@{redirect_address}")),
        )
        .await;
    let redirected =
        receive_request(&redirect, harness.address, call_id, Method::Invite, RELAY).await;
    assert_ne!(
        original.via_headers()[0].branch().unwrap(),
        redirected.via_headers()[0].branch().unwrap()
    );
    send_response(
        &redirect,
        harness.address,
        &redirected,
        StatusCode::Ok,
        None,
    )
    .await;
    harness.upstream_final(call_id, StatusCode::Ok).await;
    no_datagram(&redirect).await;
    assert_eq!(
        harness.routes.calls().last(),
        Some(&Lookup {
            operation: ProxyRouteOperation::Redirect,
            target: redirect_address.to_string(),
            verified: Some(TENANT),
        })
    );
}
