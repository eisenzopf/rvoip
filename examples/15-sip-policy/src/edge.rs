//! Loopback Edge service built with the public RVoIP APIs.
//!
//! One UDP listener accepts published inbound requests anonymously. A separate
//! UDP listener verifies Digest credentials and binds them to a provisioned
//! trunk. Both listeners enforce exact destination permissions, even while
//! the shared scanner policy is in Observe. The service owns the routes,
//! credentials, listener roles and bounded telemetry sinks.

use rvoip_sip::{
    SipAuthService, SipDigestPolicyBindings, SipDigestPolicyStats, SipListenerAuthPolicy,
};
use rvoip_sip_core::Uri;
use rvoip_sip_dialog::transaction::transport::{TransportManager, TransportManagerConfig};
use rvoip_sip_dialog::transaction::TransactionManager;
use rvoip_sip_policy::telemetry::{
    SamplingRate, TelemetryConfig, TelemetryDetail, TelemetryReceiver, TelemetryScope,
    TelemetrySink, TelemetryStats,
};
use rvoip_sip_policy::{
    baseline, Mode, PolicyEngine, PolicyPack, ProvisionedTrunk, ReloadError, ResolvedRoute,
    RouteAccess, RouteFacts, RouteOperation, RoutePermission, Rule, RuleCondition, RuleScope,
    Stage, SCHEMA_VERSION,
};
use rvoip_sip_proxy::{
    ProxyConfig, ProxyRouteLookup, ProxyRouteOperation, ProxyRoutePolicy, ProxyRouteResolver,
    ProxyRouteTarget, ProxyRuntimeOptions, RouteDecision, StatefulProxy,
};
use rvoip_sip_transport::{transport::TransportType, IngressPolicy, IngressPolicyStats};
use std::error::Error;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::task::JoinHandle;

pub use crate::SCREENED_PRODUCT;

/// Provisioned address for anonymous inbound delivery.
pub const PUBLIC_URI: &str = "sip:published@edge.example.invalid";
/// Provisioned destination reachable by the configured trunk.
pub const PROTECTED_URI: &str = "sip:protected@edge.example.invalid";
/// Realm advertised by the trunk listener's native Digest service.
pub const DIGEST_REALM: &str = "edge.example.invalid";
/// Scanner revision installed when the example starts.
pub const INITIAL_SCANNER_REVISION: u64 = 1;
/// Independent exact-route authorization revision used by both listeners.
pub const ROUTE_REVISION: u64 = 1;
/// Numeric telemetry label for the published inbound listener.
pub const PUBLIC_LABEL: u16 = 1;
/// Numeric telemetry label for the Digest trunk listener.
pub const TRUNK_LABEL: u16 = 2;

const TENANT: &str = "edge-example-tenant";
const ISSUER: &str = "edge-example-provisioning";
const TRUNK: &str = "provisioned-trunk";
const PUBLIC_LISTENER_ID: &str = "edge-public";
const TRUNK_LISTENER_ID: &str = "edge-trunk";
const TRANSACTION_DISPATCH_WORKERS: usize = 2;
const TRANSACTION_DISPATCH_QUEUE: usize = 256;

type EdgeError = Box<dyn Error + Send + Sync>;

/// Service-owned loopback binding, backend and initial observation settings.
pub struct EdgeConfig {
    /// Anonymous inbound socket address. Use port zero to allocate a port.
    pub public_bind: SocketAddr,
    /// Native Digest trunk socket address. Use port zero to allocate a port.
    pub trunk_bind: SocketAddr,
    /// Exact loopback next hop for the published address.
    pub public_backend: SocketAddr,
    /// Exact loopback next hop for the protected destination.
    pub protected_backend: SocketAddr,
    /// Scanner revision initially installed on both listeners.
    pub scanner_revision: u64,
    /// Scanner mode initially installed on both listeners.
    pub scanner_mode: Mode,
    /// Bounded detail capacity per listener. Aggregate counters are separate.
    pub telemetry_capacity: usize,
    trunk_username: String,
    trunk_password: String,
}

impl EdgeConfig {
    /// Provision two external loopback next hops and one Digest trunk account.
    pub fn loopback(
        public_backend: SocketAddr,
        protected_backend: SocketAddr,
        trunk_username: impl Into<String>,
        trunk_password: impl Into<String>,
    ) -> Self {
        let ephemeral: SocketAddr = (Ipv4Addr::LOCALHOST, 0).into();
        Self {
            public_bind: ephemeral,
            trunk_bind: ephemeral,
            public_backend,
            protected_backend,
            scanner_revision: INITIAL_SCANNER_REVISION,
            scanner_mode: Mode::Observe,
            telemetry_capacity: 1024,
            trunk_username: trunk_username.into(),
            trunk_password: trunk_password.into(),
        }
    }

    fn validate(&self) -> io::Result<()> {
        let addresses = [
            self.public_bind,
            self.trunk_bind,
            self.public_backend,
            self.protected_backend,
        ];
        if addresses
            .into_iter()
            .any(|address| !address.ip().is_loopback())
        {
            return Err(invalid_config(
                "the Edge example uses only loopback sockets",
            ));
        }
        if self.public_backend.port() == 0 || self.protected_backend.port() == 0 {
            return Err(invalid_config(
                "provisioned backends require an exact nonzero port",
            ));
        }
        if self.trunk_password.is_empty() {
            return Err(invalid_config(
                "a provisioned trunk requires a Digest password",
            ));
        }
        Ok(())
    }
}

fn invalid_config(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Current per-node revisions and counters sampled from both listener lanes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeSnapshot {
    /// Active scanner revision shared by the two listeners.
    pub scanner_revision: Option<u64>,
    /// Active scanner mode shared by the two listeners.
    pub scanner_mode: Mode,
    /// Active provisioned-route policy revision shared by the two listeners.
    pub route_revision: Option<u64>,
    /// Mode of the independent route policy engine.
    pub route_mode: Mode,
    /// Public listener ingress screening counters, including queue-independent totals.
    pub public_ingress: IngressPolicyStats,
    /// Trunk listener ingress screening counters, including queue-independent totals.
    pub trunk_ingress: IngressPolicyStats,
    /// Native Digest binding outcomes on the trunk listener.
    pub digest: SipDigestPolicyStats,
    /// Exact telemetry contributions and detail delivery on the public listener.
    pub public_telemetry: TelemetryStats,
    /// Exact telemetry contributions and detail delivery on the trunk listener.
    pub trunk_telemetry: TelemetryStats,
}

/// One independently controlled Edge deployment with two live UDP listeners.
pub struct EdgeNode {
    public: Listener,
    trunk: Listener,
    scanner: Arc<PolicyEngine>,
    scanner_control: Mutex<()>,
    route_policy: Arc<PolicyEngine>,
    digest: SipDigestPolicyBindings,
}

impl EdgeNode {
    /// Start the public and authenticated trunk proxies on distinct sockets.
    pub async fn start(config: EdgeConfig) -> Result<Self, EdgeError> {
        config.validate()?;
        let scanner = Arc::new(PolicyEngine::compile(scanner_pack(
            config.scanner_revision,
            SCREENED_PRODUCT,
        ))?);
        scanner.set_mode(config.scanner_mode)?;
        let route_policy = Arc::new(baseline::route_permissions(ROUTE_REVISION)?);
        let trunk_principal = ProvisionedTrunk::new(ISSUER, TENANT, TRUNK)?;
        let digest = SipDigestPolicyBindings::new().with_account(
            DIGEST_REALM,
            &config.trunk_username,
            trunk_principal.clone(),
        )?;
        let routes = Arc::new(Routes {
            published: ProvisionedRoute {
                uri: PUBLIC_URI.parse()?,
                backend: config.public_backend,
                destination: "published",
                access: RouteAccess::Public,
                operation: RouteOperation::Inbound,
            },
            protected: ProvisionedRoute {
                uri: PROTECTED_URI.parse()?,
                backend: config.protected_backend,
                destination: "protected",
                access: RouteAccess::Protected,
                operation: RouteOperation::Relay,
            },
            trunk: trunk_principal,
        });
        let auth = SipListenerAuthPolicy::authenticated_for_tenant(
            TENANT,
            SipAuthService::digest(DIGEST_REALM)
                .with_digest_user(config.trunk_username, config.trunk_password),
        )?
        .with_digest_policy_bindings(digest.clone())?;
        let public = Listener::start(
            config.public_bind,
            (PUBLIC_LISTENER_ID, PUBLIC_LABEL),
            Arc::clone(&scanner),
            Arc::clone(&route_policy),
            Arc::clone(&routes),
            None,
            config.telemetry_capacity,
        )
        .await?;
        let trunk = match Listener::start(
            config.trunk_bind,
            (TRUNK_LISTENER_ID, TRUNK_LABEL),
            Arc::clone(&scanner),
            Arc::clone(&route_policy),
            routes,
            Some(auth),
            config.telemetry_capacity,
        )
        .await
        {
            Ok(trunk) => trunk,
            Err(error) => {
                public.stop().await;
                return Err(error);
            }
        };
        Ok(Self {
            public,
            trunk,
            scanner,
            scanner_control: Mutex::new(()),
            route_policy,
            digest,
        })
    }

    /// Bound address for published inbound calls.
    pub fn public_addr(&self) -> SocketAddr {
        self.public.address
    }

    /// Bound address for the native Digest trunk listener.
    pub fn trunk_addr(&self) -> SocketAddr {
        self.trunk.address
    }

    /// Snapshot revisions and exact counters after the caller settles producers.
    pub fn snapshot(&self) -> EdgeSnapshot {
        let scanner = self.scanner.begin_request();
        let route = self.route_policy.begin_request();
        EdgeSnapshot {
            scanner_revision: scanner.revision(),
            scanner_mode: scanner.mode(),
            route_revision: route.revision(),
            route_mode: route.mode(),
            public_ingress: self.public.ingress.stats(),
            trunk_ingress: self.trunk.ingress.stats(),
            digest: self.digest.stats(),
            public_telemetry: self.public.telemetry.stats(),
            trunk_telemetry: self.trunk.telemetry.stats(),
        }
    }

    /// Read the redacted event details available from both listener queues.
    pub fn drain_details(&self) -> Vec<TelemetryDetail> {
        let mut details = Vec::new();
        for listener in [&self.public, &self.trunk] {
            let receiver = listener
                .receiver
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            details.extend(receiver.try_iter().take(listener.telemetry_capacity));
        }
        details
    }

    /// Publish a new exact scanner product on both listeners in the current mode.
    pub fn reload_scanner(&self, revision: u64, product: &str) -> Result<(), ReloadError> {
        let _control = self
            .scanner_control
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mode = self.scanner.begin_request().mode();
        self.scanner.reload(scanner_pack(revision, product), mode)
    }

    /// Restore the scanner's previous revision on this node.
    pub fn rollback_scanner(&self) -> Result<(), ReloadError> {
        let _control = self
            .scanner_control
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.scanner.rollback()
    }

    /// Set the scanner disposition on this node's two listeners.
    pub fn set_scanner_mode(&self, mode: Mode) -> Result<(), ReloadError> {
        let _control = self
            .scanner_control
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.scanner.set_mode(mode)
    }

    /// Shut down both transaction managers and await their proxy tasks.
    pub async fn stop(self) {
        tokio::join!(self.public.stop(), self.trunk.stop());
    }
}

fn scanner_pack(revision: u64, product: &str) -> PolicyPack {
    let rules = [
        (PUBLIC_LISTENER_ID, "edge-public-scanner"),
        (TRUNK_LISTENER_ID, "edge-trunk-scanner"),
    ]
    .into_iter()
    .map(|(listener, id)| {
        Rule::new(
            id,
            Stage::Ingress,
            RuleCondition::UserAgentProduct {
                product: product.to_owned(),
                version: None,
            },
        )
        .with_scope(RuleScope::Listener {
            listener_id: listener.into(),
        })
        .with_initial_request_scope()
    })
    .collect();
    PolicyPack::new(SCHEMA_VERSION, revision, rules)
}

struct ProvisionedRoute {
    uri: Uri,
    backend: SocketAddr,
    destination: &'static str,
    access: RouteAccess,
    operation: RouteOperation,
}

struct Routes {
    published: ProvisionedRoute,
    protected: ProvisionedRoute,
    trunk: ProvisionedTrunk,
}

impl Routes {
    fn select(&self, uri: &Uri) -> Option<&ProvisionedRoute> {
        [&self.published, &self.protected]
            .into_iter()
            .find(|route| route.uri == *uri)
    }
}

impl ProxyRouteResolver for Routes {
    fn resolve<'a>(&'a self, lookup: ProxyRouteLookup<'a>) -> RouteFacts<'a> {
        let (ProxyRouteOperation::Forward, ProxyRouteTarget::Socket(socket)) =
            (lookup.operation, lookup.target)
        else {
            return RouteFacts::new(None, None);
        };
        let Some(route) = self.select(lookup.request.uri()).filter(|route| {
            socket.destination == route.backend && socket.transport_type == Some(TransportType::Udp)
        }) else {
            return RouteFacts::new(None, None);
        };
        let resolved = ResolvedRoute::new(TENANT, route.destination, route.operation, route.access);
        let grant = lookup
            .principal
            .filter(|principal| {
                route.access == RouteAccess::Protected
                    && *principal == self.trunk.verified_principal()
            })
            .map(|principal| RoutePermission::new(principal, resolved));
        RouteFacts::new(Some(resolved), grant)
    }
}

struct Listener {
    address: SocketAddr,
    transactions: Arc<TransactionManager>,
    proxy_task: JoinHandle<()>,
    ingress: IngressPolicy,
    telemetry: TelemetryScope,
    receiver: Mutex<TelemetryReceiver>,
    telemetry_capacity: usize,
}

impl Listener {
    async fn start(
        bind: SocketAddr,
        listener: (&'static str, u16),
        scanner: Arc<PolicyEngine>,
        route_policy: Arc<PolicyEngine>,
        routes: Arc<Routes>,
        auth: Option<SipListenerAuthPolicy>,
        telemetry_capacity: usize,
    ) -> Result<Self, EdgeError> {
        let (sink, receiver) = TelemetrySink::channel(TelemetryConfig::new(
            telemetry_capacity,
            SamplingRate::new(1, 1)?,
        )?);
        let (listener_id, telemetry_label) = listener;
        let telemetry = sink.scope(telemetry_label)?;
        let ingress = IngressPolicy::new(scanner, listener_id).with_telemetry(telemetry.clone());
        let authorizer = if let Some(auth) = auth {
            let auth = auth.with_telemetry(telemetry.clone())?;
            auth.validate()?;
            Some(Arc::new(auth)
                as Arc<
                    dyn rvoip_sip_dialog::transaction::SipRequestIngressAuthorizer,
                >)
        } else {
            None
        };
        let (transport, events) = TransportManager::new(TransportManagerConfig {
            enable_udp: true,
            enable_tcp: false,
            enable_ws: false,
            enable_tls: false,
            bind_addresses: vec![bind],
            ..Default::default()
        })
        .await?;
        let mut transport =
            transport.with_ingress_policy(TransportType::Udp, bind, ingress.clone());
        transport.initialize().await?;
        let address = transport
            .default_transport()
            .await
            .ok_or_else(|| invalid_config("missing bound Edge UDP listener"))?
            .local_addr()?;
        let (transactions, events) = TransactionManager::with_transport_manager_and_index_capacity_and_dispatch_and_authorizer(
            transport,
            events,
            None,
            None,
            Some(TRANSACTION_DISPATCH_WORKERS),
            Some(TRANSACTION_DISPATCH_QUEUE),
            authorizer,
        ).await?;
        let transactions = Arc::new(transactions);
        let routing = Arc::clone(&routes);
        let proxy = StatefulProxy::with_options(
            Arc::clone(&transactions),
            Arc::new(move |request| {
                routing
                    .select(request.uri())
                    .map(|route| RouteDecision::to(route.backend))
            }),
            ProxyConfig::default(),
            ProxyRuntimeOptions::default().with_route_policy(
                ProxyRoutePolicy::new(route_policy, routes).with_telemetry(telemetry.clone()),
            ),
        );
        Ok(Self {
            address,
            transactions,
            proxy_task: proxy.run(events),
            ingress,
            telemetry,
            receiver: Mutex::new(receiver),
            telemetry_capacity,
        })
    }

    async fn stop(self) {
        self.transactions.shutdown().await;
        self.proxy_task.abort();
        let _ = self.proxy_task.await;
    }
}
