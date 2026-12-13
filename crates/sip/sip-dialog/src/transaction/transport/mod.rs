use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, mpsc::error::TrySendError, Mutex};
use tracing::{debug, error, info, trace, warn};

use rvoip_sip_core::Message;
use rvoip_sip_transport::diagnostics as udp_diagnostics;
use rvoip_sip_transport::transport::TransportType;
use rvoip_sip_transport::{
    TcpTransport, Transport, TransportEvent, UdpParseConfig, UdpParseDispatch, UdpSocketOptions,
    UdpTransport, WebSocketTransport,
};

use crate::transaction::error::{Error, Result};

pub mod multiplexed;
pub mod trace;
pub use multiplexed::MultiplexedTransport;
pub use rvoip_sip_transport::transport::tls::TlsRole;
#[cfg(feature = "sip-policy")]
pub use rvoip_sip_transport::IngressPolicy;
pub(crate) use trace::SipTraceRuntime;
pub use trace::TraceRedactorFn;

const DEFAULT_TRANSPORT_EVENT_DISPATCH_WORKERS: usize = 1;
pub const MAX_TRANSPORT_EVENT_DISPATCH_WORKERS: usize = 64;

/// Configuration options for the TransportManager
#[derive(Debug, Clone)]
pub struct TransportManagerConfig {
    /// Whether to enable UDP transport
    pub enable_udp: bool,
    /// Whether to enable TCP transport
    pub enable_tcp: bool,
    /// Whether to enable WebSocket transport
    pub enable_ws: bool,
    /// Whether to enable TLS (for TCP and WebSocket)
    pub enable_tls: bool,
    /// TLS socket role for SIP TLS. Client-only mode dials TLS peers
    /// without binding a TLS listener or requiring a local cert/key.
    pub tls_role: TlsRole,
    /// Local addresses to bind to (if empty, will bind to all interfaces)
    pub bind_addresses: Vec<SocketAddr>,
    /// Explicit local addresses for SIP TLS listeners. When empty,
    /// listener-capable TLS roles retain the legacy behavior of deriving
    /// TLS ports from `bind_addresses` by adding 1.
    pub tls_bind_addresses: Vec<SocketAddr>,
    /// Default event channel capacity
    pub default_channel_capacity: usize,
    /// Optional UDP socket receive buffer size (`SO_RCVBUF`) in bytes.
    pub udp_recv_buffer_size: Option<usize>,
    /// Optional UDP socket send buffer size (`SO_SNDBUF`) in bytes.
    pub udp_send_buffer_size: Option<usize>,
    /// Optional UDP parse worker count.
    pub udp_parse_workers: Option<usize>,
    /// Optional per-worker UDP parse queue capacity.
    pub udp_parse_queue_capacity: Option<usize>,
    /// Optional UDP parse worker dispatch strategy.
    pub udp_parse_dispatch: Option<UdpParseDispatch>,
    /// Optional transport-manager event forwarding worker count.
    ///
    /// Values above `1` enable keyed sharding between each concrete transport
    /// event stream and the transaction manager ingress channel.
    pub transport_event_dispatch_workers: Option<usize>,
    /// Optional transport-manager event forwarding queue capacity.
    ///
    /// `None` uses [`TransportManagerConfig::default_channel_capacity`].
    /// When dispatch workers are enabled, this capacity is divided across
    /// workers.
    pub transport_event_dispatch_queue_capacity: Option<usize>,
    /// TLS certificate path
    pub tls_cert_path: Option<String>,
    /// TLS key path
    pub tls_key_path: Option<String>,
    /// Optional path to a PEM-encoded CA bundle to *add to* the system
    /// trust store on the client side. Useful for enterprise PKI /
    /// private carriers.
    pub tls_extra_ca_path: Option<String>,
    /// Optional client certificate for mutual TLS.
    pub tls_client_cert_path: Option<String>,
    /// Optional client private key for mutual TLS.
    pub tls_client_key_path: Option<String>,
    /// Inbound TLS client-certificate verification policy. This is separate
    /// from `tls_client_cert_path`, which is the certificate presented by
    /// this endpoint when it acts as an outbound TLS client.
    pub tls_server_client_auth: rvoip_sip_transport::transport::tls::TlsServerClientAuthConfig,
    /// **Dev only.** When `true`, server certificates are accepted
    /// without identity verification. The TLS handshake still runs
    /// end-to-end (encrypted), but a malicious peer can MITM. Required
    /// for self-signed test certs; **must not** be enabled in
    /// production builds.
    pub tls_insecure_skip_verify: bool,
    /// Receive backpressure, `TCP_NODELAY` and the optional ingress admission
    /// hook for every TLS transport this manager creates. Defaults to
    /// [`TlsFlowConfig::default`](rvoip_sip_transport::TlsFlowConfig): pause
    /// reads while the transaction layer catches up, `TCP_NODELAY` on, no
    /// hook.
    pub tls_flow: rvoip_sip_transport::TlsFlowConfig,
    /// Outbound behaviour of every TCP transport this manager creates.
    /// Defaults to [`TcpFlowConfig::default`](rvoip_sip_transport::TcpFlowConfig):
    /// the kernel picks the source address of dialed connections.
    pub tcp_flow: rvoip_sip_transport::TcpFlowConfig,
    /// Initial configuration of the new-call admission gate shared with the
    /// transaction manager built from this transport manager. Default:
    /// [`AdmissionMode::Off`](crate::transaction::AdmissionMode::Off).
    ///
    /// When the mode is not `Off` and [`Self::tls_flow`] carries no ingress
    /// hook of its own, every TLS transport applies the gate on its reader
    /// (see [`NewCallAdmission::tls_ingress_hook`]). Other transports apply
    /// it on the transaction dispatch path.
    ///
    /// [`NewCallAdmission::tls_ingress_hook`]: crate::transaction::NewCallAdmission::tls_ingress_hook
    pub new_call_admission: crate::transaction::overload::NewCallAdmissionConfig,
}

impl Default for TransportManagerConfig {
    fn default() -> Self {
        Self {
            enable_udp: true,
            enable_tcp: true,
            enable_ws: true,
            enable_tls: false,
            tls_role: TlsRole::ClientAndServer,
            bind_addresses: vec![],
            tls_bind_addresses: vec![],
            // NEXT_STEPS B.2 — single combined inbound-event channel
            // for ALL transports. At ≥100 CPS of INVITE+ACK+BYE we
            // see >300 msg/s aggregate; a 100-slot buffer back-pressures
            // the UDP recv task within seconds and stalls the whole
            // stack. Widen so the consumer (transaction manager) has
            // breathing room across momentary cleanup-path latency
            // bursts. The actual flow-control is at the per-transaction
            // level downstream; this just keeps the funnel from being
            // the bottleneck.
            default_channel_capacity: 10_000,
            udp_recv_buffer_size: None,
            udp_send_buffer_size: None,
            udp_parse_workers: None,
            udp_parse_queue_capacity: None,
            udp_parse_dispatch: None,
            transport_event_dispatch_workers: None,
            transport_event_dispatch_queue_capacity: None,
            tls_cert_path: None,
            tls_key_path: None,
            tls_extra_ca_path: None,
            tls_client_cert_path: None,
            tls_client_key_path: None,
            tls_server_client_auth:
                rvoip_sip_transport::transport::tls::TlsServerClientAuthConfig::default(),
            tls_insecure_skip_verify: false,
            tls_flow: rvoip_sip_transport::TlsFlowConfig::default(),
            tcp_flow: rvoip_sip_transport::TcpFlowConfig::default(),
            new_call_admission: crate::transaction::overload::NewCallAdmissionConfig::default(),
        }
    }
}

fn transport_event_dispatch_worker_count(workers: Option<usize>) -> usize {
    workers
        .unwrap_or(DEFAULT_TRANSPORT_EVENT_DISPATCH_WORKERS)
        .clamp(1, MAX_TRANSPORT_EVENT_DISPATCH_WORKERS)
}

fn transport_event_dispatch_queue_capacity(
    capacity: Option<usize>,
    default_capacity: usize,
) -> usize {
    capacity.unwrap_or(default_capacity).max(1)
}

fn transport_event_class(event: &TransportEvent) -> &'static str {
    match event {
        TransportEvent::MessageReceived { .. } => "message_received",
        TransportEvent::MalformedRequest { .. } => "malformed_request",
        TransportEvent::Error { .. } => "error",
        TransportEvent::Closed => "closed",
        TransportEvent::KeepAlivePongReceived { .. } => "keepalive_pong_received",
        TransportEvent::ConnectionClosed { .. } => "connection_closed",
        TransportEvent::ShutdownRequested => "shutdown_requested",
        TransportEvent::ShutdownReady => "shutdown_ready",
        TransportEvent::ShutdownNow => "shutdown_now",
        TransportEvent::ShutdownComplete => "shutdown_complete",
    }
}

fn transport_event_route_hash(event: &TransportEvent) -> Option<u64> {
    let TransportEvent::MessageReceived { message, .. } = event else {
        return None;
    };

    let mut hasher = DefaultHasher::new();
    match message {
        Message::Request(request) => {
            let call_id = request.call_id()?;
            call_id.value().hash(&mut hasher);
            if let Some(from_tag) = request.from_tag() {
                from_tag.hash(&mut hasher);
            }
        }
        Message::Response(response) => {
            let call_id = response.call_id()?;
            call_id.value().hash(&mut hasher);
            if let Some(from_tag) = response.from().and_then(|from| from.tag()) {
                from_tag.hash(&mut hasher);
            }
            if let Some(cseq) = response.cseq() {
                cseq.method().hash(&mut hasher);
            }
        }
    }
    Some(hasher.finish())
}

fn transport_event_dispatch_worker_index(
    event: &TransportEvent,
    worker_count: usize,
    fallback_worker: &AtomicUsize,
) -> usize {
    if worker_count <= 1 {
        return 0;
    }

    if let Some(hash) = transport_event_route_hash(event) {
        return (hash as usize) % worker_count;
    }

    fallback_worker.fetch_add(1, Ordering::Relaxed) % worker_count
}

fn start_transport_event_dispatch_workers(
    event_tx: mpsc::Sender<TransportEvent>,
    worker_count: usize,
    queue_capacity: usize,
) -> Arc<Vec<mpsc::Sender<TransportEvent>>> {
    let worker_count = worker_count.clamp(1, MAX_TRANSPORT_EVENT_DISPATCH_WORKERS);
    let per_worker_capacity = (queue_capacity / worker_count).max(1);
    let mut senders = Vec::with_capacity(worker_count);

    for worker_id in 0..worker_count {
        let (tx, mut rx) = mpsc::channel::<TransportEvent>(per_worker_capacity);
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if !forward_transport_event(&event_tx, event).await {
                    break;
                }
            }
            debug!(worker_id, "Transport event dispatch worker terminated");
        });
        senders.push(tx);
    }

    info!(
        workers = worker_count,
        per_worker_capacity, "Transport event dispatch workers enabled"
    );

    Arc::new(senders)
}

async fn forward_transport_event(
    event_tx: &mpsc::Sender<TransportEvent>,
    event: TransportEvent,
) -> bool {
    match event_tx.try_send(event) {
        Ok(()) => true,
        Err(TrySendError::Full(event)) => {
            let started = Instant::now();
            if let Err(e) = event_tx.send(event).await {
                error!(error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to forward transport event");
                false
            } else {
                udp_diagnostics::record_manager_channel_backpressure(started.elapsed());
                true
            }
        }
        Err(TrySendError::Closed(_)) => {
            error!("Failed to forward transport event: receiver closed");
            false
        }
    }
}

async fn forward_control_event(
    event_tx: &mpsc::Sender<TransportEvent>,
    event: TransportEvent,
) -> bool {
    match event_tx.try_send(event) {
        Ok(()) => true,
        Err(TrySendError::Full(event)) => matches!(
            tokio::time::timeout(Duration::from_millis(100), event_tx.send(event)).await,
            Ok(Ok(()))
        ),
        Err(TrySendError::Closed(_)) => false,
    }
}

/// Forward a best-effort transport diagnostic without consuming lifecycle
/// capacity or applying message backpressure. Errors describe already-dropped
/// input; losing one under pressure must not terminate an otherwise healthy
/// transport bridge.
fn forward_diagnostic_event(
    event_tx: &mpsc::Sender<TransportEvent>,
    event: TransportEvent,
) -> bool {
    match event_tx.try_send(event) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            trace!("Dropping transport diagnostic under event backpressure");
            true
        }
        Err(TrySendError::Closed(_)) => false,
    }
}

async fn dispatch_transport_event(
    event: TransportEvent,
    dispatch_senders: &Arc<Vec<mpsc::Sender<TransportEvent>>>,
    fallback_worker: &AtomicUsize,
) {
    let worker_index =
        transport_event_dispatch_worker_index(&event, dispatch_senders.len(), fallback_worker);

    match dispatch_senders[worker_index].try_send(event) {
        Ok(()) => {}
        Err(TrySendError::Full(event)) => {
            warn!(
                worker_index,
                "Transport event dispatch worker queue full; applying backpressure"
            );
            if dispatch_senders[worker_index].send(event).await.is_err() {
                warn!(
                    worker_index,
                    "Transport event dispatch worker channel closed"
                );
            }
        }
        Err(TrySendError::Closed(_)) => {
            warn!(
                worker_index,
                "Transport event dispatch worker channel closed"
            );
        }
    }
}

/// Key of the policy for a listener: the exact address, else an
/// unspecified address of the same family on the same port.
#[cfg(feature = "sip-policy")]
fn ingress_policy_key<V>(
    policies: &HashMap<(TransportType, SocketAddr), V>,
    transport: TransportType,
    bind_addr: SocketAddr,
) -> Option<(TransportType, SocketAddr)> {
    let exact = (transport, bind_addr);
    if policies.contains_key(&exact) {
        return Some(exact);
    }
    if bind_addr.ip().is_unspecified() {
        return None;
    }
    let unspecified: std::net::IpAddr = match bind_addr {
        SocketAddr::V4(_) => std::net::Ipv4Addr::UNSPECIFIED.into(),
        SocketAddr::V6(_) => std::net::Ipv6Addr::UNSPECIFIED.into(),
    };
    let wildcard = (transport, SocketAddr::new(unspecified, bind_addr.port()));
    policies.contains_key(&wildcard).then_some(wildcard)
}

/// Manages multiple transport types for SIP messages
#[derive(Clone)]
pub struct TransportManager {
    /// Configuration
    config: TransportManagerConfig,
    /// Collection of active transports by type and address
    transports: Arc<Mutex<HashMap<String, Arc<dyn Transport>>>>,
    /// Default transport
    default_transport: Option<Arc<dyn Transport>>,
    /// Default UDP transport (required for SIP)
    udp_transport: Option<Arc<dyn Transport>>,
    /// Combined event channel
    event_tx: mpsc::Sender<TransportEvent>,
    /// Separately reserved lifecycle/control lane.
    control_event_tx: mpsc::Sender<TransportEvent>,
    control_event_rx: Arc<Mutex<Option<mpsc::Receiver<TransportEvent>>>>,
    /// Flag indicating whether the manager is running
    running: Arc<Mutex<bool>>,
    /// Optional SIP trace publisher shared with the transaction manager.
    sip_trace: Option<Arc<SipTraceRuntime>>,
    /// New-call admission gate shared with the transaction manager.
    new_call_admission: Arc<crate::transaction::overload::NewCallAdmission>,
    #[cfg(feature = "sip-policy")]
    ingress_policies: HashMap<(TransportType, SocketAddr), IngressPolicy>,
    /// Policy keys that some bound listener has picked up.
    #[cfg(feature = "sip-policy")]
    applied_ingress_policies:
        Arc<std::sync::Mutex<std::collections::HashSet<(TransportType, SocketAddr)>>>,
}

impl TransportManager {
    /// Creates a new TransportManager with the given configuration
    pub async fn new(
        config: TransportManagerConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        let (event_tx, event_rx) = mpsc::channel(config.default_channel_capacity);
        let control_capacity = (config.default_channel_capacity / 8).clamp(16, 256);
        let (control_event_tx, control_event_rx) = mpsc::channel(control_capacity);

        let transports = Arc::new(Mutex::new(HashMap::new()));
        let new_call_admission = Arc::new(crate::transaction::overload::NewCallAdmission::new(
            config.new_call_admission,
        ));
        let manager = Self {
            config,
            transports,
            default_transport: None,
            udp_transport: None,
            event_tx,
            control_event_tx,
            control_event_rx: Arc::new(Mutex::new(Some(control_event_rx))),
            running: Arc::new(Mutex::new(false)),
            sip_trace: None,
            new_call_admission,
            #[cfg(feature = "sip-policy")]
            ingress_policies: HashMap::new(),
            #[cfg(feature = "sip-policy")]
            applied_ingress_policies: Arc::default(),
        };

        Ok((manager, event_rx))
    }

    /// Configure early screening for a transport before its listener is bound.
    ///
    /// Use the address passed to the corresponding add method or derived by
    /// initialization. A port of zero matches a request for an ephemeral port.
    /// A policy keyed by an unspecified address (`0.0.0.0` or `[::]`) also
    /// applies to a listener on a concrete address of the same family, port
    /// and transport when no exact policy exists for it. A policy that no
    /// listener picks up during [`initialize`](Self::initialize) is reported
    /// with a warning.
    #[cfg(feature = "sip-policy")]
    pub fn with_ingress_policy(
        mut self,
        transport: TransportType,
        bind_addr: SocketAddr,
        policy: IngressPolicy,
    ) -> Self {
        self.ingress_policies.insert((transport, bind_addr), policy);
        self
    }

    /// Find the ingress policy for a listener about to bind, preferring an
    /// exact address over a same-port unspecified-address policy.
    #[cfg(feature = "sip-policy")]
    fn ingress_policy_for(
        &self,
        transport: TransportType,
        bind_addr: SocketAddr,
    ) -> Option<IngressPolicy> {
        let key = ingress_policy_key(&self.ingress_policies, transport, bind_addr)?;
        if key.1 != bind_addr {
            debug!(
                ?transport,
                listener = %bind_addr,
                policy = %key.1,
                "Applying unspecified-address ingress policy to listener"
            );
        }
        self.applied_ingress_policies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key);
        self.ingress_policies.get(&key).cloned()
    }

    #[cfg(feature = "sip-policy")]
    fn warn_unmatched_ingress_policies(&self) {
        let applied = self
            .applied_ingress_policies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (transport, address) in self.ingress_policies.keys() {
            if !applied.contains(&(*transport, *address)) {
                warn!(
                    ?transport,
                    policy_address = %address,
                    "Ingress policy matches no listener bound during initialization; \
                     it applies only to a listener added later on a matching address"
                );
            }
        }
    }

    /// The new-call admission gate shared with the transaction manager built
    /// from this transport manager.
    pub fn new_call_admission(&self) -> Arc<crate::transaction::overload::NewCallAdmission> {
        Arc::clone(&self.new_call_admission)
    }

    /// TLS flow configuration for a new TLS transport: the configured flow,
    /// plus the admission gate's ingress hook when admission is enabled and
    /// the application did not supply a hook of its own.
    fn tls_flow_config(&self) -> rvoip_sip_transport::TlsFlowConfig {
        let flow = self.config.tls_flow.clone();
        if flow.ingress_admission.is_none() && self.config.new_call_admission.is_enabled() {
            flow.with_ingress_admission(self.new_call_admission.tls_ingress_hook())
        } else {
            flow
        }
    }

    /// Take the single consumer for the reserved lifecycle/control lane.
    pub async fn take_control_event_receiver(&self) -> Option<mpsc::Receiver<TransportEvent>> {
        self.control_event_rx.lock().await.take()
    }

    /// Creates a new TransportManager with default configuration
    pub async fn with_defaults() -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::new(TransportManagerConfig::default()).await
    }

    /// Initializes the transport manager with configured transport types
    pub async fn initialize(&mut self) -> Result<()> {
        let mut initialized = false;
        let mut initialization_errors = Vec::new();

        // Initialize UDP transport if enabled
        if self.config.enable_udp {
            let addresses = if self.config.bind_addresses.is_empty() {
                vec!["0.0.0.0:5060".parse().unwrap()]
            } else {
                self.config.bind_addresses.clone()
            };

            for addr in addresses {
                match self.add_udp_transport(addr).await {
                    Ok(transport) => {
                        // If this is the first transport, set it as default
                        if self.default_transport.is_none() {
                            self.default_transport = Some(transport.clone());
                        }
                        // Set as UDP transport
                        self.udp_transport = Some(transport);
                        initialized = true;
                    }
                    Err(e) => {
                        error!(%addr, error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to initialize UDP transport");
                        initialization_errors
                            .push(format!("UDP transport on {} failed: {}", addr, e));
                    }
                }
            }
        }

        // Initialize TCP transport if enabled
        if self.config.enable_tcp {
            let addresses = if self.config.bind_addresses.is_empty() {
                vec!["0.0.0.0:5060".parse().unwrap()]
            } else {
                self.config.bind_addresses.clone()
            };

            for addr in addresses {
                match self.add_tcp_transport(addr, false).await {
                    Ok(_) => {
                        initialized = true;
                    }
                    Err(e) => {
                        error!(%addr, error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to initialize TCP transport");
                        initialization_errors
                            .push(format!("TCP transport on {} failed: {}", addr, e));
                    }
                }
            }
        }

        // Add TLS transport if enabled. TLS is TCP-over-TLS, but it is
        // configured independently from the plain TCP listener. Listener
        // roles may supply explicit TLS bind addresses; otherwise retain
        // the legacy `bind_addr.port() + 1` behavior for compatibility.
        if self.config.enable_tls {
            if self.config.tls_role != TlsRole::ClientOnly
                && (self.config.tls_cert_path.is_none() || self.config.tls_key_path.is_none())
            {
                warn!("TLS is enabled but certificate or key path is missing");
            } else {
                let base_addresses = if self.config.bind_addresses.is_empty() {
                    vec!["0.0.0.0:5061".parse().unwrap()]
                } else {
                    self.config.bind_addresses.clone()
                };
                let addresses = if self.config.tls_role == TlsRole::ClientOnly {
                    if self.config.tls_bind_addresses.is_empty() {
                        base_addresses
                    } else {
                        self.config.tls_bind_addresses.clone()
                    }
                } else if !self.config.tls_bind_addresses.is_empty() {
                    self.config.tls_bind_addresses.clone()
                } else if self.config.bind_addresses.is_empty() {
                    base_addresses
                } else {
                    self.config
                        .bind_addresses
                        .iter()
                        .map(|addr| {
                            let mut tls_addr = *addr;
                            if tls_addr.port() != 0 {
                                tls_addr.set_port(tls_addr.port().saturating_add(1));
                            }
                            tls_addr
                        })
                        .collect::<Vec<_>>()
                };

                for addr in addresses {
                    match self.add_tcp_transport(addr, true).await {
                        Ok(_) => {
                            initialized = true;
                        }
                        Err(e) => {
                            error!(%addr, error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to initialize TLS transport");
                            initialization_errors
                                .push(format!("TLS transport on {} failed: {}", addr, e));
                        }
                    }
                }
            }
        }

        // Initialize WebSocket transport if enabled
        if self.config.enable_ws {
            let addresses = if self.config.bind_addresses.is_empty() {
                vec!["0.0.0.0:8080".parse().unwrap()]
            } else {
                self.config.bind_addresses.clone()
            };

            for addr in addresses {
                match self.add_websocket_transport(addr, false).await {
                    Ok(_) => {
                        initialized = true;
                    }
                    Err(e) => {
                        error!(%addr, error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to initialize WebSocket transport");
                        initialization_errors
                            .push(format!("WebSocket transport on {} failed: {}", addr, e));
                    }
                }
            }

            // Add WSS transport if enabled
            if self.config.enable_tls {
                if self.config.tls_cert_path.is_none() || self.config.tls_key_path.is_none() {
                    warn!("TLS is enabled but certificate or key path is missing");
                } else {
                    let addresses = if self.config.bind_addresses.is_empty() {
                        vec!["0.0.0.0:8443".parse().unwrap()]
                    } else {
                        self.config.bind_addresses.clone()
                    };

                    for addr in addresses {
                        match self.add_websocket_transport(addr, true).await {
                            Ok(_) => {
                                initialized = true;
                            }
                            Err(e) => {
                                error!(%addr, error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to initialize WSS transport");
                                initialization_errors
                                    .push(format!("WSS transport on {} failed: {}", addr, e));
                            }
                        }
                    }
                }
            }
        }

        // Return error if no transports were initialized
        if !initialized {
            let detail = if initialization_errors.is_empty() {
                "no transport initialization attempts were made".to_string()
            } else {
                initialization_errors.join("; ")
            };
            return Err(Error::Transport(format!(
                "Failed to initialize any transport: {}",
                detail
            )));
        }

        #[cfg(feature = "sip-policy")]
        self.warn_unmatched_ingress_policies();

        // Start event processing
        self.start_event_processing();

        Ok(())
    }

    /// Enable transport-boundary SIP tracing for this manager.
    ///
    /// The public lower-level path is safe without an application redactor:
    /// request targets, non-allowlisted and folded header values, and body bytes
    /// are replaced by fixed markers while `redact_sensitive_headers` remains
    /// enabled. Verbatim diagnostics require an explicit
    /// [`SipTraceConfig::verbatim_for_development`](rvoip_infra_common::events::cross_crate::SipTraceConfig::verbatim_for_development)
    /// override.
    pub fn enable_sip_trace(
        &mut self,
        owner_id: String,
        config: rvoip_infra_common::events::cross_crate::SipTraceConfig,
        coordinator: Arc<rvoip_infra_common::events::coordinator::GlobalEventCoordinator>,
    ) {
        self.sip_trace = SipTraceRuntime::new(owner_id, config, coordinator);
    }

    /// Enable transport-boundary SIP tracing with an application-supplied
    /// trace redactor (see SIP_API_DESIGN_2.md §12.4). The redactor
    /// transforms the rendered SIP message text before the static
    /// `format_sip_trace_message` pipeline runs; the wire form is
    /// untouched.
    pub fn enable_sip_trace_with_redactor(
        &mut self,
        owner_id: String,
        config: rvoip_infra_common::events::cross_crate::SipTraceConfig,
        coordinator: Arc<rvoip_infra_common::events::coordinator::GlobalEventCoordinator>,
        redactor: Option<TraceRedactorFn>,
    ) {
        self.sip_trace =
            SipTraceRuntime::new_with_redactor(owner_id, config, coordinator, redactor);
    }

    /// Return the configured SIP trace runtime, if any.
    pub(crate) fn sip_trace_runtime(&self) -> Option<Arc<SipTraceRuntime>> {
        self.sip_trace.clone()
    }

    /// Adds a UDP transport to the manager
    pub async fn add_udp_transport(&self, bind_addr: SocketAddr) -> Result<Arc<dyn Transport>> {
        let socket_options = UdpSocketOptions::new(
            self.config.udp_recv_buffer_size,
            self.config.udp_send_buffer_size,
        );
        let parse_config = UdpParseConfig::from_optional_with_dispatch(
            self.config.udp_parse_workers,
            self.config.udp_parse_queue_capacity,
            self.config.udp_parse_dispatch,
            self.config.default_channel_capacity,
        );
        #[cfg(feature = "sip-policy")]
        let result = UdpTransport::bind_with_ingress_policy(
            bind_addr,
            Some(self.config.default_channel_capacity),
            rvoip_sip_transport::transport::udp::UDP_SAFE_MAX_BYTES,
            socket_options,
            parse_config,
            rvoip_sip_transport::transport::udp::MAX_UDP_DATAGRAM_BYTES,
            self.ingress_policy_for(TransportType::Udp, bind_addr),
        )
        .await;
        #[cfg(not(feature = "sip-policy"))]
        let result = UdpTransport::bind_with_mtu_socket_options_and_parse_config(
            bind_addr,
            Some(self.config.default_channel_capacity),
            rvoip_sip_transport::transport::udp::UDP_SAFE_MAX_BYTES,
            socket_options,
            parse_config,
        )
        .await;
        let (transport, rx) = result.map_err(|e| {
            Error::Transport(format!(
                "Failed to bind UDP transport to {}: {}",
                bind_addr, e
            ))
        })?;

        let transport_arc = Arc::new(transport);

        // Store the transport
        let key = format!("udp:{}", bind_addr);
        {
            let mut transports = self.transports.lock().await;
            transports.insert(key, transport_arc.clone());
        }

        // Process events from this transport
        self.clone()
            .process_transport_events(transport_arc.clone(), rx);

        info!("Added UDP transport bound to {}", bind_addr);

        Ok(transport_arc)
    }

    /// Adds a TCP transport — or, when `tls = true`, a TLS-over-TCP
    /// transport — to the manager. TLS listener roles require
    /// `tls_cert_path` + `tls_key_path`; client-only TLS does not bind
    /// a listener and only needs client trust settings.
    pub async fn add_tcp_transport(
        &self,
        bind_addr: SocketAddr,
        tls: bool,
    ) -> Result<Arc<dyn Transport>> {
        let (transport_arc, key): (Arc<dyn Transport>, String) = if tls {
            use rvoip_sip_transport::transport::tls::{TlsClientConfig, TlsTransport};
            use rvoip_sip_transport::transport::HandshakeAdmissionConfig;
            use std::path::{Path, PathBuf};

            let client_cfg = TlsClientConfig {
                extra_ca_path: self.config.tls_extra_ca_path.as_ref().map(PathBuf::from),
                insecure_skip_verify: self.config.tls_insecure_skip_verify,
                client_cert_path: self.config.tls_client_cert_path.as_ref().map(PathBuf::from),
                client_key_path: self.config.tls_client_key_path.as_ref().map(PathBuf::from),
            };

            let flow = self.tls_flow_config();
            #[cfg(feature = "sip-policy")]
            let flow = match self.ingress_policy_for(TransportType::Tls, bind_addr) {
                Some(policy) => flow.with_ingress_policy(policy),
                None => flow,
            };

            // Pass the manager's combined event sender so TLS events
            // (incoming SIP messages, errors) flow through the same
            // pipeline as UDP/TCP — no separate forwarder task needed.
            let (transport, _rx_unused) = match self.config.tls_role {
                TlsRole::ClientOnly => TlsTransport::client_only_with_flow_config(
                    bind_addr,
                    Some(self.event_tx.clone()),
                    Some(self.control_event_tx.clone()),
                    client_cfg,
                    HandshakeAdmissionConfig::default(),
                    flow,
                )
                .await
                .map_err(|e| {
                    Error::Transport(format!(
                        "Failed to configure client-only TLS transport at {}: {}",
                        bind_addr, e
                    ))
                })?,
                TlsRole::ServerOnly | TlsRole::ClientAndServer => {
                    let cert_path = self.config.tls_cert_path.as_ref().ok_or_else(|| {
                        Error::Transport("TLS enabled but tls_cert_path is missing".into())
                    })?;
                    let key_path = self.config.tls_key_path.as_ref().ok_or_else(|| {
                        Error::Transport("TLS enabled but tls_key_path is missing".into())
                    })?;
                    let result = TlsTransport::bind_with_role_and_flow_config(
                        bind_addr,
                        Path::new(cert_path),
                        Path::new(key_path),
                        Some(self.event_tx.clone()),
                        Some(self.control_event_tx.clone()),
                        client_cfg,
                        self.config.tls_server_client_auth.clone(),
                        self.config.tls_role,
                        HandshakeAdmissionConfig::default(),
                        flow,
                    )
                    .await;
                    result.map_err(|e| {
                        Error::Transport(format!(
                            "Failed to bind TLS transport to {}: {}",
                            bind_addr, e
                        ))
                    })?
                }
            };
            // `local_addr()` reports the OS-assigned port (important
            // when `bind_addr` used port 0). Use the actual port in the
            // registry key so MultiplexedTransport can find it.
            let actual = transport.local_addr().map_err(|e| {
                Error::Transport(format!("TLS bind: failed to read local_addr: {}", e))
            })?;
            let arc: Arc<dyn Transport> = Arc::new(transport);
            (arc, format!("tls:{}", actual))
        } else {
            let flow = self.config.tcp_flow.clone();
            #[cfg(feature = "sip-policy")]
            let flow = match self.ingress_policy_for(TransportType::Tcp, bind_addr) {
                Some(policy) => flow.with_ingress_policy(policy),
                None => flow,
            };
            let (transport, rx) = TcpTransport::bind_with_flow_config(
                bind_addr,
                Some(self.config.default_channel_capacity),
                None,
                Some(self.control_event_tx.clone()),
                flow,
            )
            .await
            .map_err(|e| {
                Error::Transport(format!(
                    "Failed to bind TCP transport to {}: {}",
                    bind_addr, e
                ))
            })?;
            let arc: Arc<dyn Transport> = Arc::new(transport);
            // TCP path retains its own event channel; bridge it into
            // the manager's combined channel.
            self.clone().process_transport_events(arc.clone(), rx);
            (arc, format!("tcp:{}", bind_addr))
        };

        {
            let mut transports = self.transports.lock().await;
            transports.insert(key, transport_arc.clone());
        }

        info!(
            "Added {} transport bound to {}",
            if tls { "TLS" } else { "TCP" },
            bind_addr
        );

        Ok(transport_arc)
    }

    /// Adds a WebSocket transport to the manager
    pub async fn add_websocket_transport(
        &self,
        bind_addr: SocketAddr,
        secure: bool,
    ) -> Result<Arc<dyn Transport>> {
        // `cert_path` / `key_path` are only consumed inside the
        // `feature = "ws"` block below; the `not` arm doesn't read
        // them. Prefix with `_` so the default lib build doesn't flag
        // the bindings as unused.
        let _cert_path = if secure {
            self.config.tls_cert_path.as_deref()
        } else {
            None
        };

        let _key_path = if secure {
            self.config.tls_key_path.as_deref()
        } else {
            None
        };

        #[cfg(all(feature = "ws", feature = "sip-policy"))]
        let ingress_policy = self.ingress_policy_for(
            if secure {
                TransportType::Wss
            } else {
                TransportType::Ws
            },
            bind_addr,
        );

        #[cfg(feature = "ws")]
        let result = if secure {
            let client_tls = rvoip_sip_transport::transport::tls::TlsClientConfig {
                extra_ca_path: self
                    .config
                    .tls_extra_ca_path
                    .as_ref()
                    .map(std::path::PathBuf::from),
                insecure_skip_verify: self.config.tls_insecure_skip_verify,
                client_cert_path: self
                    .config
                    .tls_client_cert_path
                    .as_ref()
                    .map(std::path::PathBuf::from),
                client_key_path: self
                    .config
                    .tls_client_key_path
                    .as_ref()
                    .map(std::path::PathBuf::from),
            };
            #[cfg(feature = "sip-policy")]
            let bind = WebSocketTransport::bind_with_tls_configs_and_ingress_policy(
                bind_addr,
                true,
                _cert_path,
                _key_path,
                Some(self.config.default_channel_capacity),
                Some(client_tls),
                self.config.tls_server_client_auth.clone(),
                rvoip_sip_transport::transport::HandshakeAdmissionConfig::default(),
                Some(self.control_event_tx.clone()),
                ingress_policy,
            );
            #[cfg(not(feature = "sip-policy"))]
            let bind = WebSocketTransport::bind_with_tls_configs_handshake_and_control_sender(
                bind_addr,
                true,
                _cert_path,
                _key_path,
                Some(self.config.default_channel_capacity),
                Some(client_tls),
                self.config.tls_server_client_auth.clone(),
                rvoip_sip_transport::transport::HandshakeAdmissionConfig::default(),
                self.control_event_tx.clone(),
            );
            bind.await
        } else {
            #[cfg(feature = "sip-policy")]
            let bind = WebSocketTransport::bind_with_ingress_policy(
                bind_addr,
                false,
                None,
                None,
                Some(self.config.default_channel_capacity),
                rvoip_sip_transport::HandshakeAdmissionConfig::default(),
                Some(self.control_event_tx.clone()),
                ingress_policy,
            );
            #[cfg(not(feature = "sip-policy"))]
            let bind = WebSocketTransport::bind_with_control_sender(
                bind_addr,
                false,
                None,
                None,
                Some(self.config.default_channel_capacity),
                self.control_event_tx.clone(),
            );
            bind.await
        };

        #[cfg(not(feature = "ws"))]
        let result: Result<(WebSocketTransport, mpsc::Receiver<TransportEvent>)> =
            Err(Error::Transport("WebSocket support is not enabled".into()));

        let (transport, rx) = result.map_err(|e| {
            Error::Transport(format!(
                "Failed to bind WebSocket transport to {}: {}",
                bind_addr, e
            ))
        })?;

        let transport_arc = Arc::new(transport);

        // Store the transport
        let key = format!("{}:{}", if secure { "wss" } else { "ws" }, bind_addr);
        {
            let mut transports = self.transports.lock().await;
            transports.insert(key, transport_arc.clone());
        }

        // Process events from this transport
        self.clone()
            .process_transport_events(transport_arc.clone(), rx);

        info!(
            "Added {} transport bound to {}",
            if secure { "WSS" } else { "WS" },
            bind_addr
        );

        Ok(transport_arc)
    }

    /// Add an outbound-only WebSocket transport that dials `url` and binds
    /// no listener (RFC 7118 client).
    ///
    /// `url` is a `ws://` or `wss://` URL naming the WebSocket server that
    /// acts as the SIP outbound proxy. Every request routed to the WS (or
    /// WSS) flavour that is not already bound to an exact flow travels over
    /// one pooled connection to that URL; requests the server sends back on
    /// it are processed like any inbound request. `local_addr` is the
    /// address the transport reports locally: no socket is bound to it.
    /// `sent_by_host`, when set, replaces the top Via sent-by of every
    /// request with that host and no port (RFC 7118 §5 `.invalid` host), so
    /// the local address never reaches the wire.
    ///
    /// `wss://` verifies the server against the system roots plus
    /// `extra_ca_path` (or, when `None`, the manager's extra CA bundle), and
    /// presents the manager's client certificate when one is configured.
    ///
    /// Add it before building the multiplexed transport (that is, before
    /// handing the manager to the transaction manager) so outbound requests
    /// can select it.
    pub async fn add_websocket_client_transport(
        &self,
        url: &str,
        local_addr: SocketAddr,
        sent_by_host: Option<&str>,
        extra_ca_path: Option<&std::path::Path>,
    ) -> Result<Arc<dyn Transport>> {
        let target = rvoip_sip_transport::WebSocketClientTarget::parse(url)
            .map_err(|e| Error::Transport(format!("Invalid WebSocket outbound URL: {e}")))?;
        let secure = target.is_secure();
        let key = format!(
            "{}:client:{}:{}",
            if secure { "wss" } else { "ws" },
            target.host(),
            target.port()
        );
        let config = rvoip_sip_transport::WebSocketClientConfig::new(target, local_addr)
            .with_channel_capacity(self.config.default_channel_capacity)
            .with_control_sender(self.control_event_tx.clone());
        let config = match sent_by_host {
            Some(host) => config.with_sent_by_host(host),
            None => config,
        };
        let config = if secure {
            config.with_client_tls(rvoip_sip_transport::transport::tls::TlsClientConfig {
                extra_ca_path: extra_ca_path.map(std::path::Path::to_path_buf).or_else(|| {
                    self.config
                        .tls_extra_ca_path
                        .as_ref()
                        .map(std::path::PathBuf::from)
                }),
                insecure_skip_verify: self.config.tls_insecure_skip_verify,
                client_cert_path: self
                    .config
                    .tls_client_cert_path
                    .as_ref()
                    .map(std::path::PathBuf::from),
                client_key_path: self
                    .config
                    .tls_client_key_path
                    .as_ref()
                    .map(std::path::PathBuf::from),
            })
        } else {
            config
        };
        #[cfg(feature = "sip-policy")]
        let config = match self.ingress_policy_for(
            if secure {
                TransportType::Wss
            } else {
                TransportType::Ws
            },
            local_addr,
        ) {
            Some(policy) => config.with_ingress_policy(policy),
            None => config,
        };

        let (transport, rx) = WebSocketTransport::client_only(config).map_err(|e| {
            Error::Transport(format!("Failed to create WebSocket client transport: {e}"))
        })?;
        let transport_arc = Arc::new(transport);
        {
            let mut transports = self.transports.lock().await;
            transports.insert(key, transport_arc.clone());
        }
        self.clone()
            .process_transport_events(transport_arc.clone(), rx);
        info!(
            "Added outbound-only {} transport",
            if secure { "WSS" } else { "WS" }
        );
        Ok(transport_arc)
    }

    /// Gets the default transport
    pub async fn default_transport(&self) -> Option<Arc<dyn Transport>> {
        self.default_transport.clone()
    }

    /// Gets a transport by key
    pub async fn get_transport(&self, key: &str) -> Option<Arc<dyn Transport>> {
        let transports = self.transports.lock().await;
        transports.get(key).cloned()
    }

    /// Gets a transport by type and address
    pub async fn get_transport_by_type_and_addr(
        &self,
        transport_type: &str,
        addr: SocketAddr,
    ) -> Option<Arc<dyn Transport>> {
        let key = format!("{}:{}", transport_type, addr);
        self.get_transport(&key).await
    }

    /// Gets a transport appropriate for the given destination
    pub async fn get_transport_for_destination(
        &self,
        _destination: SocketAddr,
    ) -> Option<Arc<dyn Transport>> {
        // For now, we just return the UDP transport
        // In the future, we'll add URI-based transport selection
        self.udp_transport.clone()
    }

    /// Extract the active transports as a `TransportType`-keyed map.
    ///
    /// Used by `MultiplexedTransport::new` to build a URI-aware
    /// dispatcher: the multiplexer holds one underlying `Transport` per
    /// flavour and routes outbound requests by reading the Request-URI's
    /// scheme + `transport=` parameter.
    ///
    /// Multiple transports of the same flavour bound to different
    /// addresses collapse to whichever one the underlying HashMap
    /// iteration sees first; this is acceptable today because session-core
    /// only ever binds one address per flavour. When that assumption
    /// breaks (multi-homed deployments), this helper should grow a
    /// destination-aware variant.
    pub async fn transports_by_flavour(&self) -> HashMap<TransportType, Arc<dyn Transport>> {
        let transports = self.transports.lock().await;
        let mut by_flavour: HashMap<TransportType, Arc<dyn Transport>> = HashMap::new();
        for (key, transport) in transports.iter() {
            let flavour = match key.split(':').next().unwrap_or("") {
                "udp" => TransportType::Udp,
                "tcp" => TransportType::Tcp,
                "tls" => TransportType::Tls,
                "ws" => TransportType::Ws,
                "wss" => TransportType::Wss,
                other => {
                    warn!("transports_by_flavour: unrecognised key prefix '{}'", other);
                    continue;
                }
            };
            // First write wins — see doc above.
            by_flavour
                .entry(flavour)
                .or_insert_with(|| transport.clone());
        }
        by_flavour
    }

    /// Build a `MultiplexedTransport` over the manager's currently
    /// registered transports, suitable for installing as the single
    /// `Arc<dyn Transport>` that
    /// [`crate::transaction::TransactionManager::with_transport_manager`]
    /// stores. The default transport is reported via the multiplexer's
    /// `local_addr()` and used as the fallback when no flavour-specific
    /// transport is registered for an outbound request's URI scheme.
    pub async fn build_multiplexed_transport(&self) -> Result<Arc<dyn Transport>> {
        let default = self.default_transport().await.ok_or_else(|| {
            Error::Transport(
                "build_multiplexed_transport: TransportManager has no default transport".into(),
            )
        })?;
        let by_flavour = self.transports_by_flavour().await;
        let mux = MultiplexedTransport::new(default, by_flavour, self.sip_trace_runtime())
            .map_err(|e| Error::Transport(format!("MultiplexedTransport: {}", e)))?;
        Ok(Arc::new(mux))
    }

    /// Starts processing transport events
    fn start_event_processing(&self) {
        *self.running.try_lock().unwrap() = true;
    }

    /// Processes events from a specific transport
    fn process_transport_events(
        self,
        transport: Arc<dyn Transport>,
        mut rx: mpsc::Receiver<TransportEvent>,
    ) {
        // The task keeps only what it forwards with. Holding the transport
        // (or this manager, which holds the transport) would keep the sender
        // half of `rx` alive from inside the task, so `rx` could never close
        // and the task would outlive the stack it belongs to.
        let transport_name = format!("{:?}", transport);
        drop(transport);
        let dispatch_workers =
            transport_event_dispatch_worker_count(self.config.transport_event_dispatch_workers);
        let dispatch_queue_capacity = transport_event_dispatch_queue_capacity(
            self.config.transport_event_dispatch_queue_capacity,
            self.config.default_channel_capacity,
        );
        let event_tx = self.event_tx.clone();
        let control_event_tx = self.control_event_tx.clone();
        drop(self);
        tokio::spawn(async move {
            let dispatch_senders = if dispatch_workers > DEFAULT_TRANSPORT_EVENT_DISPATCH_WORKERS {
                Some(start_transport_event_dispatch_workers(
                    event_tx.clone(),
                    dispatch_workers,
                    dispatch_queue_capacity,
                ))
            } else {
                None
            };
            let fallback_dispatch_worker = Arc::new(AtomicUsize::new(0));

            while let Some(event) = rx.recv().await {
                trace!(
                    transport_name_len = transport_name.len(),
                    event_class = transport_event_class(&event),
                    "Received transport event"
                );
                let mut event = event;
                mark_transport_manager_forwarded(&mut event, Instant::now());

                if matches!(&event, TransportEvent::Error { .. }) {
                    if !forward_diagnostic_event(&event_tx, event) {
                        break;
                    }
                    continue;
                }

                if rvoip_sip_transport::transport::is_control_event(&event) {
                    if !forward_control_event(&control_event_tx, event).await {
                        break;
                    }
                    continue;
                }

                // Forward the event to the main event channel. Avoid the
                // async send fast path unless the channel is actually full so
                // the per-transport event bridge does not add scheduler churn
                // to every UDP datagram under load.
                if let Some(dispatch_senders) = dispatch_senders.as_ref() {
                    dispatch_transport_event(event, dispatch_senders, &fallback_dispatch_worker)
                        .await;
                } else if !forward_transport_event(&event_tx, event).await {
                    break;
                }
            }

            debug!("Transport event processor for {} stopped", transport_name);
        });
    }

    /// Sends a message using the appropriate transport
    pub async fn send_message(&self, message: Message, destination: SocketAddr) -> Result<()> {
        rvoip_sip_core::validation::validate_typed_outbound_message(&message).map_err(|_| {
            Error::Transport("outbound typed SIP message failed wire-safety validation".into())
        })?;

        // Get the appropriate transport
        let transport = self
            .get_transport_for_destination(destination)
            .await
            .ok_or_else(|| Error::Transport("No transport available for destination".into()))?;

        // Send the message
        transport
            .send_message(message, destination)
            .await
            .map_err(|e| Error::Transport(format!("Failed to send message: {}", e)))?;

        Ok(())
    }

    /// Closes all transports
    pub async fn close(&self) -> Result<()> {
        let transports = self.transports.lock().await;

        for (key, transport) in transports.iter() {
            if let Err(e) = transport.close().await {
                error!(transport_key_len=key.len(), error=%crate::transaction::safe_diagnostics::SafeOpaqueError::new(&e), "Failed to close transport");
            }
        }

        *self.running.lock().await = false;

        Ok(())
    }
}

fn mark_transport_manager_forwarded(event: &mut TransportEvent, forwarded_at: Instant) {
    let TransportEvent::MessageReceived {
        timing: Some(timing),
        ..
    } = event
    else {
        return;
    };

    if let Some(parse_completed_at) = timing.parse_completed_at {
        udp_diagnostics::record_parse_to_transport_manager(
            forwarded_at.duration_since(parse_completed_at),
        );
    }
    timing.transport_manager_forwarded_at = Some(forwarded_at);
}

/// Information about available transport types and capabilities
#[derive(Debug, Clone)]
pub struct TransportCapabilities {
    /// Whether UDP transport is supported
    pub supports_udp: bool,
    /// Whether TCP transport is supported
    pub supports_tcp: bool,
    /// Whether TLS transport is supported
    pub supports_tls: bool,
    /// Whether WebSocket transport is supported
    pub supports_ws: bool,
    /// Whether Secure WebSocket transport is supported
    pub supports_wss: bool,
    /// Local address used by the transport
    pub local_addr: Option<std::net::SocketAddr>,
    /// Default transport type
    pub default_transport: TransportType,
}

/// Detailed information about a specific transport type
#[derive(Debug, Clone)]
pub struct TransportInfo {
    /// Transport type
    pub transport_type: TransportType,
    /// Whether the transport is currently connected
    pub is_connected: bool,
    /// Local address for this transport
    pub local_addr: Option<std::net::SocketAddr>,
    /// Number of active connections (for connection-oriented transports)
    pub connection_count: usize,
}

/// Network information for SDP generation
#[derive(Debug, Clone)]
pub struct NetworkInfoForSdp {
    /// Local IP address to use in SDP
    pub local_ip: std::net::IpAddr,
    /// Port range for RTP (min, max)
    pub rtp_port_range: (u16, u16),
}

/// WebSocket connection status
#[derive(Debug, Clone)]
pub struct WebSocketStatus {
    /// Number of active insecure WebSocket connections
    pub ws_connections: usize,
    /// Number of active secure WebSocket connections
    pub wss_connections: usize,
    /// Whether there is at least one active WebSocket connection
    pub has_active_connection: bool,
}

/// Extension trait for the transport to provide additional capabilities
pub trait TransportCapabilitiesExt {
    /// Check if UDP transport is supported
    fn supports_udp(&self) -> bool;

    /// Check if TCP transport is supported
    fn supports_tcp(&self) -> bool;

    /// Check if TLS transport is supported
    fn supports_tls(&self) -> bool;

    /// Check if WebSocket transport is supported
    fn supports_ws(&self) -> bool;

    /// Check if Secure WebSocket transport is supported
    fn supports_wss(&self) -> bool;

    /// Check if a specific transport type is supported
    fn supports_transport(&self, transport_type: TransportType) -> bool;

    /// Get the default transport type
    fn default_transport_type(&self) -> TransportType;

    /// Check if a specific transport is currently connected
    fn is_transport_connected(&self, transport_type: TransportType) -> bool;

    /// Get the local address for a specific transport type
    fn get_transport_local_addr(
        &self,
        transport_type: TransportType,
    ) -> crate::transaction::error::Result<std::net::SocketAddr>;

    /// Get the number of active connections for a transport type
    fn get_connection_count(&self, transport_type: TransportType) -> usize;
}

impl<T: rvoip_sip_transport::Transport + ?Sized> TransportCapabilitiesExt for T {
    fn supports_udp(&self) -> bool {
        // Use the method directly from sip-transport Transport trait
        rvoip_sip_transport::Transport::supports_udp(self)
    }

    fn supports_tcp(&self) -> bool {
        // Use the method directly from sip-transport Transport trait
        rvoip_sip_transport::Transport::supports_tcp(self)
    }

    fn supports_tls(&self) -> bool {
        // Use the method directly from sip-transport Transport trait
        rvoip_sip_transport::Transport::supports_tls(self)
    }

    fn supports_ws(&self) -> bool {
        // Use the method directly from sip-transport Transport trait
        rvoip_sip_transport::Transport::supports_ws(self)
    }

    fn supports_wss(&self) -> bool {
        // Use the method directly from sip-transport Transport trait
        rvoip_sip_transport::Transport::supports_wss(self)
    }

    fn supports_transport(&self, transport_type: TransportType) -> bool {
        // Use the method directly from sip-transport Transport trait
        rvoip_sip_transport::Transport::supports_transport(self, transport_type)
    }

    fn default_transport_type(&self) -> TransportType {
        // Use the method directly from sip-transport Transport trait
        rvoip_sip_transport::Transport::default_transport_type(self)
    }

    fn is_transport_connected(&self, transport_type: TransportType) -> bool {
        // Use the method directly from sip-transport Transport trait
        rvoip_sip_transport::Transport::is_transport_connected(self, transport_type)
    }

    fn get_transport_local_addr(
        &self,
        _transport_type: TransportType,
    ) -> crate::transaction::error::Result<std::net::SocketAddr> {
        // Default implementation just returns the main local address
        self.local_addr().map_err(|e| {
            crate::transaction::error::Error::transport_error(e, "Failed to get local address")
        })
    }

    fn get_connection_count(&self, transport_type: TransportType) -> usize {
        // Use the method directly from sip-transport Transport trait
        rvoip_sip_transport::Transport::get_connection_count(self, transport_type)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvoip_sip_core::{Method, Response, StatusCode};
    use rvoip_sip_transport::transport::TransportType;

    fn dispatch_request(
        method: Method,
        branch: &str,
        cseq: u32,
    ) -> std::result::Result<TransportEvent, Box<dyn std::error::Error>> {
        let request = rvoip_sip_core::builder::SimpleRequestBuilder::new(
            method.clone(),
            "sip:bob@example.com",
        )?
        .from("Alice", "sip:alice@example.com", Some("alice-dispatch-tag"))
        .to("Bob", "sip:bob@example.com", Some("bob-dispatch-tag"))
        .contact("sip:alice@127.0.0.1:5060", None)
        .call_id("dispatch-call-id-1234")
        .cseq(cseq)
        .via("127.0.0.1:5060", "UDP", Some(branch))
        .max_forwards(70)
        .build();

        Ok(TransportEvent::MessageReceived {
            message: Message::Request(request),
            source: "127.0.0.1:5060".parse().unwrap(),
            destination: "127.0.0.1:5061".parse().unwrap(),
            transport_type: TransportType::Udp,
            flow_id: None,
            raw_bytes: None,
            timing: None,
            connection_metadata: None,
        })
    }

    #[test]
    fn transport_event_dispatch_routes_dialog_requests_to_same_worker(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let fallback_worker = AtomicUsize::new(0);
        let worker_count = 4;

        let invite = dispatch_request(Method::Invite, "z9hG4bK.dispatch-invite", 101)?;
        let ack = dispatch_request(Method::Ack, "z9hG4bK.dispatch-ack", 101)?;
        let bye = dispatch_request(Method::Bye, "z9hG4bK.dispatch-bye", 102)?;
        let cancel = dispatch_request(Method::Cancel, "z9hG4bK.dispatch-cancel", 101)?;

        let expected =
            transport_event_dispatch_worker_index(&invite, worker_count, &fallback_worker);
        assert_eq!(
            transport_event_dispatch_worker_index(&ack, worker_count, &fallback_worker),
            expected
        );
        assert_eq!(
            transport_event_dispatch_worker_index(&bye, worker_count, &fallback_worker),
            expected
        );
        assert_eq!(
            transport_event_dispatch_worker_index(&cancel, worker_count, &fallback_worker),
            expected
        );
        assert_eq!(fallback_worker.load(Ordering::Relaxed), 0);

        Ok(())
    }

    #[test]
    fn transport_event_dispatch_round_robins_unkeyed_events() {
        let fallback_worker = AtomicUsize::new(0);
        let worker_count = 3;

        assert_eq!(
            transport_event_dispatch_worker_index(
                &TransportEvent::Closed,
                worker_count,
                &fallback_worker
            ),
            0
        );
        assert_eq!(
            transport_event_dispatch_worker_index(
                &TransportEvent::Closed,
                worker_count,
                &fallback_worker
            ),
            1
        );
        assert_eq!(
            transport_event_dispatch_worker_index(
                &TransportEvent::Closed,
                worker_count,
                &fallback_worker
            ),
            2
        );
        assert_eq!(
            transport_event_dispatch_worker_index(
                &TransportEvent::Closed,
                worker_count,
                &fallback_worker
            ),
            0
        );
    }

    #[test]
    fn transport_manager_config_defaults_tls_flow_to_pause_with_nodelay() {
        use rvoip_sip_transport::{TlsFlowConfig, TlsReceiveBackpressurePolicy};

        let config = TransportManagerConfig::default();
        assert_eq!(
            config.tls_flow.receive_backpressure,
            TlsReceiveBackpressurePolicy::Pause
        );
        assert!(config.tls_flow.tcp_nodelay);
        assert!(config.tls_flow.ingress_admission.is_none());
        assert!(!config.tls_flow.bind_outbound_to_local_ip);
        assert!(!config.tcp_flow.bind_outbound_to_local_ip);

        let tuned = TransportManagerConfig {
            tls_flow: TlsFlowConfig::default()
                .with_receive_backpressure(TlsReceiveBackpressurePolicy::Close)
                .with_tcp_nodelay(false),
            ..Default::default()
        };
        assert_eq!(
            tuned.tls_flow.receive_backpressure,
            TlsReceiveBackpressurePolicy::Close
        );
        assert!(!tuned.tls_flow.tcp_nodelay);
    }

    #[tokio::test]
    async fn new_call_admission_rides_on_the_tls_ingress_hook_only_when_enabled() {
        use crate::transaction::{AdmissionMode, NewCallAdmissionConfig};
        use rvoip_sip_transport::{IngressAdmissionHook, IngressVerdict, TlsFlowConfig};

        // Default: admission off, no hook, gate untouched.
        let (manager, _rx) = TransportManager::new(TransportManagerConfig::default())
            .await
            .unwrap();
        assert_eq!(manager.new_call_admission().mode(), AdmissionMode::Off);
        assert!(manager.tls_flow_config().ingress_admission.is_none());
        assert!(!manager.new_call_admission().stats().tls_ingress_attached);

        // Enabled: TLS flows carry the gate's hook.
        let (manager, _rx) = TransportManager::new(TransportManagerConfig {
            new_call_admission: NewCallAdmissionConfig::new(AdmissionMode::Enforce),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(manager.new_call_admission().mode(), AdmissionMode::Enforce);
        assert!(manager.tls_flow_config().ingress_admission.is_some());
        assert!(manager.new_call_admission().stats().tls_ingress_attached);

        // An application hook wins; the gate then decides TLS requests on
        // the transaction dispatch path like every other transport.
        let (manager, _rx) = TransportManager::new(TransportManagerConfig {
            new_call_admission: NewCallAdmissionConfig::new(AdmissionMode::Enforce),
            tls_flow: TlsFlowConfig::default()
                .with_ingress_admission(IngressAdmissionHook::new(|_, _| IngressVerdict::Pass)),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(manager.tls_flow_config().ingress_admission.is_some());
        assert!(!manager.new_call_admission().stats().tls_ingress_attached);
    }

    #[tokio::test]
    async fn test_transport_manager_creation() {
        let config = TransportManagerConfig {
            enable_udp: true,
            enable_tcp: false,
            enable_ws: false,
            enable_tls: false,
            bind_addresses: vec!["127.0.0.1:0".parse().unwrap()],
            ..Default::default()
        };

        let (mut manager, _rx) = TransportManager::new(config).await.unwrap();

        // Initialize the manager
        let result = manager.initialize().await;
        assert!(
            result.is_ok(),
            "Failed to initialize transport manager: {:?}",
            result
        );

        // Verify UDP transport was created
        let udp_transport = manager.udp_transport.clone();
        assert!(udp_transport.is_some(), "UDP transport should exist");

        // Check if default transport is set
        let default_transport = manager.default_transport.clone();
        assert!(
            default_transport.is_some(),
            "Default transport should exist"
        );

        // Clean up
        let result = manager.close().await;
        assert!(
            result.is_ok(),
            "Failed to close transport manager: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn reserved_control_receiver_has_single_owner() {
        let (manager, _events) = TransportManager::new(TransportManagerConfig::default())
            .await
            .unwrap();
        assert!(manager.take_control_event_receiver().await.is_some());
        assert!(manager.take_control_event_receiver().await.is_none());
    }

    #[tokio::test]
    async fn saturated_diagnostic_lane_drops_error_without_closing_bridge() {
        let (events, mut receiver) = mpsc::channel(1);
        assert!(forward_diagnostic_event(
            &events,
            TransportEvent::Error {
                error: "first malformed datagram".into(),
            },
        ));
        assert!(forward_diagnostic_event(
            &events,
            TransportEvent::Error {
                error: "dropped malformed datagram".into(),
            },
        ));

        assert!(matches!(
            receiver.recv().await,
            Some(TransportEvent::Error { .. })
        ));
        assert!(forward_diagnostic_event(
            &events,
            TransportEvent::Error {
                error: "later diagnostic".into(),
            },
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(TransportEvent::Error { .. })
        ));
    }

    #[tokio::test]
    async fn dialog_transport_manager_rejects_invalid_reason_before_lookup() {
        let config = TransportManagerConfig {
            enable_udp: false,
            enable_tcp: false,
            enable_ws: false,
            enable_tls: false,
            bind_addresses: Vec::new(),
            ..Default::default()
        };
        let (manager, _rx) = TransportManager::new(config).await.unwrap();
        let message = Message::Response(
            Response::new(StatusCode::Ok).with_reason("OK\r\nX-Injected: dialog-manager-secret"),
        );

        let error = manager
            .send_message(message, "127.0.0.1:9".parse().unwrap())
            .await
            .expect_err("invalid reason must fail before transport lookup");
        assert!(matches!(error, Error::Transport(_)));
        assert!(!error.to_string().contains("dialog-manager-secret"));
        assert!(!error.to_string().contains("No transport available"));
    }

    #[tokio::test]
    async fn test_transport_manager_with_defaults() {
        let (mut manager, _rx) = TransportManager::with_defaults().await.unwrap();
        // Keep the default transport selection while avoiding collisions with
        // local SIP services and parallel tests that may own ports 5060/8080.
        manager.config.bind_addresses = vec!["127.0.0.1:0".parse().unwrap()];

        // Initialize every transport enabled by the default profile.
        let result = manager.initialize().await;
        assert!(
            result.is_ok(),
            "Failed to initialize transport manager: {:?}",
            result
        );

        // Clean up
        let result = manager.close().await;
        assert!(
            result.is_ok(),
            "Failed to close transport manager: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_send_message() {
        let config = TransportManagerConfig {
            enable_udp: true,
            enable_tcp: false,
            enable_ws: false,
            enable_tls: false,
            bind_addresses: vec!["127.0.0.1:0".parse().unwrap()],
            ..Default::default()
        };

        let (mut manager, mut rx) = TransportManager::new(config).await.unwrap();

        // Initialize the manager
        let result = manager.initialize().await;
        assert!(
            result.is_ok(),
            "Failed to initialize transport manager: {:?}",
            result
        );

        // Create a test message
        let message = Message::Request(
            rvoip_sip_core::builder::SimpleRequestBuilder::new(
                rvoip_sip_core::Method::Register,
                "sip:example.com",
            )
            .unwrap()
            .from("user", "sip:user@example.com", None)
            .to("user", "sip:user@example.com", None)
            .call_id("test-call-id")
            .cseq(1)
            .build(),
        );

        // Get local address to send message to
        let local_addr = manager
            .udp_transport
            .as_ref()
            .unwrap()
            .local_addr()
            .unwrap();

        // Send message
        let result = manager.send_message(message.clone(), local_addr).await;
        assert!(result.is_ok(), "Failed to send message: {:?}", result);

        // Should receive a transport event
        tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("Timed out waiting for transport event")
            .expect("No transport event received");

        // Clean up
        let result = manager.close().await;
        assert!(
            result.is_ok(),
            "Failed to close transport manager: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_transport_send_message() {
        let config = TransportManagerConfig {
            enable_udp: true,
            enable_tcp: false,
            enable_ws: false,
            enable_tls: false,
            bind_addresses: vec!["127.0.0.1:0".parse().unwrap()],
            ..Default::default()
        };

        let (mut manager, mut rx) = TransportManager::new(config).await.unwrap();

        // Initialize the manager
        let result = manager.initialize().await;
        assert!(
            result.is_ok(),
            "Failed to initialize transport manager: {:?}",
            result
        );

        // Create a test message
        let message = Message::Request(
            rvoip_sip_core::builder::SimpleRequestBuilder::new(
                rvoip_sip_core::Method::Register,
                "sip:example.com",
            )
            .unwrap()
            .from("user", "sip:user@example.com", None)
            .to("user", "sip:user@example.com", None)
            .call_id("test-call-id")
            .cseq(1)
            .build(),
        );

        // Get local address to send message to
        let local_addr = manager
            .udp_transport
            .as_ref()
            .unwrap()
            .local_addr()
            .unwrap();

        // Send message
        let result = manager.send_message(message.clone(), local_addr).await;
        assert!(result.is_ok(), "Failed to send message: {:?}", result);

        // Should receive a transport event
        tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("Timed out waiting for transport event")
            .expect("No transport event received");

        // Clean up
        let result = manager.close().await;
        assert!(
            result.is_ok(),
            "Failed to close transport manager: {:?}",
            result
        );
    }

    #[tokio::test]
    async fn test_integration_with_transaction_manager() {
        use crate::transaction::manager::TransactionManager;

        // Create a transport manager
        let config = TransportManagerConfig {
            enable_udp: true,
            enable_tcp: false,
            enable_ws: false,
            enable_tls: false,
            bind_addresses: vec!["127.0.0.1:0".parse().unwrap()],
            ..Default::default()
        };

        let (mut transport_manager, transport_rx) = TransportManager::new(config).await.unwrap();

        // Initialize the transport manager
        let result = transport_manager.initialize().await;
        assert!(
            result.is_ok(),
            "Failed to initialize transport manager: {:?}",
            result
        );

        // Create transaction manager with the transport manager
        let (transaction_manager, mut tx_events_rx) = TransactionManager::with_transport_manager(
            transport_manager.clone(),
            transport_rx,
            Some(100),
        )
        .await
        .unwrap();

        // Create a test message and send it
        let request = rvoip_sip_core::builder::SimpleRequestBuilder::new(
            rvoip_sip_core::Method::Register,
            "sip:example.com",
        )
        .unwrap()
        .from("user", "sip:user@example.com", None)
        .to("user", "sip:user@example.com", None)
        .call_id("test-call-id")
        .cseq(1)
        .max_forwards(70)
        .contact("sip:user@127.0.0.1:5060", None)
        .build();

        // Get local address
        let local_addr = transport_manager
            .udp_transport
            .as_ref()
            .unwrap()
            .local_addr()
            .unwrap();

        // Create a client transaction
        let tx_id = transaction_manager
            .create_client_transaction(request.clone(), local_addr)
            .await
            .expect("Failed to create client transaction");

        // Send the request
        let result = transaction_manager.send_request(&tx_id).await;
        assert!(
            result.is_ok(),
            "Failed to send request through transaction manager: {:?}",
            result
        );

        // Verify transaction state change event
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), tx_events_rx.recv())
            .await
            .expect("Timed out waiting for transaction event")
            .expect("No transaction event received");

        match event {
            crate::transaction::TransactionEvent::StateChanged { transaction_id, .. } => {
                assert_eq!(transaction_id, tx_id, "Transaction IDs should match");
            }
            _ => panic!("Expected StateChanged event, got {:?}", event),
        }

        // Clean up - shutdown transaction manager
        transaction_manager.shutdown().await;
    }
}
