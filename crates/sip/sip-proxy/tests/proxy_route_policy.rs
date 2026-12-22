//! Authorization before the native proxy resolves or creates a downstream leg.

use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rvoip_core_traits::identity::{
    AuthenticatedPrincipal, AuthenticationMethod, CredentialKind, IdentityAssurance,
};
use rvoip_sip_core::builder::{SimpleRequestBuilder, SimpleResponseBuilder};
use rvoip_sip_core::types::headers::{HeaderName, HeaderValue};
use rvoip_sip_core::types::refer_to::ReferTo;
use rvoip_sip_core::{parse_message, Message, Method, Request, StatusCode, TypedHeader, Uri};
use rvoip_sip_dialog::transaction::manager::TransactionManagerRetentionCounts;
use rvoip_sip_dialog::transaction::transport::{TransportManager, TransportManagerConfig};
use rvoip_sip_dialog::transaction::{
    SipRequestAuthorization, SipRequestIngressAuthorizer, SipRequestIngressContext,
    TransactionManager,
};
use rvoip_sip_policy::telemetry::{
    SamplingRate, TelemetryConfig, TelemetryOutcome, TelemetryReceiver, TelemetrySink,
    TelemetryStage,
};
use rvoip_sip_policy::{
    ConcurrencyDenied, ConcurrencyLimiter, DecisionReason, Mode, PolicyEngine, PolicyPack,
    RateDecision, RateLimit, RateLimiter, RateLimiterConfig, ReloadError, ResolvedRoute,
    RouteAccess, RouteFacts, RouteOperation, RoutePermission, Rule, RuleCondition, Stage,
    VerifiedPrincipal, MAX_LIVE_REVISIONS, SCHEMA_VERSION,
};
use rvoip_sip_proxy::{
    ProxyConfig, ProxyRouteLookup, ProxyRouteOperation, ProxyRoutePolicy, ProxyRouteResolver,
    ProxyRouteTarget, ProxyRuntimeOptions, ProxyTarget, StatefulProxy, UriRouteDecision,
    UriRouteFn,
};
use rvoip_sip_transport::{
    resolver::{ResolvedTarget, Resolver, ResolverError},
    transport::TransportType,
};
use tokio::net::UdpSocket;
use tokio::sync::Barrier;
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
                trusted_network: None,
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

struct ResolveGate {
    destination: &'static str,
    armed: AtomicBool,
    entered: Barrier,
    resume: Barrier,
}

impl ResolveGate {
    fn new(destination: &'static str) -> Self {
        Self {
            destination,
            armed: AtomicBool::new(true),
            entered: Barrier::new(2),
            resume: Barrier::new(2),
        }
    }
}

struct GatedResolver {
    dns: Arc<CannedResolver>,
    gate: Arc<ResolveGate>,
}

#[async_trait]
impl Resolver for GatedResolver {
    async fn resolve(&self, uri: &Uri) -> Result<Vec<ResolvedTarget>, ResolverError> {
        if uri.to_string() == self.gate.destination
            && self.gate.armed.swap(false, Ordering::Relaxed)
        {
            self.gate.entered.wait().await;
            self.gate.resume.wait().await;
        }
        self.dns.resolve(uri).await
    }
}

struct WireHarness {
    proxy: Arc<StatefulProxy>,
    transactions: Arc<TransactionManager>,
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
        Self::with_config(authorizer, LOOPBACK.parse().unwrap(), None).await
    }

    async fn with_config(
        authorizer: Option<FixtureAuthorizer>,
        bind: SocketAddr,
        resolution_gate: Option<Arc<ResolveGate>>,
    ) -> Self {
        let (mut transport, input) = TransportManager::new(TransportManagerConfig {
            enable_udp: true,
            enable_tcp: false,
            enable_ws: false,
            enable_tls: false,
            bind_addresses: vec![bind],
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
        let resolver: Arc<dyn Resolver> = match resolution_gate {
            Some(gate) => Arc::new(GatedResolver {
                dns: dns.clone(),
                gate,
            }),
            None => dns.clone(),
        };
        let transactions = Arc::new(tm);
        let proxy = StatefulProxy::with_uri_routes(
            transactions.clone(),
            route_fn,
            ProxyConfig::default(),
            ProxyRuntimeOptions::default().with_resolver(resolver),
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
            transactions,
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

const LIFECYCLE_SDP: &str = concat!(
    "v=0\r\n",
    "o=fixture 1 1 IN IP4 127.0.0.1\r\n",
    "s=loopback\r\n",
    "c=IN IP4 127.0.0.1\r\n",
    "t=0 0\r\n",
    "m=audio 4000 RTP/AVP 0\r\n",
);
const LIFECYCLE_PEER_TAG: &str = "policy-lifecycle-peer";

async fn send_lifecycle_call_request(
    harness: &WireHarness,
    method: Method,
    call_id: &str,
    destination: &str,
) {
    let caller = harness.caller.local_addr().unwrap();
    let from = format!("sip:caller@{caller}");
    let tag = (method != Method::Invite).then_some(LIFECYCLE_PEER_TAG);
    let sequence = if method == Method::Bye { 2 } else { 1 };
    let mut builder = SimpleRequestBuilder::new(method.clone(), destination)
        .unwrap()
        .from("Fixture caller", &from, Some("lifecycle-origin"))
        .to("Fixture backend", destination, tag)
        .call_id(call_id)
        .cseq(sequence)
        .contact(&from, None)
        .via_socket_addr(caller, "UDP", Some(&format!("z9hG4bK-lifecycle-{method}")))
        .max_forwards(70);
    if method == Method::Invite {
        builder = builder.content_type("application/sdp").body(LIFECYCLE_SDP);
    }
    let wire = Message::Request(builder.build()).to_bytes();
    assert_eq!(
        harness
            .caller
            .send_to(&wire, harness.address)
            .await
            .unwrap(),
        wire.len()
    );
}

fn install_lifecycle_policy(harness: &WireHarness) -> (TelemetrySink, TelemetryReceiver) {
    let (telemetry, details) =
        TelemetrySink::channel(TelemetryConfig::new(2, SamplingRate::new(1, 1).unwrap()).unwrap());
    harness.proxy.set_route_policy(Some(
        ProxyRoutePolicy::new(harness.engine.clone(), harness.routes.clone())
            .with_telemetry(telemetry.scope(1).unwrap()),
    ));
    (telemetry, details)
}

async fn complete_lifecycle_options(harness: &WireHarness, call_id: &str) {
    harness.send(Method::Options, call_id, PUBLIC, None).await;
    let request = harness.forwarded(call_id, Method::Options, PUBLIC).await;
    harness.reply(&request, StatusCode::Ok, None).await;
    harness.upstream_final(call_id, StatusCode::Ok).await;
}

async fn stop_lifecycle_proxy(harness: &mut WireHarness) {
    timeout(DEADLINE, harness.transactions.shutdown())
        .await
        .expect("transaction manager shutdown deadline");
    assert_eq!(
        harness.transactions.retention_counts(),
        TransactionManagerRetentionCounts::default()
    );
    // The test owns the proxy event task. Its manager and transport have
    // already shut down and drained their resources.
    harness.task.abort();
    let _ = (&mut harness.task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_dialog_survives_reload_churn_telemetry_loss_and_listener_restart() {
    const REVISION: u64 = 8;
    const CALL_ID: &str = "policy-lifecycle-dialog";
    let gate = Arc::new(ResolveGate::new(PUBLIC));
    let mut harness = WireHarness::with_config(
        Some(FixtureAuthorizer(TENANT, AuthenticationMethod::SipDigest)),
        LOOPBACK.parse().unwrap(),
        Some(gate.clone()),
    )
    .await;
    let (telemetry, details) = install_lifecycle_policy(&harness);
    let verified = VerifiedPrincipal::new(ISSUER, TENANT, TRUNK);
    let concurrency = ConcurrencyLimiter::new(2, 1).unwrap();
    let permit = concurrency.try_reserve(verified).unwrap();

    send_lifecycle_call_request(&harness, Method::Invite, CALL_ID, PUBLIC).await;
    timeout(DEADLINE, gate.entered.wait())
        .await
        .expect("authorized INVITE entered the local resolver");
    assert_eq!(
        harness.transactions.retention_counts().server_transactions,
        1
    );
    assert_eq!(telemetry.stats().offered, 1);
    no_datagram(&harness.target).await;

    let phase = Arc::new(Barrier::new(3));
    let valid = {
        let engine = harness.engine.clone();
        let phase = phase.clone();
        tokio::spawn(async move {
            for revision in 2..=REVISION {
                phase.wait().await;
                engine
                    .reload(require_permission(revision), Mode::Enforce)
                    .unwrap();
                phase.wait().await;
            }
        })
    };
    let invalid = {
        let engine = harness.engine.clone();
        let phase = phase.clone();
        tokio::spawn(async move {
            for _ in 2..=REVISION {
                phase.wait().await;
                let invalid = PolicyPack::new(SCHEMA_VERSION + 1, REVISION + 1, Vec::new());
                assert!(matches!(
                    engine.reload(invalid, Mode::Disabled),
                    Err(ReloadError::InvalidPack(_))
                ));
                phase.wait().await;
            }
        })
    };
    timeout(DEADLINE, async {
        for expected in 2..=REVISION {
            phase.wait().await;
            phase.wait().await;
            assert_eq!(harness.engine.begin_request().revision(), Some(expected));
            assert_eq!(harness.engine.begin_request().mode(), Mode::Enforce);
            assert!(harness.engine.live_revisions() <= MAX_LIVE_REVISIONS);
        }
        valid.await.unwrap();
        invalid.await.unwrap();
    })
    .await
    .expect("concurrent reload work completed while the INVITE was held");

    // Charge out-of-band documentation addresses only. All SIP sockets
    // and DNS answers in this fixture stay on local loopback.
    let epoch = std::time::Instant::now();
    let seconds = Arc::new(AtomicU64::new(0));
    let clock = {
        let seconds = seconds.clone();
        move || epoch + Duration::from_secs(seconds.load(Ordering::Relaxed))
    };
    let tick = Duration::from_secs(1);
    let limiter_config = RateLimiterConfig::new(
        RateLimit::new(16, tick, 16).unwrap(),
        RateLimit::new(1, tick, 1).unwrap(),
        4,
        tick,
    )
    .unwrap();
    let limiter = RateLimiter::new(limiter_config, clock.clone());
    for octet in 1..=64 {
        let source = Ipv4Addr::new(192, 0, 2, octet).into();
        let expected = match octet {
            1..=4 => RateDecision::Allowed,
            5..=16 => RateDecision::AllowedAggregateFallback,
            _ => RateDecision::AggregateLimited,
        };
        assert_eq!(limiter.check_source(source), expected);
    }
    assert_eq!(limiter.stats().tracked_keys, 4);
    assert_eq!(limiter.stats().saturation_count, 60);
    assert_eq!(concurrency.in_flight(), 1);
    assert!(matches!(
        concurrency.try_reserve(verified),
        Err(ConcurrencyDenied::PrincipalLimit)
    ));

    timeout(DEADLINE, gate.resume.wait()).await.unwrap();
    let invite = harness.forwarded(CALL_ID, Method::Invite, PUBLIC).await;
    assert_eq!(invite.body(), LIFECYCLE_SDP.as_bytes());
    let answer = SimpleResponseBuilder::response_from_request(&invite, StatusCode::Ok, None)
        .to("Fixture backend", PUBLIC, Some(LIFECYCLE_PEER_TAG))
        .contact(PUBLIC, None)
        .content_type("application/sdp")
        .body(LIFECYCLE_SDP)
        .build();
    let wire = Message::Response(answer).to_bytes();
    harness
        .target
        .send_to(&wire, harness.address)
        .await
        .unwrap();
    harness.upstream_final(CALL_ID, StatusCode::Ok).await;
    for _ in 0..2 {
        let decision = details.try_recv().expect("pinned URI and socket decisions");
        assert_eq!(decision.revision, Some(1));
        assert_eq!(decision.outcome, TelemetryOutcome::Continue);
    }

    send_lifecycle_call_request(&harness, Method::Ack, CALL_ID, PUBLIC).await;
    harness.forwarded(CALL_ID, Method::Ack, PUBLIC).await;
    details.try_iter().for_each(drop);
    complete_lifecycle_options(&harness, "current-revision-options").await;
    let blocked_dns = harness.dns.calls().await;
    harness
        .send(Method::Invite, "denied-while-active", UNCLASSIFIED, None)
        .await;
    harness
        .upstream_final("denied-while-active", StatusCode::Forbidden)
        .await;
    assert_eq!(harness.dns.calls().await, blocked_dns);
    no_datagram(&harness.target).await;
    assert_eq!(telemetry.stats().dropped_full, 1);
    for _ in 0..2 {
        let decision = details
            .try_recv()
            .expect("current URI and socket decisions");
        assert_eq!(decision.revision, Some(REVISION));
        assert_eq!(decision.outcome, TelemetryOutcome::Continue);
    }

    harness.engine.rollback().unwrap();
    assert_eq!(
        harness.engine.begin_request().revision(),
        Some(REVISION - 1)
    );
    assert!(matches!(
        harness
            .engine
            .reload(require_permission(REVISION), Mode::Enforce),
        Err(ReloadError::NonIncreasingRevision { .. })
    ));
    harness
        .send(Method::Invite, "denied-after-rollback", UNCLASSIFIED, None)
        .await;
    harness
        .upstream_final("denied-after-rollback", StatusCode::Forbidden)
        .await;
    assert_eq!(harness.dns.calls().await, blocked_dns);
    no_datagram(&harness.target).await;
    let denied = details.try_recv().expect("rollback route denial");
    assert_eq!(denied.revision, Some(REVISION - 1));
    assert_eq!(denied.outcome, TelemetryOutcome::Deny);
    drop(details);

    send_lifecycle_call_request(&harness, Method::Bye, CALL_ID, PUBLIC).await;
    let bye = harness.forwarded(CALL_ID, Method::Bye, PUBLIC).await;
    assert_eq!(bye.cseq().unwrap().sequence(), 2);
    harness.reply(&bye, StatusCode::Ok, None).await;
    harness.upstream_final(CALL_ID, StatusCode::Ok).await;
    let final_stats = telemetry.stats();
    assert_eq!(final_stats.dropped_disconnected, 2);
    assert_eq!(
        final_stats.count(TelemetryStage::Authorization, TelemetryOutcome::Deny),
        2
    );
    assert_eq!(
        final_stats.sampled,
        final_stats.enqueued + final_stats.dropped_full + final_stats.dropped_disconnected
    );
    assert!(permit.release());
    assert_eq!(concurrency.in_flight(), 0);
    assert_eq!(concurrency.stats().tracked_principals, 0);
    seconds.store(1, Ordering::Relaxed);
    assert_eq!(limiter.stats().tracked_keys, 0);

    let original_address = harness.address;
    let prior_engine = harness.engine.clone();
    stop_lifecycle_proxy(&mut harness).await;
    drop(harness);
    assert!(prior_engine.live_revisions() <= 2);

    let mut restarted = WireHarness::with_config(
        Some(FixtureAuthorizer(TENANT, AuthenticationMethod::SipDigest)),
        original_address,
        None,
    )
    .await;
    let (fresh_telemetry, _receiver) = install_lifecycle_policy(&restarted);
    assert_eq!(restarted.address, original_address);
    assert_eq!(restarted.engine.begin_request().revision(), Some(1));
    assert_eq!(restarted.engine.live_revisions(), 1);
    assert_eq!(
        restarted.transactions.retention_counts(),
        TransactionManagerRetentionCounts::default()
    );
    assert_eq!(fresh_telemetry.stats().offered, 0);
    let fresh_limiter = RateLimiter::new(limiter_config, clock);
    assert_eq!(fresh_limiter.stats().tracked_keys, 0);
    assert_eq!(fresh_limiter.stats().saturation_count, 0);

    complete_lifecycle_options(&restarted, "after-restart").await;
    restarted
        .send(Method::Invite, "denied-after-restart", UNCLASSIFIED, None)
        .await;
    restarted
        .upstream_final("denied-after-restart", StatusCode::Forbidden)
        .await;
    assert_eq!(restarted.dns.calls().await, [PUBLIC]);
    no_datagram(&restarted.target).await;
    assert_eq!(
        fresh_telemetry
            .stats()
            .count(TelemetryStage::Authorization, TelemetryOutcome::Deny),
        1
    );
    stop_lifecycle_proxy(&mut restarted).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_analyzer_failure_keeps_live_proxy_authorization_unchanged() {
    use std::time::{Instant, UNIX_EPOCH};

    use rvoip_sip_policy::discovery::{
        CandidatePredicate, DiscoveryError, DiscoveryPlan, WindowError, WindowInput,
        DISCOVERY_SCHEMA_VERSION,
    };

    const START_MS: u64 = 1_760_000_000_000;
    const WIDTH_MS: u64 = 60_000;
    const CALL_ID: &str = "outage-in-flight-dialog";

    // Keep both destinations provisioned. The test principal's grant covers
    // the relay only, so the other protected destination cannot reach DNS.
    struct RelayOnly(Arc<RouteOracle>);

    impl ProxyRouteResolver for RelayOnly {
        fn resolve<'a>(&'a self, query: ProxyRouteLookup<'a>) -> RouteFacts<'a> {
            let facts = self.0.resolve(query);
            if query.request.uri().to_string() == PROTECTED {
                RouteFacts::new(facts.route, None)
            } else {
                facts
            }
        }
    }

    async fn wire_controls(harness: &WireHarness, allowed: &str, denied: &str) {
        let original_lookups = harness.routes.calls().len();
        let original_dns = harness.dns.calls().await.len();
        harness.send(Method::Options, allowed, RELAY, None).await;
        let forwarded = harness.forwarded(allowed, Method::Options, RELAY).await;
        harness.reply(&forwarded, StatusCode::Ok, None).await;
        harness.upstream_final(allowed, StatusCode::Ok).await;

        let retention = harness.proxy.retention_snapshot();
        harness.send(Method::Invite, denied, PROTECTED, None).await;
        harness.upstream_final(denied, StatusCode::Forbidden).await;
        no_datagram(&harness.target).await;
        let final_retention = harness.proxy.retention_snapshot();
        assert_eq!(
            final_retention.downstream_invite_indexes,
            retention.downstream_invite_indexes
        );
        assert_eq!(
            final_retention.downstream_slot_reservations,
            retention.downstream_slot_reservations
        );
        assert_eq!(&harness.dns.calls().await[original_dns..], [RELAY]);
        let forwarded_socket = harness.target.local_addr().unwrap().to_string();
        let lookups = harness.routes.calls();
        assert_eq!(
            lookups[original_lookups..],
            [RELAY, forwarded_socket.as_str(), PROTECTED].map(|target| Lookup {
                operation: ProxyRouteOperation::Forward,
                target: target.to_owned(),
                verified: Some(TENANT),
            }),
        );
    }

    let gate = Arc::new(ResolveGate::new(RELAY));
    gate.armed.store(false, Ordering::Relaxed);
    let mut harness = WireHarness::with_config(
        Some(FixtureAuthorizer(TENANT, AuthenticationMethod::SipDigest)),
        LOOPBACK.parse().unwrap(),
        Some(gate.clone()),
    )
    .await;
    let key_parts = [
        *uuid::Uuid::new_v4().as_bytes(),
        *uuid::Uuid::new_v4().as_bytes(),
    ];
    let fixture_key = key_parts.as_flattened().try_into().expect("32 key bytes");
    let (sink, receiver) = TelemetrySink::channel_with_clock(
        TelemetryConfig::new(16, SamplingRate::new(1, 1).unwrap())
            .unwrap()
            .with_key(1, fixture_key),
        UNIX_EPOCH + Duration::from_millis(START_MS),
        Instant::now,
    );
    let scope = sink.tenant_scope(1, TENANT).unwrap();
    harness.proxy.set_route_policy(Some(
        ProxyRoutePolicy::new(
            harness.engine.clone(),
            Arc::new(RelayOnly(harness.routes.clone())),
        )
        .with_telemetry(scope.clone()),
    ));
    let before = scope.stats();
    let pinned = harness.engine.begin_request();
    assert_eq!(pinned.revision(), Some(1));
    assert_eq!(pinned.mode(), Mode::Enforce);
    wire_controls(&harness, "outage-before-allow", "outage-before-deny").await;
    let after = scope.stats();
    assert_eq!(after.enqueued, 3);

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (fail_tx, fail_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel();
    let cohort = scope.cohort();
    let worker = std::thread::spawn(move || {
        let details: Vec<_> = receiver.try_iter().collect();
        assert!(details
            .iter()
            .all(|detail| { detail.revision == Some(1) && detail.mode == Some(Mode::Enforce) }));
        assert_eq!(
            details.last().unwrap().reason,
            Some(DecisionReason::MissingPermission)
        );
        let plan = DiscoveryPlan::new(START_MS, WIDTH_MS, 3, 1, &[cohort]).unwrap();
        let predicate = CandidatePredicate {
            schema_version: DISCOVERY_SCHEMA_VERSION,
            min_verified_attempts: 1,
            min_verified_failure_ppm: 500_000,
            min_new_transactions: 1,
            min_denied_destinations: 1,
        }
        .compile()
        .unwrap();
        let window = WindowInput {
            cohort,
            start_ms: START_MS,
            end_ms: START_MS + WIDTH_MS,
            before,
            after,
            details: &details,
        };
        let initial = plan.analyze(&[window], &predicate, 2).unwrap();
        let reference = initial.windows[0].analysis.as_ref().unwrap();
        assert_eq!(reference.coverage.observed, 3);
        assert_eq!(reference.authorization_attempts, 3);
        assert_eq!(reference.authorization_denies, 1);
        assert!(initial.candidate.is_none());
        ready_tx.send(()).unwrap();

        fail_rx.recv_timeout(DEADLINE).unwrap();
        // An offline reader selecting a stale trailing snapshot gets a true
        // counter regression from the analyzer. Its exporter then disconnects.
        let stale = WindowInput {
            before: after,
            after: before,
            ..window
        };
        let error = plan.analyze(&[stale], &predicate, 2).unwrap_err();
        drop(receiver);
        stopped_tx.send(error).unwrap();
    });
    timeout(DEADLINE, ready_rx).await.unwrap().unwrap();

    gate.armed.store(true, Ordering::Relaxed);
    send_lifecycle_call_request(&harness, Method::Invite, CALL_ID, RELAY).await;
    timeout(DEADLINE, gate.entered.wait()).await.unwrap();
    no_datagram(&harness.target).await;
    assert_eq!(scope.stats().enqueued, 4);
    fail_tx.send(()).unwrap();
    let failure = timeout(DEADLINE, stopped_rx).await.unwrap().unwrap();
    assert!(matches!(
        failure,
        DiscoveryError::InvalidWindow {
            error: WindowError::CounterRegression,
            ..
        }
    ));
    worker.join().unwrap();
    assert_eq!(harness.engine.begin_request().revision(), pinned.revision());
    assert_eq!(harness.engine.begin_request().mode(), pinned.mode());

    timeout(DEADLINE, gate.resume.wait()).await.unwrap();
    let invite = harness.forwarded(CALL_ID, Method::Invite, RELAY).await;
    assert_eq!(invite.body(), LIFECYCLE_SDP.as_bytes());
    let answer = SimpleResponseBuilder::response_from_request(&invite, StatusCode::Ok, None)
        .to("Fixture backend", RELAY, Some(LIFECYCLE_PEER_TAG))
        .contact(RELAY, None)
        .content_type("application/sdp")
        .body(LIFECYCLE_SDP)
        .build();
    harness
        .target
        .send_to(&Message::Response(answer).to_bytes(), harness.address)
        .await
        .unwrap();
    harness.upstream_final(CALL_ID, StatusCode::Ok).await;
    send_lifecycle_call_request(&harness, Method::Ack, CALL_ID, RELAY).await;
    harness.forwarded(CALL_ID, Method::Ack, RELAY).await;
    send_lifecycle_call_request(&harness, Method::Bye, CALL_ID, RELAY).await;
    let bye = harness.forwarded(CALL_ID, Method::Bye, RELAY).await;
    assert_eq!(bye.cseq().unwrap().sequence(), 2);
    harness.reply(&bye, StatusCode::Ok, None).await;
    harness.upstream_final(CALL_ID, StatusCode::Ok).await;

    let disconnected = scope.stats();
    wire_controls(&harness, "outage-after-allow", "outage-after-deny").await;
    let settled = scope.stats();
    for (outcome, expected) in [(TelemetryOutcome::Continue, 2), (TelemetryOutcome::Deny, 1)] {
        let before_count = after.count(TelemetryStage::Authorization, outcome)
            - before.count(TelemetryStage::Authorization, outcome);
        let after_count = settled.count(TelemetryStage::Authorization, outcome)
            - disconnected.count(TelemetryStage::Authorization, outcome);
        assert_eq!(before_count, expected);
        assert_eq!(after_count, expected);
    }
    assert_eq!(settled.enqueued, 4);
    assert_eq!(settled.dropped_full, 0);
    assert_eq!(
        settled.dropped_disconnected - disconnected.dropped_disconnected,
        3
    );
    assert_eq!(harness.engine.begin_request().revision(), pinned.revision());
    assert_eq!(harness.engine.begin_request().mode(), pinned.mode());
    assert_eq!(harness.engine.live_revisions(), 1);
    stop_lifecycle_proxy(&mut harness).await;
}
