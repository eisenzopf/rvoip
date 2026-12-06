use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use bytes::{Buf, Bytes, BytesMut};
use rvoip_sip_core::framing::{inspect_sip_frame_with_policy, SipFrameStatus, SipFramingPolicy};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio_rustls::rustls::{
    self,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName},
    server::WebPkiClientVerifier,
    ClientConfig, RootCertStore, ServerConfig,
};
// `dev-insecure-tls` is the only path that implements `ServerCertVerifier`;
// everything below is only reachable inside that gate.
#[cfg(feature = "dev-insecure-tls")]
use tokio_rustls::rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::UnixTime,
    DigitallySignedStruct, SignatureScheme,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tracing::{debug, error, info, warn};

use crate::error::{Error, Result};
#[cfg(feature = "sip-policy")]
use crate::transport::IngressPolicy;
use crate::transport::{
    connect_stream_from, next_transport_flow_id,
    runtime::{
        next_trust_context, ConnectionDirection, ConnectionLifecycleConfig, DialAdmission,
        OutboundDialCoordinator, TransportTaskSet,
    },
    send_control_event, stream_read_size, transport_authority_for_request,
    validate_typed_outbound_message, HandshakeAdmissionConfig, IngressAdmissionId,
    IngressFailureReason, IngressFailureStats, IngressFailures, PendingFrameRead, TlsPeerIdentity,
    Transport, TransportAuthority, TransportConnectionMetadata, TransportEvent, TransportFlowId,
    TransportRoute, TransportType,
};

#[derive(Clone, Debug)]
struct TlsConnectionRecord {
    generation: u64,
    flow_id: TransportFlowId,
    sender: mpsc::Sender<Bytes>,
}

struct AbortTaskOnDrop(tokio::task::AbortHandle);

const TLS_ACCEPT_ERROR_BACKOFF_MIN: Duration = Duration::from_millis(10);
const TLS_ACCEPT_ERROR_BACKOFF_MAX: Duration = Duration::from_secs(1);
/// Longest receive wait under [`TlsReceiveBackpressurePolicy::Close`]. A
/// shorter write timeout lowers it further.
const TLS_RECEIVE_CLOSE_GRACE_MAX: Duration = Duration::from_secs(1);
/// Default for [`TlsFlowConfig::receive_pause_max`].
const DEFAULT_TLS_RECEIVE_PAUSE_MAX: Duration = Duration::from_secs(600);
/// Stand-in for "no deadline" when a configured bound overflows `Instant`.
const FAR_FUTURE: Duration = Duration::from_secs(86_400 * 365 * 30);

fn tls_accept_error_backoff(consecutive_errors: u32) -> Duration {
    let exponent = consecutive_errors.saturating_sub(1).min(7);
    TLS_ACCEPT_ERROR_BACKOFF_MIN
        .saturating_mul(1u32 << exponent)
        .min(TLS_ACCEPT_ERROR_BACKOFF_MAX)
}

fn deadline_after(start: tokio::time::Instant, bound: Duration) -> tokio::time::Instant {
    start
        .checked_add(bound)
        .unwrap_or_else(|| start + FAR_FUTURE)
}

// A signaling burst must not discard a final SIP response just because the
// bounded writer queue is momentarily full. Wait inside the caller's own
// future, never in a detached task, so a timeout or cancellation can never
// enqueue the bytes later. The sender stays bound to the flow the caller
// selected for the whole wait.
async fn enqueue_tls_write(
    sender: &mpsc::Sender<Bytes>,
    data: Bytes,
    deadline: Duration,
) -> Result<()> {
    let data = match sender.try_send(data) {
        Ok(()) => return Ok(()),
        Err(mpsc::error::TrySendError::Closed(_)) => return Err(Error::TransportClosed),
        Err(mpsc::error::TrySendError::Full(data)) => data,
    };
    match tokio::time::timeout(deadline, sender.send(data)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(Error::TransportClosed),
        Err(_) => Err(Error::BufferCapacityExceeded),
    }
}

// Push back on a busy signaling consumer without destroying the shared TLS
// flow. Only this one parsed message is retained, inside the reader task; no
// overflow queue or detached retry can outlive the connection. Writer
// shutdown and the unchanged idle/authentication deadlines still end the
// wait, and the policy bound releases a flow whose consumer never resumes,
// even when no writer activity can wake the reader.
async fn enqueue_tls_receive<T>(
    sender: &mpsc::Sender<T>,
    message: T,
    writer_done: &mut watch::Receiver<bool>,
    activity: &mut watch::Receiver<tokio::time::Instant>,
    lifecycle: ConnectionLifecycleConfig,
    established_at: tokio::time::Instant,
    flow: &TlsFlowConfig,
) -> bool {
    if *writer_done.borrow() {
        return false;
    }
    let message = match sender.try_send(message) {
        Ok(()) => return true,
        Err(mpsc::error::TrySendError::Closed(_)) => return false,
        Err(mpsc::error::TrySendError::Full(message)) => message,
    };
    let counters = &flow.counters;
    counters.receive_pauses.fetch_add(1, Ordering::Relaxed);
    let paused_at = tokio::time::Instant::now();
    let reservation = sender.reserve();
    let capacity_wait = tokio::time::sleep_until(deadline_after(
        paused_at,
        flow.receive_backpressure_max(lifecycle),
    ));
    let lifecycle_wait = tokio::time::sleep_until(
        lifecycle.next_deadline(*activity.borrow_and_update(), established_at),
    );
    tokio::pin!(reservation, capacity_wait, lifecycle_wait);
    let delivered = loop {
        tokio::select! {
            biased;
            _ = writer_done.changed() => break false,
            _ = &mut lifecycle_wait => break false,
            _ = &mut capacity_wait => {
                counters
                    .receive_backpressure_closes
                    .fetch_add(1, Ordering::Relaxed);
                warn!(
                    policy = ?flow.receive_backpressure,
                    "TLS receive queue stayed full past the backpressure bound; closing flow"
                );
                break false;
            }
            permit = &mut reservation => match permit {
                Ok(permit) => {
                    permit.send(message);
                    break true;
                }
                Err(_) => break false,
            },
            changed = activity.changed() => {
                if changed.is_err() {
                    break false;
                }
                lifecycle_wait.as_mut().reset(
                    lifecycle.next_deadline(*activity.borrow_and_update(), established_at),
                );
            }
        }
    };
    counters.record_receive_pause(paused_at.elapsed());
    delivered
}

impl AbortTaskOnDrop {
    fn abort(&self) {
        self.0.abort();
    }
}

impl Drop for AbortTaskOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TlsConnectionKey {
    remote_addr: SocketAddr,
    direction: ConnectionDirection,
    authority: String,
    trust_context: u64,
}

impl TlsConnectionKey {
    fn outbound(remote_addr: SocketAddr, server_name: &ServerName<'_>, trust_context: u64) -> Self {
        Self {
            remote_addr,
            direction: ConnectionDirection::Outbound,
            authority: normalized_server_name(server_name),
            trust_context,
        }
    }

    fn inbound(remote_addr: SocketAddr, local_addr: SocketAddr, trust_context: u64) -> Self {
        Self {
            remote_addr,
            direction: ConnectionDirection::Inbound,
            authority: format!("listener:{local_addr}"),
            trust_context,
        }
    }
}

fn remove_tls_connection_if_generation(
    connections: &mut HashMap<TlsConnectionKey, TlsConnectionRecord>,
    key: &TlsConnectionKey,
    generation: u64,
) -> bool {
    if connections
        .get(key)
        .is_some_and(|record| record.generation == generation)
    {
        connections.remove(key);
        true
    } else {
        false
    }
}

/// Builder-friendly TLS client configuration. Mirrors the knobs we
/// expect to expose through `session-core::Config` once Step 1C wires
/// it up.
#[derive(Debug, Clone, Default)]
pub struct TlsClientConfig {
    /// Optional path to a PEM-encoded CA bundle to *add to* the system
    /// trust store. Useful for enterprise PKI / private carriers.
    pub extra_ca_path: Option<PathBuf>,
    /// **Dev-only.** When `true`, server certificates are accepted
    /// without validation. Required for self-signed test certs; **must
    /// not** be enabled in production builds. The TLS handshake still
    /// runs end-to-end (encrypted), but identity is not verified.
    pub insecure_skip_verify: bool,
    /// Optional PEM-encoded client certificate chain for mutual TLS.
    /// Normal SIP TLS client/B2BUA deployments do not need this; set it
    /// only when the remote server explicitly requires client auth.
    pub client_cert_path: Option<PathBuf>,
    /// Optional PEM-encoded PKCS#8 private key for
    /// [`TlsClientConfig::client_cert_path`].
    pub client_key_path: Option<PathBuf>,
}

/// Inbound TLS client-certificate policy for SIP TLS and SIP WSS listeners.
///
/// This is intentionally separate from [`TlsClientConfig`], which controls
/// outbound server verification and the certificate this endpoint presents
/// when acting as a client.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TlsClientAuthMode {
    /// Preserve the historical server-only TLS behavior: do not request a
    /// client certificate.
    #[default]
    Disabled,
    /// Request and verify a client certificate when one is presented, while
    /// allowing clients that present no certificate.
    Optional,
    /// Require every client to present a certificate chaining to the
    /// configured trust anchors.
    Required,
}

/// Configuration for inbound TLS/WSS client-certificate authentication.
#[derive(Debug, Clone, Default)]
pub struct TlsServerClientAuthConfig {
    /// Whether client certificates are disabled, optional, or required.
    pub mode: TlsClientAuthMode,
    /// PEM bundle containing trust anchors for client certificates. Required
    /// for [`TlsClientAuthMode::Optional`] and
    /// [`TlsClientAuthMode::Required`]. System roots are deliberately not
    /// loaded for inbound client authentication.
    pub client_ca_path: Option<PathBuf>,
}

impl TlsServerClientAuthConfig {
    /// Require a client certificate chaining to `client_ca_path`.
    pub fn required(client_ca_path: impl Into<PathBuf>) -> Self {
        Self {
            mode: TlsClientAuthMode::Required,
            client_ca_path: Some(client_ca_path.into()),
        }
    }

    /// Verify a client certificate when presented, but allow anonymous TLS
    /// clients as well.
    pub fn optional(client_ca_path: impl Into<PathBuf>) -> Self {
        Self {
            mode: TlsClientAuthMode::Optional,
            client_ca_path: Some(client_ca_path.into()),
        }
    }
}

/// TLS socket role for a SIP transport instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsRole {
    /// Outbound TLS client only. Does not bind a TLS listener and does
    /// not require a local server certificate/key.
    ClientOnly,
    /// Inbound TLS listener only. Requires a local certificate/key.
    ServerOnly,
    /// Both inbound listener and outbound client. Requires a local
    /// certificate/key for the listener side.
    ClientAndServer,
}

/// How a TLS reader reacts while the transport event queue is full.
///
/// A full queue means the local transaction layer is momentarily slower than
/// the peer, not that the peer misbehaved. Under either policy the reader
/// keeps the one parsed message it holds (no overflow queue, no detached
/// retry), stops reading from the socket, and delivers the message in order
/// once the queue has room. The policies differ only in how long the reader
/// waits before it gives up on the flow. The wait always ends early when the
/// flow's writer stops or its idle/authentication deadline passes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TlsReceiveBackpressurePolicy {
    /// Pause reads, letting TCP flow control push back on the peer, and close
    /// the flow only when the consumer makes no room for
    /// [`TlsFlowConfig::receive_pause_max`]. Suited to shared carrier trunks,
    /// where closing the flow would strand every dialog routed over it.
    #[default]
    Pause,
    /// Close the flow when the consumer makes no room within
    /// `min(write timeout, 1 s)`.
    Close,
}

/// Transport observations for one message submitted to a TLS ingress hook.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct TlsIngressContext<'a> {
    /// Remote socket address of the TLS flow.
    pub source: SocketAddr,
    /// Receiving socket address of the TLS flow.
    pub destination: SocketAddr,
    /// Exact flow carrying the message.
    pub flow_id: TransportFlowId,
    /// Verified mutual TLS client certificate information when available.
    pub connection_metadata: Option<&'a TransportConnectionMetadata>,
    /// Whether the request is fully decoded. A recovered 400 envelope is not.
    pub fully_decoded: bool,
}

impl fmt::Debug for TlsIngressContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsIngressContext")
            .field("flow_id", &self.flow_id)
            .field("fully_decoded", &self.fully_decoded)
            .field(
                "connection_metadata_present",
                &self.connection_metadata.is_some(),
            )
            .finish_non_exhaustive()
    }
}

/// Decision of an [`IngressAdmissionHook`] for one parsed inbound message.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum IngressVerdict {
    /// Deliver the message to the transaction layer as usual.
    Pass,
    /// Deliver this message together with the identity of its admission owner.
    PassWithAdmission(IngressAdmissionId),
    /// Drop the message without a reply, for example the ACK for a stateless
    /// rejection the hook already sent.
    Absorb,
    /// Queue these serialized bytes on the same TLS flow and drop the
    /// message. The write is best effort: when the flow's writer queue is
    /// full the reply is dropped instead of stalling reads, and the peer's
    /// retransmission gets another chance.
    Respond(Bytes),
}

type IngressAdmissionFn =
    dyn Fn(&rvoip_sip_core::Message, &TlsIngressContext<'_>) -> IngressVerdict + Send + Sync;

/// Application hook the TLS reader consults for every parsed message
/// *before* the message enters the bounded transport event queue.
///
/// This lets an application shed overload statelessly at read rate, even
/// while the transaction layer is saturated. The hook runs on the
/// connection's reader task, so it must be fast and must not block.
#[derive(Clone)]
pub struct IngressAdmissionHook(Arc<IngressAdmissionFn>);

impl IngressAdmissionHook {
    /// Wrap a hook. It receives each parsed message and the peer address of
    /// the flow the message arrived on.
    pub fn new<F>(hook: F) -> Self
    where
        F: Fn(&rvoip_sip_core::Message, SocketAddr) -> IngressVerdict + Send + Sync + 'static,
    {
        Self::with_context(move |message, context| hook(message, context.source))
    }

    /// Wrap a hook that also receives the transport's exact flow information.
    pub fn with_context<F>(hook: F) -> Self
    where
        F: Fn(&rvoip_sip_core::Message, &TlsIngressContext<'_>) -> IngressVerdict
            + Send
            + Sync
            + 'static,
    {
        Self(Arc::new(hook))
    }

    fn verdict(
        &self,
        message: &rvoip_sip_core::Message,
        context: &TlsIngressContext<'_>,
    ) -> IngressVerdict {
        (self.0)(message, context)
    }
}

impl fmt::Debug for IngressAdmissionHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IngressAdmissionHook(..)")
    }
}

/// Per-flow behaviour of a [`TlsTransport`]: receive backpressure, socket
/// options, and an optional ingress admission hook.
///
/// Counters ([`TlsFlowConfig::stats`]) are shared by every transport built
/// from this value or a clone of it, so an application can keep a clone and
/// read aggregate figures without holding the transports.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TlsFlowConfig {
    /// Reader policy while the transport event queue is full. Default:
    /// [`TlsReceiveBackpressurePolicy::Pause`].
    pub receive_backpressure: TlsReceiveBackpressurePolicy,
    /// Longest single receive pause under
    /// [`TlsReceiveBackpressurePolicy::Pause`] before the flow is closed.
    /// Default: 600 s. `Duration::ZERO` closes the flow as soon as the queue
    /// is full.
    pub receive_pause_max: Duration,
    /// Set `TCP_NODELAY` on accepted and dialed TLS sockets. SIP messages are
    /// small, latency-sensitive writes, and Nagle's algorithm can hold a
    /// response until the previous segment is acknowledged. Default: `true`.
    pub tcp_nodelay: bool,
    /// Hook consulted for every parsed inbound message. Default: `None`.
    pub ingress_admission: Option<IngressAdmissionHook>,
    /// Bind every dialed TLS socket to the transport's local IP address
    /// before connecting, so the flow leaves from that address instead of
    /// the one the kernel's routing table picks. Use it on a host with
    /// several addresses where each transport (listener and Contact) owns
    /// one of them, such as a multi-source load generator. The local port is
    /// chosen by the kernel. Has no effect when the transport's local IP is
    /// unspecified (`0.0.0.0` / `::`) or of a different address family than
    /// the destination. Default: `false` (the kernel picks the source).
    pub bind_outbound_to_local_ip: bool,
    /// Largest inbound SIP message, in bytes (start line, headers and body),
    /// that one connection buffers while waiting for it to arrive in full.
    /// A connection whose next message is declared or found to be larger is
    /// closed and its receive buffer released. Default:
    /// [`DEFAULT_MAX_STREAM_MESSAGE_BYTES`](crate::DEFAULT_MAX_STREAM_MESSAGE_BYTES)
    /// (1 MiB). [`rvoip_sip_core::framing::MAX_SIP_MESSAGE_BYTES`] restores
    /// the earlier framing-only ceiling.
    pub max_message_bytes: usize,
    /// Time allowed to finish a SIP frame after its first bytes arrive while
    /// the transport is waiting on socket input. Time spent in a receive
    /// backpressure pause does not count against it: a partial frame buffered
    /// behind a paused message gets its unused allowance back when the
    /// consumer resumes. Idle
    /// connections with no buffered bytes use TLS connection lifecycle timeouts.
    pub pending_read_timeout: Duration,
    ingress_failures: Arc<IngressFailures>,
    #[cfg(feature = "sip-policy")]
    ingress_policy: Option<IngressPolicy>,
    counters: Arc<TlsFlowCounters>,
}

impl Default for TlsFlowConfig {
    fn default() -> Self {
        Self {
            receive_backpressure: TlsReceiveBackpressurePolicy::default(),
            receive_pause_max: DEFAULT_TLS_RECEIVE_PAUSE_MAX,
            tcp_nodelay: true,
            ingress_admission: None,
            bind_outbound_to_local_ip: false,
            max_message_bytes: crate::transport::DEFAULT_MAX_STREAM_MESSAGE_BYTES,
            pending_read_timeout: crate::DEFAULT_PENDING_READ_TIMEOUT,
            ingress_failures: Arc::default(),
            #[cfg(feature = "sip-policy")]
            ingress_policy: None,
            counters: Arc::default(),
        }
    }
}

impl TlsFlowConfig {
    /// Set the reader policy for a full transport event queue.
    pub fn with_receive_backpressure(mut self, policy: TlsReceiveBackpressurePolicy) -> Self {
        self.receive_backpressure = policy;
        self
    }

    /// Set the longest single receive pause under
    /// [`TlsReceiveBackpressurePolicy::Pause`].
    pub fn with_receive_pause_max(mut self, max: Duration) -> Self {
        self.receive_pause_max = max;
        self
    }

    /// Enable or disable `TCP_NODELAY` on accepted and dialed sockets.
    pub fn with_tcp_nodelay(mut self, enabled: bool) -> Self {
        self.tcp_nodelay = enabled;
        self
    }

    /// Install an ingress admission hook.
    pub fn with_ingress_admission(mut self, hook: IngressAdmissionHook) -> Self {
        self.ingress_admission = Some(hook);
        self
    }

    /// Bind dialed TLS sockets to the transport's local IP address. See
    /// [`TlsFlowConfig::bind_outbound_to_local_ip`].
    pub fn with_bind_outbound_to_local_ip(mut self, enabled: bool) -> Self {
        self.bind_outbound_to_local_ip = enabled;
        self
    }

    /// Set the largest inbound SIP message one connection buffers. See
    /// [`TlsFlowConfig::max_message_bytes`].
    pub fn with_max_message_bytes(mut self, max_message_bytes: usize) -> Self {
        self.max_message_bytes = max_message_bytes;
        self
    }

    /// Set the time allowed to finish an inbound SIP frame after its first bytes arrive.
    pub fn with_pending_read_timeout(mut self, timeout: Duration) -> Self {
        self.pending_read_timeout = timeout;
        self
    }

    /// Screen fully decoded requests before the legacy ingress admission hook.
    #[cfg(feature = "sip-policy")]
    pub fn with_ingress_policy(mut self, policy: IngressPolicy) -> Self {
        self.ingress_policy = Some(policy);
        self
    }

    /// Source address for a dialed socket of a transport whose local address
    /// is `local_addr`, or `None` to let the kernel choose.
    fn outbound_source(&self, local_addr: SocketAddr) -> Option<std::net::IpAddr> {
        self.bind_outbound_to_local_ip.then(|| local_addr.ip())
    }

    /// Snapshot of the counters shared by every transport built from this
    /// configuration or a clone of it.
    pub fn stats(&self) -> TlsFlowStats {
        self.counters.snapshot()
    }

    fn receive_backpressure_max(&self, lifecycle: ConnectionLifecycleConfig) -> Duration {
        match self.receive_backpressure {
            TlsReceiveBackpressurePolicy::Pause => self.receive_pause_max,
            TlsReceiveBackpressurePolicy::Close => {
                lifecycle.write_timeout.min(TLS_RECEIVE_CLOSE_GRACE_MAX)
            }
        }
    }

    fn admit_parsed_ingress(
        &self,
        message: &rvoip_sip_core::Message,
        context: &TlsIngressContext<'_>,
        writer: &mpsc::Sender<Bytes>,
    ) -> Option<TransportFlowId> {
        #[cfg(feature = "sip-policy")]
        if self
            .ingress_policy
            .as_ref()
            .is_some_and(|policy| policy.discards(message, context.source, TransportType::Tls))
        {
            return None;
        }
        self.admit_ingress(message, context, writer)
    }

    /// Apply the hook and return a flow identity for the admitted event.
    fn admit_ingress(
        &self,
        message: &rvoip_sip_core::Message,
        context: &TlsIngressContext<'_>,
        writer: &mpsc::Sender<Bytes>,
    ) -> Option<TransportFlowId> {
        let Some(hook) = self.ingress_admission.as_ref() else {
            return Some(context.flow_id);
        };
        let counter = match hook.verdict(message, context) {
            IngressVerdict::Pass => return Some(context.flow_id),
            IngressVerdict::PassWithAdmission(id) => {
                return Some(context.flow_id.with_ingress_admission(id))
            }
            IngressVerdict::Absorb => &self.counters.ingress_absorbed,
            // Best effort by design: a full writer must never stall reads.
            IngressVerdict::Respond(response) => match writer.try_send(response) {
                Ok(()) => &self.counters.ingress_responded,
                Err(_) => &self.counters.ingress_responses_dropped,
            },
        };
        counter.fetch_add(1, Ordering::Relaxed);
        None
    }

    fn apply_socket_options(&self, stream: &TcpStream) {
        if self.tcp_nodelay {
            if let Err(error) = stream.set_nodelay(true) {
                debug!(%error, "failed to set TCP_NODELAY on TLS flow");
            }
        }
    }
}

/// Snapshot of [`TlsFlowConfig`] counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TlsFlowStats {
    /// Reader waits that began because the transport event queue was full.
    pub receive_pauses: u64,
    /// Total time readers spent waiting for queue room, in microseconds.
    pub receive_paused_micros: u64,
    /// Longest single reader wait, in microseconds.
    pub receive_max_pause_micros: u64,
    /// Flows closed because the consumer made no room within the policy bound.
    pub receive_backpressure_closes: u64,
    /// Messages the ingress admission hook answered.
    pub ingress_responded: u64,
    /// Messages the ingress admission hook absorbed.
    pub ingress_absorbed: u64,
    /// Hook replies dropped because the flow's writer queue was full or
    /// closed.
    pub ingress_responses_dropped: u64,
}

#[derive(Debug, Default)]
struct TlsFlowCounters {
    receive_pauses: AtomicU64,
    receive_paused_micros: AtomicU64,
    receive_max_pause_micros: AtomicU64,
    receive_backpressure_closes: AtomicU64,
    ingress_responded: AtomicU64,
    ingress_absorbed: AtomicU64,
    ingress_responses_dropped: AtomicU64,
}

impl TlsFlowCounters {
    fn record_receive_pause(&self, paused: Duration) {
        let micros = u64::try_from(paused.as_micros()).unwrap_or(u64::MAX);
        self.receive_paused_micros
            .fetch_add(micros, Ordering::Relaxed);
        self.receive_max_pause_micros
            .fetch_max(micros, Ordering::Relaxed);
    }

    fn snapshot(&self) -> TlsFlowStats {
        TlsFlowStats {
            receive_pauses: self.receive_pauses.load(Ordering::Relaxed),
            receive_paused_micros: self.receive_paused_micros.load(Ordering::Relaxed),
            receive_max_pause_micros: self.receive_max_pause_micros.load(Ordering::Relaxed),
            receive_backpressure_closes: self.receive_backpressure_closes.load(Ordering::Relaxed),
            ingress_responded: self.ingress_responded.load(Ordering::Relaxed),
            ingress_absorbed: self.ingress_absorbed.load(Ordering::Relaxed),
            ingress_responses_dropped: self.ingress_responses_dropped.load(Ordering::Relaxed),
        }
    }
}

/// TLS transport implementation for SIP.
///
/// A single `TlsTransport` instance handles both inbound (server) and
/// outbound (client) TLS connections. The server side accepts
/// connections on `local_addr`; the client side dials remote peers via
/// [`TlsTransport::connect`] (or implicitly through `send_message` —
/// missing connections are auto-dialed).
pub struct TlsTransport {
    /// Socket role for this transport. Server-only transports may send
    /// on accepted connections but must not open new outbound TLS
    /// connections.
    role: TlsRole,

    /// Local address the server side listens on.
    local_addr: SocketAddr,

    /// TLS acceptor for inbound connections (server side). `None` in
    /// client-only mode.
    acceptor: Option<TlsAcceptor>,

    /// TLS connector used for outbound dials. Holds the rustls
    /// `ClientConfig` (root store, cert verifier, etc.) so each
    /// `connect()` reuses the same trust state instead of rebuilding
    /// it.
    connector: TlsConnector,

    /// Active TLS connections, keyed by remote address. Used by
    /// `send_message` to find the right write-side mpsc channel.
    /// Connection-lifetime: removed by the per-connection reader task
    /// on EOF/error.
    connections: Arc<tokio::sync::Mutex<HashMap<TlsConnectionKey, TlsConnectionRecord>>>,

    /// Monotonic identity used to prevent an old reader from removing a
    /// replacement connection to the same destination.
    next_connection_generation: Arc<AtomicU64>,

    /// Transport event sender.
    event_tx: Option<mpsc::Sender<TransportEvent>>,

    /// Separately reserved lifecycle/control event sender.
    control_event_tx: Option<mpsc::Sender<TransportEvent>>,

    /// Closed flag. Once set, `connect()` and `send_message` short-circuit.
    closed: Arc<AtomicBool>,

    /// Owns listener, handshake, reader, and writer tasks so `close()` can
    /// deterministically cancel and join all transport activity.
    tasks: Arc<TransportTaskSet>,

    /// Serializes complete close/drain operations, including connection-map
    /// cleanup after managed tasks have stopped.
    close_gate: Arc<Mutex<()>>,

    /// Inbound and outbound TLS handshake admission policy. Bidirectional
    /// transports maintain independent concurrency budgets for each direction.
    handshake_admission: HandshakeAdmissionConfig,

    lifecycle: ConnectionLifecycleConfig,

    /// Bounded pending calls, true authority-aware singleflight, and a short
    /// shared failure backoff for outbound TCP/TLS establishment.
    outbound_dials: Arc<OutboundDialCoordinator<TlsConnectionKey>>,

    inbound_established: Arc<Semaphore>,
    outbound_established: Arc<Semaphore>,
    outbound_trust_context: u64,

    /// Receive backpressure, socket options and ingress admission for every
    /// flow this transport accepts or dials.
    flow: TlsFlowConfig,
}

impl fmt::Debug for TlsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsTransport")
            .field("role", &self.role)
            .field("local_addr", &self.local_addr)
            .field("has_acceptor", &self.acceptor.is_some())
            .field("connections", &self.connections)
            .field("closed", &self.closed)
            .field("handshake_admission", &self.handshake_admission)
            .field("flow", &self.flow)
            .finish()
    }
}

impl TlsTransport {
    /// Create a new TLS transport bound to `local_addr` for inbound
    /// connections. The server uses the supplied cert/key pair; the
    /// client side is built with default validation (system root CAs).
    pub async fn bind(
        local_addr: SocketAddr,
        cert_path: &Path,
        key_path: &Path,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::bind_with_handshake_config(
            local_addr,
            cert_path,
            key_path,
            event_tx,
            HandshakeAdmissionConfig::default(),
        )
        .await
    }

    /// Bind with explicit admission for inbound and outbound TLS handshakes.
    /// Outbound certificate validation keeps its existing policy.
    pub async fn bind_with_handshake_config(
        local_addr: SocketAddr,
        cert_path: &Path,
        key_path: &Path,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        handshake_admission: HandshakeAdmissionConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::bind_with_configs_and_handshake(
            local_addr,
            cert_path,
            key_path,
            event_tx,
            TlsClientConfig::default(),
            TlsServerClientAuthConfig::default(),
            handshake_admission,
        )
        .await
    }

    /// Like [`bind`](Self::bind) but with explicit client-side TLS
    /// configuration (extra CA, insecure-skip).
    pub async fn bind_with_client_config(
        local_addr: SocketAddr,
        cert_path: &Path,
        key_path: &Path,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        client_cfg: TlsClientConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::bind_with_configs(
            local_addr,
            cert_path,
            key_path,
            event_tx,
            client_cfg,
            TlsServerClientAuthConfig::default(),
        )
        .await
    }

    /// Bind a bidirectional TLS transport with independent outbound-client
    /// and inbound-client-certificate policies.
    pub async fn bind_with_configs(
        local_addr: SocketAddr,
        cert_path: &Path,
        key_path: &Path,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        client_cfg: TlsClientConfig,
        server_client_auth: TlsServerClientAuthConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::bind_with_configs_and_handshake(
            local_addr,
            cert_path,
            key_path,
            event_tx,
            client_cfg,
            server_client_auth,
            HandshakeAdmissionConfig::default(),
        )
        .await
    }

    /// Bind a bidirectional TLS transport with explicit client/server TLS
    /// policies and inbound/outbound handshake admission.
    pub async fn bind_with_configs_and_handshake(
        local_addr: SocketAddr,
        cert_path: &Path,
        key_path: &Path,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        client_cfg: TlsClientConfig,
        server_client_auth: TlsServerClientAuthConfig,
        handshake_admission: HandshakeAdmissionConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::bind_with_role_and_configs(
            local_addr,
            cert_path,
            key_path,
            event_tx,
            None,
            client_cfg,
            server_client_auth,
            TlsRole::ClientAndServer,
            handshake_admission,
            TlsFlowConfig::default(),
        )
        .await
    }

    /// Bind a TLS listener that does not open new outbound TLS
    /// connections. Replies over already-accepted TLS connections remain
    /// valid.
    pub async fn bind_server_only_with_client_config(
        local_addr: SocketAddr,
        cert_path: &Path,
        key_path: &Path,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        client_cfg: TlsClientConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::bind_with_role_and_configs(
            local_addr,
            cert_path,
            key_path,
            event_tx,
            None,
            client_cfg,
            TlsServerClientAuthConfig::default(),
            TlsRole::ServerOnly,
            HandshakeAdmissionConfig::default(),
            TlsFlowConfig::default(),
        )
        .await
    }

    /// Bind a server-only TLS listener with explicit inbound
    /// client-certificate authentication.
    pub async fn bind_server_only_with_client_auth(
        local_addr: SocketAddr,
        cert_path: &Path,
        key_path: &Path,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        server_client_auth: TlsServerClientAuthConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::bind_with_role_and_configs(
            local_addr,
            cert_path,
            key_path,
            event_tx,
            None,
            TlsClientConfig::default(),
            server_client_auth,
            TlsRole::ServerOnly,
            HandshakeAdmissionConfig::default(),
            TlsFlowConfig::default(),
        )
        .await
    }

    /// Bind a server-only TLS listener with explicit client/server TLS policy
    /// and inbound/outbound handshake admission.
    pub async fn bind_server_only_with_configs_and_handshake(
        local_addr: SocketAddr,
        cert_path: &Path,
        key_path: &Path,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        client_cfg: TlsClientConfig,
        server_client_auth: TlsServerClientAuthConfig,
        handshake_admission: HandshakeAdmissionConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::bind_with_role_and_configs(
            local_addr,
            cert_path,
            key_path,
            event_tx,
            None,
            client_cfg,
            server_client_auth,
            TlsRole::ServerOnly,
            handshake_admission,
            TlsFlowConfig::default(),
        )
        .await
    }

    /// Bind a bidirectional TLS transport with separately reserved data and
    /// lifecycle/control channels.
    #[allow(clippy::too_many_arguments)]
    pub async fn bind_with_configs_and_control_sender(
        local_addr: SocketAddr,
        cert_path: &Path,
        key_path: &Path,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        control_event_tx: mpsc::Sender<TransportEvent>,
        client_cfg: TlsClientConfig,
        server_client_auth: TlsServerClientAuthConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::bind_with_role_and_configs(
            local_addr,
            cert_path,
            key_path,
            event_tx,
            Some(control_event_tx),
            client_cfg,
            server_client_auth,
            TlsRole::ClientAndServer,
            HandshakeAdmissionConfig::default(),
            TlsFlowConfig::default(),
        )
        .await
    }

    /// Bind a server-only TLS transport with a reserved control sender.
    #[allow(clippy::too_many_arguments)]
    pub async fn bind_server_only_with_configs_handshake_and_control_sender(
        local_addr: SocketAddr,
        cert_path: &Path,
        key_path: &Path,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        control_event_tx: mpsc::Sender<TransportEvent>,
        client_cfg: TlsClientConfig,
        server_client_auth: TlsServerClientAuthConfig,
        handshake_admission: HandshakeAdmissionConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::bind_with_role_and_configs(
            local_addr,
            cert_path,
            key_path,
            event_tx,
            Some(control_event_tx),
            client_cfg,
            server_client_auth,
            TlsRole::ServerOnly,
            handshake_admission,
            TlsFlowConfig::default(),
        )
        .await
    }

    /// Create a listening TLS transport with explicit handshake and flow
    /// policies.
    ///
    /// `role` must be [`TlsRole::ServerOnly`] or [`TlsRole::ClientAndServer`];
    /// use [`TlsTransport::client_only_with_flow_config`] for a client-only
    /// transport. When `control_event_tx` is supplied, lifecycle events use
    /// that separately reserved lane.
    #[allow(clippy::too_many_arguments)]
    pub async fn bind_with_role_and_flow_config(
        local_addr: SocketAddr,
        cert_path: &Path,
        key_path: &Path,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        control_event_tx: Option<mpsc::Sender<TransportEvent>>,
        client_cfg: TlsClientConfig,
        server_client_auth: TlsServerClientAuthConfig,
        role: TlsRole,
        handshake_admission: HandshakeAdmissionConfig,
        flow: TlsFlowConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        if role == TlsRole::ClientOnly {
            return Err(Error::InvalidState(
                "a client-only TLS transport has no listener; use TlsTransport::client_only_with_flow_config".into(),
            ));
        }
        Self::bind_with_role_and_configs(
            local_addr,
            cert_path,
            key_path,
            event_tx,
            control_event_tx,
            client_cfg,
            server_client_auth,
            role,
            handshake_admission,
            flow,
        )
        .await
    }

    async fn bind_with_role_and_configs(
        local_addr: SocketAddr,
        cert_path: &Path,
        key_path: &Path,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        control_event_tx: Option<mpsc::Sender<TransportEvent>>,
        client_cfg: TlsClientConfig,
        server_client_auth: TlsServerClientAuthConfig,
        role: TlsRole,
        handshake_admission: HandshakeAdmissionConfig,
        mut flow: TlsFlowConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        let handshake_admission = handshake_admission.validate("TLS")?;
        flow.ingress_failures = Arc::default();
        let lifecycle = ConnectionLifecycleConfig::from_handshake(handshake_admission);
        // Server-side config (for incoming TLS connections).
        let server_config = build_server_config(cert_path, key_path, &server_client_auth, "TLS")?;
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        // Client-side config (for outgoing TLS dials).
        let connector = TlsConnector::from(Arc::new(build_client_config(&client_cfg)?));

        let (tx, rx) = if let Some(tx) = event_tx {
            (tx, mpsc::channel::<TransportEvent>(100).1)
        } else {
            mpsc::channel::<TransportEvent>(100)
        };
        let control_tx = control_event_tx.unwrap_or_else(|| tx.clone());

        // Bind the listener synchronously so we can report the
        // actually-allocated port back via `local_addr()`. (Important
        // for tests that bind on port 0 and need to know which
        // ephemeral port the OS picked.)
        let listener = TcpListener::bind(local_addr)
            .await
            .map_err(|e| Error::BindFailed(local_addr, e))?;
        let actual_addr = listener.local_addr().map_err(Error::LocalAddrFailed)?;
        info!(
            %actual_addr,
            client_auth_mode = ?server_client_auth.mode,
            "TLS transport listening"
        );

        let tasks = TransportTaskSet::new();
        let inbound_established = Arc::new(Semaphore::new(lifecycle.max_established_per_direction));
        let outbound_established =
            Arc::new(Semaphore::new(lifecycle.max_established_per_direction));
        let inbound_trust_context = next_trust_context();
        let outbound_trust_context = next_trust_context();
        let transport = Self {
            role,
            local_addr: actual_addr,
            acceptor: Some(acceptor),
            connector,
            connections: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            next_connection_generation: Arc::new(AtomicU64::new(1)),
            event_tx: Some(tx),
            control_event_tx: Some(control_tx),
            closed: Arc::new(AtomicBool::new(false)),
            tasks: tasks.clone(),
            close_gate: Arc::new(Mutex::new(())),
            handshake_admission,
            lifecycle,
            outbound_dials: OutboundDialCoordinator::new(
                handshake_admission.max_concurrent,
                lifecycle.max_pending_dials,
                lifecycle.failure_backoff,
            ),
            inbound_established: inbound_established.clone(),
            outbound_established,
            outbound_trust_context,
            flow,
        };

        let started = tasks
            .spawn(Self::accept_loop(
                listener,
                actual_addr,
                transport
                    .acceptor
                    .clone()
                    .expect("TLS listener mode must have an acceptor"),
                transport.connections.clone(),
                transport.next_connection_generation.clone(),
                transport.event_tx.clone().unwrap(),
                transport.control_event_tx.clone().unwrap(),
                Arc::downgrade(&tasks),
                handshake_admission,
                lifecycle,
                inbound_established,
                inbound_trust_context,
                transport.flow.clone(),
            ))
            .await;
        if started.is_none() {
            return Err(Error::TransportClosed);
        }

        Ok((transport, rx))
    }

    /// Create a TLS transport that only dials outbound TLS
    /// connections. This is the correct shape for a registered SIP UA
    /// behind an upstream proxy/B2BUA such as Asterisk: the peer owns
    /// the TLS server certificate, and this endpoint verifies it.
    ///
    /// `local_addr` is the logical SIP address used by upper layers for
    /// Via/Contact construction. No TCP listener is bound here, so the
    /// OS may choose a different ephemeral source port for each outbound
    /// connection. Responses and inbound requests from the peer are
    /// expected to arrive on the established TLS flow.
    pub async fn client_only(
        local_addr: SocketAddr,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        client_cfg: TlsClientConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::client_only_with_handshake_config(
            local_addr,
            event_tx,
            client_cfg,
            HandshakeAdmissionConfig::default(),
        )
        .await
    }

    /// Create a client-only transport with bounded, end-to-end outbound
    /// TCP/TLS establishment. The concurrency limit is global to this
    /// transport and same-destination dials are always single-flight.
    pub async fn client_only_with_handshake_config(
        local_addr: SocketAddr,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        client_cfg: TlsClientConfig,
        handshake_admission: HandshakeAdmissionConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::client_only_with_channels(
            local_addr,
            event_tx,
            None,
            client_cfg,
            handshake_admission,
            TlsFlowConfig::default(),
        )
        .await
    }

    /// Create a client-only TLS transport with a reserved control sender.
    pub async fn client_only_with_control_sender(
        local_addr: SocketAddr,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        control_event_tx: mpsc::Sender<TransportEvent>,
        client_cfg: TlsClientConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::client_only_with_channels(
            local_addr,
            event_tx,
            Some(control_event_tx),
            client_cfg,
            HandshakeAdmissionConfig::default(),
            TlsFlowConfig::default(),
        )
        .await
    }

    /// Create a client-only TLS transport with explicit handshake and flow
    /// policies. When `control_event_tx` is supplied, lifecycle events use
    /// that separately reserved lane.
    pub async fn client_only_with_flow_config(
        local_addr: SocketAddr,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        control_event_tx: Option<mpsc::Sender<TransportEvent>>,
        client_cfg: TlsClientConfig,
        handshake_admission: HandshakeAdmissionConfig,
        flow: TlsFlowConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        Self::client_only_with_channels(
            local_addr,
            event_tx,
            control_event_tx,
            client_cfg,
            handshake_admission,
            flow,
        )
        .await
    }

    /// Snapshot of the receive backpressure and ingress admission counters of
    /// this transport's [`TlsFlowConfig`]. The counters are shared with every
    /// transport configured from a clone of the same value.
    pub fn flow_stats(&self) -> TlsFlowStats {
        self.flow.stats()
    }

    /// Snapshot of bounded receive failures across this transport's flows.
    pub fn ingress_failure_stats(&self) -> IngressFailureStats {
        self.flow.ingress_failures.snapshot()
    }

    async fn client_only_with_channels(
        local_addr: SocketAddr,
        event_tx: Option<mpsc::Sender<TransportEvent>>,
        control_event_tx: Option<mpsc::Sender<TransportEvent>>,
        client_cfg: TlsClientConfig,
        handshake_admission: HandshakeAdmissionConfig,
        mut flow: TlsFlowConfig,
    ) -> Result<(Self, mpsc::Receiver<TransportEvent>)> {
        let handshake_admission = handshake_admission.validate("TLS")?;
        flow.ingress_failures = Arc::default();
        let lifecycle = ConnectionLifecycleConfig::from_handshake(handshake_admission);
        let connector = TlsConnector::from(Arc::new(build_client_config(&client_cfg)?));

        let (tx, rx) = if let Some(tx) = event_tx {
            (tx, mpsc::channel::<TransportEvent>(100).1)
        } else {
            mpsc::channel::<TransportEvent>(100)
        };
        let control_tx = control_event_tx.unwrap_or_else(|| tx.clone());

        info!(
            "TLS client-only transport configured with logical local address {}",
            local_addr
        );

        Ok((
            Self {
                role: TlsRole::ClientOnly,
                local_addr,
                acceptor: None,
                connector,
                connections: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
                next_connection_generation: Arc::new(AtomicU64::new(1)),
                event_tx: Some(tx),
                control_event_tx: Some(control_tx),
                closed: Arc::new(AtomicBool::new(false)),
                tasks: TransportTaskSet::new(),
                close_gate: Arc::new(Mutex::new(())),
                handshake_admission,
                lifecycle,
                outbound_dials: OutboundDialCoordinator::new(
                    handshake_admission.max_concurrent,
                    lifecycle.max_pending_dials,
                    lifecycle.failure_backoff,
                ),
                inbound_established: Arc::new(Semaphore::new(
                    lifecycle.max_established_per_direction,
                )),
                outbound_established: Arc::new(Semaphore::new(
                    lifecycle.max_established_per_direction,
                )),
                outbound_trust_context: next_trust_context(),
                flow,
            },
            rx,
        ))
    }

    /// Accept loop driving an already-bound `TcpListener`.
    async fn accept_loop(
        listener: TcpListener,
        addr: SocketAddr,
        acceptor: TlsAcceptor,
        connections: Arc<tokio::sync::Mutex<HashMap<TlsConnectionKey, TlsConnectionRecord>>>,
        next_connection_generation: Arc<AtomicU64>,
        event_tx: mpsc::Sender<TransportEvent>,
        control_event_tx: mpsc::Sender<TransportEvent>,
        weak_tasks: Weak<TransportTaskSet>,
        handshake_admission: HandshakeAdmissionConfig,
        lifecycle: ConnectionLifecycleConfig,
        established: Arc<Semaphore>,
        trust_context: u64,
        flow: TlsFlowConfig,
    ) {
        let semaphore = Arc::new(Semaphore::new(handshake_admission.max_concurrent));
        let mut consecutive_accept_errors = 0u32;
        loop {
            let permit = match semaphore.clone().acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => break,
            };
            match listener.accept().await {
                Ok((stream, remote_addr)) => {
                    consecutive_accept_errors = 0;
                    debug!("New TCP connection from {}", remote_addr);
                    flow.apply_socket_options(&stream);
                    let acceptor = acceptor.clone();
                    let flow = flow.clone();
                    let connections = connections.clone();
                    let event_tx = event_tx.clone();
                    let control_event_tx = control_event_tx.clone();
                    let next_connection_generation = next_connection_generation.clone();
                    let established = established.clone();
                    let local_addr = addr;
                    let weak_tasks_for_connection = weak_tasks.clone();
                    let Some(tasks) = weak_tasks.upgrade() else {
                        break;
                    };

                    let _ = tasks
                        .spawn(async move {
                            let registration_deadline =
                                tokio::time::Instant::now() + handshake_admission.timeout;
                            match tokio::time::timeout_at(
                                registration_deadline,
                                acceptor.accept(stream),
                            )
                            .await
                            {
                                Ok(Ok(tls_stream)) => {
                                    let established_permit = match established
                                        .clone()
                                        .try_acquire_owned()
                                    {
                                        Ok(permit) => permit,
                                        Err(_) => {
                                            flow.ingress_failures
                                                .record(IngressFailureReason::ConnectionLimit);
                                            warn!(
                                                source = %remote_addr,
                                                "TLS established inbound connection limit reached"
                                            );
                                            return;
                                        }
                                    };
                                    debug!("TLS handshake with {} successful", remote_addr);
                                    let connection_metadata = verified_peer_metadata(
                                        tls_stream.get_ref().1.peer_certificates(),
                                    );
                                    if weak_tasks_for_connection
                                        .upgrade()
                                        .is_none_or(|tasks| tasks.is_closing())
                                    {
                                        return;
                                    }
                                    Self::handle_connection(
                                        tls_stream,
                                        TlsConnectionKey::inbound(
                                            remote_addr,
                                            local_addr,
                                            trust_context,
                                        ),
                                        local_addr,
                                        connections,
                                        event_tx,
                                        control_event_tx,
                                        connection_metadata,
                                        weak_tasks_for_connection,
                                        next_connection_generation.fetch_add(1, Ordering::Relaxed),
                                        next_transport_flow_id(),
                                        None,
                                        lifecycle,
                                        established_permit,
                                        registration_deadline,
                                        Some(permit),
                                        flow,
                                    )
                                    .await;
                                }
                                Ok(Err(error)) => {
                                    drop(permit);
                                    flow.ingress_failures
                                        .record(IngressFailureReason::HandshakeFailed);
                                    // Warn, not error: a failed inbound
                                    // handshake is recoverable and usually
                                    // benign (misconfigured peer, expired
                                    // cert, port probe). The accept loop
                                    // resumes on the next iteration. Real
                                    // operators still see this at default
                                    // log levels; CI test output doesn't
                                    // look like a regression.
                                    warn!(
                                        destination = %remote_addr,
                                        error_class = tls_runtime_failure_class(&error),
                                        "TLS handshake failed"
                                    );
                                }
                                Err(_) => {
                                    drop(permit);
                                    flow.ingress_failures
                                        .record(IngressFailureReason::HandshakeTimeout);
                                    warn!(
                                        destination = %remote_addr,
                                        timeout_ms = handshake_admission.timeout.as_millis(),
                                        "TLS handshake timed out"
                                    );
                                }
                            }
                        })
                        .await;
                }
                Err(e) => {
                    drop(permit);
                    consecutive_accept_errors = consecutive_accept_errors.saturating_add(1);
                    let delay = tls_accept_error_backoff(consecutive_accept_errors);
                    error!(
                        error = %e,
                        retry_delay_ms = delay.as_millis(),
                        "Failed to accept TCP connection; listener remains active"
                    );
                    let _ = send_control_event(
                        &control_event_tx,
                        TransportEvent::Error {
                            error: format!("TLS accept error: {e}"),
                        },
                    )
                    .await;
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    /// Handle a TLS connection (server- or client-side). Generic over
    /// the stream type so the same read-loop / write-channel plumbing
    /// services both `tokio_rustls::server::TlsStream` (inbound) and
    /// `tokio_rustls::client::TlsStream` (outbound).
    async fn handle_connection<S>(
        tls_stream: S,
        key: TlsConnectionKey,
        local_addr: SocketAddr,
        connections: Arc<tokio::sync::Mutex<HashMap<TlsConnectionKey, TlsConnectionRecord>>>,
        event_tx: mpsc::Sender<TransportEvent>,
        control_event_tx: mpsc::Sender<TransportEvent>,
        connection_metadata: Option<TransportConnectionMetadata>,
        weak_tasks: Weak<TransportTaskSet>,
        generation: u64,
        flow_id: TransportFlowId,
        registered: Option<tokio::sync::oneshot::Sender<()>>,
        lifecycle: ConnectionLifecycleConfig,
        _established_permit: OwnedSemaphorePermit,
        registration_deadline: tokio::time::Instant,
        handshake_permit: Option<OwnedSemaphorePermit>,
        flow: TlsFlowConfig,
    ) where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let remote_addr = key.remote_addr;
        let (mut reader, mut writer) = tokio::io::split(tls_stream);
        let (tx, mut rx) = mpsc::channel::<Bytes>(lifecycle.writer_queue_capacity);
        let (activity_tx, mut activity_rx) = watch::channel(tokio::time::Instant::now());
        let (writer_done_tx, mut writer_done_rx) = watch::channel(false);

        let Some(tasks) = weak_tasks.upgrade() else {
            return;
        };
        let writer_activity = activity_tx.clone();
        let write_task = tokio::time::timeout_at(
            registration_deadline,
            tasks.spawn(async move {
                while let Some(data) = rx.recv().await {
                    let write = async {
                        writer.write_all(&data).await?;
                        writer.flush().await
                    };
                    match tokio::time::timeout(lifecycle.write_timeout, write).await {
                        Ok(Ok(())) => {
                            writer_activity.send_replace(tokio::time::Instant::now());
                        }
                        Ok(Err(e)) => {
                            error!("Failed to write to TLS stream: {}", e);
                            break;
                        }
                        Err(_) => {
                            warn!(destination = %remote_addr, "TLS write timed out");
                            break;
                        }
                    }
                }
                writer_done_tx.send_replace(true);
            }),
        )
        .await;
        let Some(write_task) = (match write_task {
            Ok(task) => task,
            Err(_) => {
                flow.ingress_failures
                    .record(IngressFailureReason::HandshakeTimeout);
                warn!(destination = %remote_addr, "TLS writer registration timed out");
                return;
            }
        }) else {
            return;
        };
        let write_task = AbortTaskOnDrop(write_task);

        let mut connections_guard =
            match tokio::time::timeout_at(registration_deadline, connections.lock()).await {
                Ok(connections) => connections,
                Err(_) => {
                    flow.ingress_failures
                        .record(IngressFailureReason::HandshakeTimeout);
                    warn!(destination = %remote_addr, "TLS connection registration timed out");
                    return;
                }
            };
        connections_guard.insert(
            key.clone(),
            TlsConnectionRecord {
                generation,
                flow_id,
                sender: tx.clone(),
            },
        );
        drop(connections_guard);
        if let Some(registered) = registered {
            let _ = registered.send(());
        }
        drop(handshake_permit);
        drop(tasks);

        // Buffered read loop with RFC 3261 §18.3 Content-Length framing,
        // plus RFC 5626 §3.5.1 keep-alive frame detection at buffer
        // offset 0. TLS records can split a single SIP message across
        // reads (or bundle several into one), so we accumulate into a
        // `BytesMut` and pull frames off the front.
        let mut buffer = BytesMut::with_capacity(8192);
        let mut pending = PendingFrameRead::default();
        let mut tmp = vec![0u8; 8192];
        let tx_for_pong = tx.clone();
        let established_at = tokio::time::Instant::now();
        let ingress_context = TlsIngressContext {
            source: remote_addr,
            destination: local_addr,
            flow_id,
            connection_metadata: connection_metadata.as_ref(),
            fully_decoded: true,
        };
        'connection: loop {
            let deadline = lifecycle.next_deadline(*activity_rx.borrow(), established_at);
            let read_size = stream_read_size(buffer.len(), flow.max_message_bytes, tmp.len());
            pending.resume();
            let read = tokio::select! {
                biased;
                _ = writer_done_rx.changed() => break 'connection,
                _ = pending.expire(flow.pending_read_timeout) => {
                    flow.ingress_failures.record(IngressFailureReason::PendingReadTimeout);
                    break 'connection;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    flow.ingress_failures.record(IngressFailureReason::ConnectionExpired);
                    debug!(destination = %remote_addr, "TLS connection lifecycle deadline reached");
                    break 'connection;
                }
                read = reader.read(&mut tmp[..read_size]) => Some(read),
                changed = activity_rx.changed() => {
                    if changed.is_err() {
                        break 'connection;
                    }
                    None
                }
            };
            let Some(read) = read else {
                continue;
            };
            match read {
                Ok(0) => {
                    if !buffer.is_empty() {
                        flow.ingress_failures
                            .record(IngressFailureReason::IncompleteFrame);
                    }
                    break;
                }
                Ok(n) => {
                    activity_tx.send_replace(tokio::time::Instant::now());
                    pending.mark_read();
                    buffer.extend_from_slice(&tmp[..n]);
                    // Drain all complete frames (keep-alive or SIP).
                    // RFC 5626 frames are only recognised at offset 0;
                    // `try_consume_keepalive_frame` strips them, then we
                    // fall through to `try_parse_one` for stacked SIP
                    // messages.
                    loop {
                        match try_consume_keepalive_frame(&mut buffer) {
                            Some(KeepAliveFrame::Pong) => {
                                pending.advance(buffer.len());
                                if !send_control_event(
                                    &control_event_tx,
                                    TransportEvent::KeepAlivePongReceived {
                                        source: remote_addr,
                                        destination: local_addr,
                                        flow_id: Some(flow_id),
                                    },
                                )
                                .await
                                {
                                    break 'connection;
                                }
                                continue;
                            }
                            Some(KeepAliveFrame::Ping) => {
                                pending.advance(buffer.len());
                                // RFC 5626 §3.5.1: reply with CRLF pong.
                                if tx_for_pong.try_send(Bytes::from_static(b"\r\n")).is_err() {
                                    warn!(
                                        destination = %remote_addr,
                                        "TLS keepalive reply queue is unavailable"
                                    );
                                    break 'connection;
                                }
                                continue;
                            }
                            None => {}
                        }
                        if buffer.as_ref() == b"\r" {
                            break;
                        }
                        match try_parse_tls_frame(
                            &mut buffer,
                            flow.max_message_bytes,
                            &flow.ingress_failures,
                        ) {
                            Ok(Some(TlsFrame::MalformedRequest(request))) => {
                                pending.advance(buffer.len());
                                let message = rvoip_sip_core::Message::Request(request.clone());
                                let recovered_context = TlsIngressContext {
                                    fully_decoded: false,
                                    ..ingress_context
                                };
                                if flow
                                    .admit_ingress(&message, &recovered_context, &tx_for_pong)
                                    .is_none()
                                {
                                    continue;
                                }
                                // Best effort: a 400 is never worth stalling reads.
                                if event_tx
                                    .try_send(TransportEvent::MalformedRequest {
                                        request,
                                        source: remote_addr,
                                        destination: local_addr,
                                        transport_type: TransportType::Tls,
                                        flow_id: Some(flow_id),
                                    })
                                    .is_err()
                                {
                                    debug!(
                                        source = %remote_addr,
                                        "Dropping 400 for a malformed TLS request"
                                    );
                                }
                            }
                            Ok(Some(TlsFrame::Message(message, raw_bytes))) => {
                                pending.advance(buffer.len());
                                let Some(message_flow_id) = flow.admit_parsed_ingress(
                                    &message,
                                    &ingress_context,
                                    &tx_for_pong,
                                ) else {
                                    continue;
                                };
                                if !enqueue_tls_receive(
                                    &event_tx,
                                    TransportEvent::MessageReceived {
                                        message,
                                        source: remote_addr,
                                        destination: local_addr,
                                        transport_type: TransportType::Tls,
                                        flow_id: Some(message_flow_id),
                                        raw_bytes: Some(raw_bytes),
                                        timing: None,
                                        connection_metadata: connection_metadata.clone(),
                                    },
                                    &mut writer_done_rx,
                                    &mut activity_rx,
                                    lifecycle,
                                    established_at,
                                    &flow,
                                )
                                .await
                                {
                                    debug!(
                                        source = %remote_addr,
                                        "TLS receive delivery ended with its consumer or connection lifecycle"
                                    );
                                    break 'connection;
                                }
                            }
                            Ok(None) => break,
                            Err(_) => break 'connection,
                        }
                    }
                }
                Err(e) => {
                    if !buffer.is_empty() {
                        flow.ingress_failures
                            .record(IngressFailureReason::IncompleteFrame);
                    }
                    // `UnexpectedEof` is the normal close shape when
                    // the peer hangs up (RFC 8446 §6.1 close_notify
                    // followed by TCP FIN, or just TCP FIN against a
                    // long-running listener). Log at debug so a clean
                    // BYE → connection-close sequence doesn't look
                    // like a transport failure. Anything else
                    // (handshake-after-hello errors, broken pipe with
                    // unflushed records, etc.) stays ERROR.
                    if e.kind() == std::io::ErrorKind::UnexpectedEof {
                        debug!("TLS stream closed by peer ({})", remote_addr);
                    } else {
                        error!("Failed to read from TLS stream: {}", e);
                    }
                    break;
                }
            }
        }

        drop(buffer);
        write_task.abort();

        {
            let mut connections_guard = connections.lock().await;
            remove_tls_connection_if_generation(&mut connections_guard, &key, generation);
        }
        let _ = send_control_event(
            &control_event_tx,
            TransportEvent::ConnectionClosed {
                remote_addr,
                transport_type: TransportType::Tls,
                flow_id: Some(flow_id),
            },
        )
        .await;

        debug!("TLS connection closed: {}", remote_addr);
    }

    /// Send data to a specific remote address. Auto-dials if no
    /// connection exists yet. Request sends supply SNI from the next-hop
    /// URI host; response/raw sends fall back to destination-address SNI.
    async fn send_to_addr(
        &self,
        data: Bytes,
        addr: SocketAddr,
        server_name: Option<ServerName<'static>>,
        prefer_inbound: bool,
        exact_flow: Option<TransportFlowId>,
    ) -> Result<TransportFlowId> {
        if let Some(flow_id) = exact_flow {
            let sender = {
                let connections =
                    tokio::time::timeout(self.handshake_admission.timeout, self.connections.lock())
                        .await
                        .map_err(|_| Error::ConnectionTimeout(addr))?;
                connections
                    .iter()
                    .find(|(key, record)| {
                        key.remote_addr == addr
                            && record.flow_id == flow_id
                            && !record.sender.is_closed()
                    })
                    .map(|(_, record)| record.sender.clone())
            }
            .ok_or_else(|| {
                Error::InvalidState(format!(
                    "TLS flow {} is not active for {}",
                    flow_id.as_u64(),
                    addr
                ))
            })?;
            enqueue_tls_write(&sender, data, self.lifecycle.write_timeout).await?;
            return Ok(flow_id);
        }
        let server_name = server_name.unwrap_or_else(|| ip_to_server_name(addr));
        let outbound_key =
            TlsConnectionKey::outbound(addr, &server_name, self.outbound_trust_context);
        let existing = {
            let connections =
                tokio::time::timeout(self.handshake_admission.timeout, self.connections.lock())
                    .await
                    .map_err(|_| Error::ConnectionTimeout(addr))?;
            let sender = select_tls_sender(&connections, &outbound_key, prefer_inbound)?;
            sender.and_then(|sender| {
                connections
                    .values()
                    .find(|record| record.sender.same_channel(&sender))
                    .map(|record| (sender, record.flow_id))
            })
        };
        if let Some((sender, flow_id)) = existing {
            match enqueue_tls_write(&sender, data.clone(), self.lifecycle.write_timeout).await {
                Ok(()) => return Ok(flow_id),
                // The pooled flow closed: dial a replacement below.
                Err(Error::TransportClosed) => {}
                Err(error) => return Err(error),
            }
        }

        if self.role == TlsRole::ServerOnly {
            return Err(Error::InvalidState(format!(
                "TLS server-only transport has no existing connection to {}; outbound auto-dial is disabled",
                addr
            )));
        }

        // Auto-dial.
        self.connect_with_server_name(addr, server_name).await?;

        let (sender, flow_id) = {
            let connections =
                tokio::time::timeout(self.handshake_admission.timeout, self.connections.lock())
                    .await
                    .map_err(|_| Error::ConnectionTimeout(addr))?;
            let record = connections.get(&outbound_key).ok_or_else(|| {
                Error::Other(format!(
                    "TLS auto-dial succeeded but no connection registered for {}",
                    addr
                ))
            })?;
            (record.sender.clone(), record.flow_id)
        };
        enqueue_tls_write(&sender, data, self.lifecycle.write_timeout).await?;
        Ok(flow_id)
    }

    /// Connect to a remote address. The SNI `ServerName` is derived
    /// from `remote_addr` — IP literal for IP destinations, falls back
    /// to "localhost" for the loopback IP (so default rustls hostname
    /// validation still works against test certs that include
    /// "localhost"). For hostname-based SNI use
    /// [`TlsTransport::connect_with_server_name`].
    pub async fn connect(&self, remote_addr: SocketAddr) -> Result<()> {
        let server_name = ip_to_server_name(remote_addr);
        self.connect_with_server_name(remote_addr, server_name)
            .await
    }

    /// Connect to a remote address with an explicit SNI server name.
    /// Prefer this over `connect` when the caller knows the URI's
    /// host (e.g. `sips:alice@sip.example.com` → `"sip.example.com"`).
    pub async fn connect_with_server_name(
        &self,
        remote_addr: SocketAddr,
        server_name: ServerName<'static>,
    ) -> Result<()> {
        if self.is_closed() {
            return Err(Error::TransportClosed);
        }
        let deadline = tokio::time::Instant::now() + self.handshake_admission.timeout;

        let key =
            TlsConnectionKey::outbound(remote_addr, &server_name, self.outbound_trust_context);
        {
            let mut connections = tokio::time::timeout_at(deadline, self.connections.lock())
                .await
                .map_err(|_| Error::ConnectionTimeout(remote_addr))?;
            if connections
                .get(&key)
                .is_some_and(|record| !record.sender.is_closed())
            {
                return Ok(());
            }
            connections.remove(&key);
        }

        let (sni_present, sni_len) = sni_diagnostic_metadata(&server_name);
        debug!(
            destination = %remote_addr,
            sni_present,
            sni_len,
            "TLS dial"
        );

        let connector = self.connector.clone();
        let connections = self.connections.clone();
        let event_tx = self
            .event_tx
            .clone()
            .ok_or_else(|| Error::TlsHandshakeFailed("TLS transport has no event sender".into()))?;
        let control_event_tx = self.control_event_tx.clone().ok_or_else(|| {
            Error::TlsHandshakeFailed("TLS transport has no control event sender".into())
        })?;
        let local_addr = self.local_addr;
        let coordinator = self.outbound_dials.clone();
        let lifecycle = self.lifecycle;
        let flow = self.flow.clone();
        let next_generation = self.next_connection_generation.clone();
        let managed_tasks = self.tasks.clone();
        let connection_tasks = self.tasks.clone();
        let outbound_established = self.outbound_established.clone();

        match coordinator.begin(key.clone())? {
            DialAdmission::Follower { outcome, .. } => {
                OutboundDialCoordinator::<TlsConnectionKey>::wait(outcome, deadline, remote_addr)
                    .await?;
                let connections = tokio::time::timeout_at(deadline, self.connections.lock())
                    .await
                    .map_err(|_| Error::ConnectionTimeout(remote_addr))?;
                if connections
                    .get(&key)
                    .is_some_and(|record| !record.sender.is_closed())
                {
                    Ok(())
                } else {
                    Err(Error::TransportClosed)
                }
            }
            DialAdmission::Leader {
                key,
                flight,
                _pending,
                cancellation,
            } => {
                let coordinator_for_task = coordinator.clone();
                let pending_permit = _pending;
                managed_tasks
                    .run(async move {
                        let mut cancellation = cancellation;
                        let _pending_permit = pending_permit;
                        let result = async {
                            let _handshake = coordinator_for_task
                                .acquire_handshake(deadline, remote_addr)
                                .await?;
                            {
                                let mut connections =
                                    tokio::time::timeout_at(deadline, connections.lock())
                                        .await
                                        .map_err(|_| Error::ConnectionTimeout(remote_addr))?;
                                if connections
                                    .get(&key)
                                    .is_some_and(|record| !record.sender.is_closed())
                                {
                                    return Ok(());
                                }
                                connections.remove(&key);
                            }

                            let established_permit = outbound_established
                                .try_acquire_owned()
                                .map_err(|_| Error::ConnectionPoolExhausted)?;
                            let tls_stream = tokio::time::timeout_at(deadline, async {
                                let tcp_stream = connect_stream_from(
                                    remote_addr,
                                    flow.outbound_source(local_addr),
                                )
                                .await
                                .map_err(|e| Error::ConnectFailed(remote_addr, e))?;
                                flow.apply_socket_options(&tcp_stream);
                                connector
                                    .connect(server_name, tcp_stream)
                                    .await
                                    .map_err(|error| {
                                        classify_tls_runtime_error(
                                            error,
                                            format!(
                                                "TLS client handshake failed for {remote_addr}"
                                            ),
                                        )
                                    })
                            })
                            .await
                            .map_err(|_| Error::ConnectionTimeout(remote_addr))??;
                            if connection_tasks.is_closing() {
                                return Err(Error::TransportClosed);
                            }
                            info!("TLS handshake to {} succeeded", remote_addr);

                            let generation = next_generation.fetch_add(1, Ordering::Relaxed);
                            let (registered_tx, registered_rx) = tokio::sync::oneshot::channel();
                            let weak_tasks = Arc::downgrade(&connection_tasks);
                            let connection_task = tokio::time::timeout_at(
                                deadline,
                                connection_tasks.spawn(Self::handle_connection(
                                    tls_stream,
                                    key.clone(),
                                    local_addr,
                                    connections,
                                    event_tx,
                                    control_event_tx,
                                    None,
                                    weak_tasks,
                                    generation,
                                    next_transport_flow_id(),
                                    Some(registered_tx),
                                    lifecycle,
                                    established_permit,
                                    deadline,
                                    None,
                                    flow,
                                )),
                            )
                            .await
                            .map_err(|_| Error::ConnectionTimeout(remote_addr))?
                            .ok_or(Error::TransportClosed)?;
                            match tokio::time::timeout_at(deadline, registered_rx).await {
                                Ok(Ok(())) => Ok(()),
                                Ok(Err(_)) => {
                                    connection_task.abort();
                                    Err(Error::TransportClosed)
                                }
                                Err(_) => {
                                    connection_task.abort();
                                    Err(Error::ConnectionTimeout(remote_addr))
                                }
                            }
                        }
                        .await;
                        coordinator_for_task.complete(&key, &flight, &result, &mut cancellation);
                        result
                    })
                    .await
            }
        }
    }
}

fn select_tls_sender(
    connections: &HashMap<TlsConnectionKey, TlsConnectionRecord>,
    outbound_key: &TlsConnectionKey,
    prefer_inbound: bool,
) -> Result<Option<mpsc::Sender<Bytes>>> {
    if prefer_inbound {
        if let Some(record) = connections.iter().find_map(|(key, record)| {
            (key.remote_addr == outbound_key.remote_addr
                && key.direction == ConnectionDirection::Inbound
                && !record.sender.is_closed())
            .then_some(record)
        }) {
            return Ok(Some(record.sender.clone()));
        }

        // Client-only/RFC 5626 flows may receive requests over a DNS-SNI
        // authenticated outbound connection. A response has no Request-URI
        // authority, so reuse that flow only when it is unambiguous.
        let mut outbound = connections.iter().filter(|(key, record)| {
            key.remote_addr == outbound_key.remote_addr
                && key.direction == ConnectionDirection::Outbound
                && !record.sender.is_closed()
        });
        let first = outbound.next().map(|(_, record)| record.sender.clone());
        if outbound.next().is_some() {
            return Err(Error::InvalidState(format!(
                "Multiple authenticated TLS flows exist for {}; an explicit authority is required",
                outbound_key.remote_addr
            )));
        }
        if first.is_some() {
            return Ok(first);
        }
    }
    Ok(connections
        .get(outbound_key)
        .filter(|record| !record.sender.is_closed())
        .map(|record| record.sender.clone()))
}

fn normalized_server_name(server_name: &ServerName<'_>) -> String {
    match server_name {
        ServerName::DnsName(name) => name.as_ref().trim_end_matches('.').to_ascii_lowercase(),
        ServerName::IpAddress(address) => std::net::IpAddr::from(address.clone()).to_string(),
        _ => "unsupported-server-name".to_string(),
    }
}

fn server_name_for_transport_authority(
    authority: &TransportAuthority,
) -> Result<ServerName<'static>> {
    match authority {
        TransportAuthority::Dns(domain) => ServerName::try_from(domain.clone())
            .map_err(|_| Error::InvalidAddress("invalid TLS authority".into())),
        TransportAuthority::Ip(address) => Ok((*address).into()),
    }
}

fn sni_diagnostic_metadata(server_name: &ServerName<'_>) -> (bool, usize) {
    match server_name {
        ServerName::DnsName(name) => (true, name.as_ref().len()),
        ServerName::IpAddress(_) => (false, 0),
        _ => (false, 0),
    }
}

pub(crate) fn tls_runtime_failure_class(error: &std::io::Error) -> &'static str {
    let certificate_failure = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<rustls::Error>())
        .is_some_and(|error| {
            matches!(
                error,
                rustls::Error::InvalidCertificate(_)
                    | rustls::Error::InvalidCertRevocationList(_)
                    | rustls::Error::NoCertificatesPresented
                    | rustls::Error::AlertReceived(
                        rustls::AlertDescription::NoCertificate
                            | rustls::AlertDescription::BadCertificate
                            | rustls::AlertDescription::UnsupportedCertificate
                            | rustls::AlertDescription::CertificateRevoked
                            | rustls::AlertDescription::CertificateExpired
                            | rustls::AlertDescription::CertificateUnknown
                            | rustls::AlertDescription::UnknownCA
                            | rustls::AlertDescription::BadCertificateStatusResponse
                            | rustls::AlertDescription::BadCertificateHashValue
                            | rustls::AlertDescription::CertificateRequired
                    )
            )
        });
    if certificate_failure {
        "tls_certificate_failed"
    } else {
        "tls_handshake_failed"
    }
}

pub(crate) fn classify_tls_runtime_error(error: std::io::Error, context: String) -> Error {
    if tls_runtime_failure_class(&error) == "tls_certificate_failed" {
        Error::TlsCertificateError(context)
    } else {
        Error::TlsHandshakeFailed(context)
    }
}

#[async_trait]
impl Transport for TlsTransport {
    fn ingress_failure_stats(&self) -> Option<IngressFailureStats> {
        Some(TlsTransport::ingress_failure_stats(self))
    }

    async fn send_message(
        &self,
        message: rvoip_sip_core::Message,
        destination: SocketAddr,
    ) -> Result<()> {
        let route = match &message {
            rvoip_sip_core::Message::Request(request) => TransportRoute::new(destination)
                .with_transport_type(TransportType::Tls)
                .with_authority(transport_authority_for_request(request)?),
            rvoip_sip_core::Message::Response(_) => {
                TransportRoute::new(destination).with_transport_type(TransportType::Tls)
            }
        };
        self.send_message_via(message, route).await
    }

    async fn send_message_via(
        &self,
        message: rvoip_sip_core::Message,
        route: TransportRoute,
    ) -> Result<()> {
        self.send_message_on_route(message, route).await.map(|_| ())
    }

    async fn prepare_message_route(
        &self,
        message: &rvoip_sip_core::Message,
        mut route: TransportRoute,
    ) -> Result<TransportRoute> {
        validate_typed_outbound_message(message)?;
        route.transport_type = Some(TransportType::Tls);
        if route.flow_id.is_some() {
            route.flow_id = self.resolve_flow_id_for_route(&route).await;
            return route.flow_id.map(|_| route).ok_or(Error::TransportClosed);
        }
        if matches!(message, rvoip_sip_core::Message::Response(_)) {
            return Err(Error::InvalidState(
                "TLS responses require the exact ingress flow".into(),
            ));
        }
        let authority = route.authority.as_ref().ok_or_else(|| {
            Error::InvalidState("TLS requests require an authenticated next-hop authority".into())
        })?;
        let server_name = server_name_for_transport_authority(authority)?;
        self.connect_with_server_name(route.destination, server_name)
            .await?;
        route.flow_id = self.resolve_flow_id_for_route(&route).await;
        route.flow_id.map(|_| route).ok_or(Error::TransportClosed)
    }

    async fn send_message_on_route(
        &self,
        message: rvoip_sip_core::Message,
        mut route: TransportRoute,
    ) -> Result<TransportRoute> {
        validate_typed_outbound_message(&message)?;
        // `Message::to_bytes` produces wire-format SIP (header CRLFs +
        // trailing CRLF separator + body) — required by RFC 3261 §7.2.
        // `to_string()` is for display/debug only and omits the final
        // separator, which then breaks Content-Length framing on the
        // peer's read side.
        let destination = route.destination;
        let is_response = matches!(message, rvoip_sip_core::Message::Response(_));
        if is_response && route.flow_id.is_none() {
            return Err(Error::InvalidState(
                "TLS responses require the exact ingress flow".into(),
            ));
        }
        let server_name = match route.authority.as_ref() {
            Some(authority) => Some(server_name_for_transport_authority(authority)?),
            None if is_response => None,
            None => {
                return Err(Error::InvalidState(
                    "TLS requests require an authenticated next-hop authority".into(),
                ))
            }
        };
        let bytes = message.to_bytes();
        let flow_id = self
            .send_to_addr(bytes.into(), destination, server_name, false, route.flow_id)
            .await?;
        route.transport_type = Some(TransportType::Tls);
        route.flow_id = Some(flow_id);
        Ok(route)
    }

    fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.local_addr)
    }

    async fn close(&self) -> Result<()> {
        let _close_guard = self.close_gate.lock().await;
        let already_closed = self.closed.swap(true, Ordering::SeqCst);
        self.outbound_dials.close();
        self.inbound_established.close();
        self.outbound_established.close();
        self.tasks.close().await;
        self.connections.lock().await.clear();
        if !already_closed {
            if let (Some(control_event_tx), Some(event_tx)) =
                (self.control_event_tx.as_ref(), self.event_tx.as_ref())
            {
                if !control_event_tx.same_channel(event_tx) {
                    let _ = send_control_event(control_event_tx, TransportEvent::Closed).await;
                }
            }
        }
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn supports_tls(&self) -> bool {
        true
    }

    fn has_connection_to(&self, remote_addr: SocketAddr) -> bool {
        // `try_lock` so this is non-blocking — the multiplexer may call
        // it from inside its own dispatch path. A momentary lock-busy
        // is acceptable to report `false` (the multiplexer will fall
        // through to its default transport).
        match self.connections.try_lock() {
            Ok(guard) => guard
                .iter()
                .any(|(key, record)| key.remote_addr == remote_addr && !record.sender.is_closed()),
            Err(_) => false,
        }
    }

    fn flow_id_for_route(&self, route: &TransportRoute) -> Option<TransportFlowId> {
        let connections = self.connections.try_lock().ok()?;
        if let Some(flow_id) = route.flow_id {
            return connections
                .iter()
                .any(|(key, record)| {
                    key.remote_addr == route.destination
                        && record.flow_id == flow_id
                        && !record.sender.is_closed()
                })
                .then_some(flow_id);
        }
        if let Some(authority) = route.authority.as_ref() {
            let server_name = server_name_for_transport_authority(authority).ok()?;
            let key = TlsConnectionKey::outbound(
                route.destination,
                &server_name,
                self.outbound_trust_context,
            );
            return connections
                .get(&key)
                .filter(|record| !record.sender.is_closed())
                .map(|record| record.flow_id);
        }
        let mut matches = connections.iter().filter(|(key, record)| {
            key.remote_addr == route.destination && !record.sender.is_closed()
        });
        let first = matches.next().map(|(_, record)| record.flow_id)?;
        matches.next().is_none().then_some(first)
    }

    async fn resolve_flow_id_for_route(&self, route: &TransportRoute) -> Option<TransportFlowId> {
        let connections = self.connections.lock().await;
        if let Some(flow_id) = route.flow_id {
            return connections
                .iter()
                .any(|(key, record)| {
                    key.remote_addr == route.destination
                        && record.flow_id == flow_id
                        && !record.sender.is_closed()
                })
                .then_some(flow_id);
        }
        if let Some(authority) = route.authority.as_ref() {
            let server_name = server_name_for_transport_authority(authority).ok()?;
            let key = TlsConnectionKey::outbound(
                route.destination,
                &server_name,
                self.outbound_trust_context,
            );
            return connections
                .get(&key)
                .filter(|record| !record.sender.is_closed())
                .map(|record| record.flow_id);
        }
        let mut matches = connections.iter().filter(|(key, record)| {
            key.remote_addr == route.destination && !record.sender.is_closed()
        });
        let first = matches.next().map(|(_, record)| record.flow_id)?;
        matches.next().is_none().then_some(first)
    }

    async fn send_raw(&self, destination: SocketAddr, data: Bytes) -> Result<()> {
        self.send_raw_via(TransportRoute::new(destination), data)
            .await
    }

    async fn send_raw_via(&self, route: TransportRoute, data: Bytes) -> Result<()> {
        if self.is_closed() {
            return Err(Error::TransportClosed);
        }
        let Some(flow_id) = route.flow_id else {
            return Err(Error::InvalidState(
                "TLS raw flow traffic requires an exact flow ID".into(),
            ));
        };
        self.send_to_addr(data, route.destination, None, false, Some(flow_id))
            .await
            .map(|_| ())
    }

    async fn send_message_raw(&self, bytes: Bytes, destination: SocketAddr) -> Result<()> {
        self.send_message_raw_via(bytes, TransportRoute::new(destination))
            .await
    }

    async fn send_message_raw_via(&self, bytes: Bytes, route: TransportRoute) -> Result<()> {
        if self.is_closed() {
            return Err(Error::TransportClosed);
        }
        if let Some(flow_id) = route.flow_id {
            return self
                .send_to_addr(bytes, route.destination, None, false, Some(flow_id))
                .await
                .map(|_| ());
        }
        let authority = route.authority.as_ref().ok_or_else(|| {
            Error::InvalidState(
                "raw TLS requests require an authority; raw responses require a flow ID".into(),
            )
        })?;
        let server_name = server_name_for_transport_authority(authority)?;
        self.send_to_addr(bytes, route.destination, Some(server_name), false, None)
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod auth_boundary_tests {
    use super::*;
    use rvoip_sip_core::builder::{SimpleRequestBuilder, SimpleResponseBuilder};
    use rvoip_sip_core::types::headers::{HeaderName, HeaderValue, TypedHeader};
    use rvoip_sip_core::{CallId, Message, Method, Request, Response, StatusCode, Uri};
    use std::time::Duration;

    fn receive_lifecycle() -> ConnectionLifecycleConfig {
        ConnectionLifecycleConfig::from_handshake(HandshakeAdmissionConfig::new(
            Duration::from_secs(1),
            1,
        ))
    }

    fn close_policy() -> TlsFlowConfig {
        TlsFlowConfig::default().with_receive_backpressure(TlsReceiveBackpressurePolicy::Close)
    }

    /// Both policies must behave identically until the consumer has been
    /// stalled past the shorter (close) bound.
    fn both_policies() -> [TlsFlowConfig; 2] {
        [close_policy(), TlsFlowConfig::default()]
    }

    #[test]
    fn tls_flow_config_defaults_pause_with_nodelay_and_no_hook() {
        let flow = TlsFlowConfig::default();
        assert_eq!(
            flow.receive_backpressure,
            TlsReceiveBackpressurePolicy::Pause
        );
        assert_eq!(flow.receive_pause_max, Duration::from_secs(600));
        assert!(flow.tcp_nodelay);
        assert!(flow.ingress_admission.is_none());
        assert!(!flow.bind_outbound_to_local_ip);
        assert_eq!(
            flow.max_message_bytes,
            crate::DEFAULT_MAX_STREAM_MESSAGE_BYTES
        );
        assert_eq!(
            TlsFlowConfig::default()
                .with_max_message_bytes(4096)
                .max_message_bytes,
            4096
        );
        assert_eq!(flow.stats(), TlsFlowStats::default());

        let lifecycle =
            ConnectionLifecycleConfig::from_handshake(HandshakeAdmissionConfig::default());
        assert_eq!(
            flow.receive_backpressure_max(lifecycle),
            Duration::from_secs(600)
        );
        assert_eq!(
            close_policy().receive_backpressure_max(lifecycle),
            Duration::from_secs(1)
        );
        let short = ConnectionLifecycleConfig::from_handshake(HandshakeAdmissionConfig::new(
            Duration::from_millis(200),
            1,
        ));
        assert_eq!(
            close_policy().receive_backpressure_max(short),
            Duration::from_millis(200)
        );

        let configured = TlsFlowConfig::default()
            .with_receive_pause_max(Duration::from_secs(5))
            .with_tcp_nodelay(false)
            .with_ingress_admission(IngressAdmissionHook::new(|_, _| IngressVerdict::Pass));
        assert_eq!(configured.receive_pause_max, Duration::from_secs(5));
        assert!(!configured.tcp_nodelay);
        assert!(configured.ingress_admission.is_some());
        assert!(format!("{configured:?}").contains("IngressAdmissionHook(..)"));

        // Clones share one set of counters, so an application can keep a
        // clone of the configuration it handed to its transports.
        let clone = flow.clone();
        clone
            .counters
            .ingress_absorbed
            .fetch_add(1, Ordering::Relaxed);
        assert_eq!(flow.stats().ingress_absorbed, 1);
    }

    #[tokio::test]
    async fn tls_flow_socket_options_follow_tcp_nodelay() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        for enabled in [true, false] {
            let stream = TcpStream::connect(address).await.unwrap();
            let (_accepted, _) = listener.accept().await.unwrap();
            TlsFlowConfig::default()
                .with_tcp_nodelay(enabled)
                .apply_socket_options(&stream);
            assert_eq!(stream.nodelay().unwrap(), enabled);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tls_receive_backpressure_retains_fifo_without_closing_or_duplicate_delivery() {
        for flow in both_policies() {
            let (tx, mut rx) = mpsc::channel(1);
            tx.send(1u8).await.unwrap();
            let established = tokio::time::Instant::now();
            let (_activity, mut activity_rx) = watch::channel(established);
            let (_writer, mut writer_rx) = watch::channel(false);
            let send = enqueue_tls_receive(
                &tx,
                2,
                &mut writer_rx,
                &mut activity_rx,
                receive_lifecycle(),
                established,
                &flow,
            );
            tokio::pin!(send);
            tokio::select! {
                biased;
                result = &mut send => panic!("busy consumer must retain the message: {result}"),
                _ = tokio::task::yield_now() => {}
            }
            assert_eq!(rx.recv().await, Some(1));
            assert!(send.await);
            assert_eq!(rx.recv().await, Some(2));
            assert!(rx.try_recv().is_err());
            let stats = flow.stats();
            assert_eq!(stats.receive_pauses, 1);
            assert_eq!(stats.receive_backpressure_closes, 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tls_receive_backpressure_writer_close_and_cancellation_never_deliver_later() {
        for flow in both_policies() {
            let (tx, mut rx) = mpsc::channel(1);
            tx.send(1u8).await.unwrap();
            let established = tokio::time::Instant::now();
            let (_activity, mut activity_rx) = watch::channel(established);
            let (writer, mut writer_rx) = watch::channel(false);
            {
                let send = enqueue_tls_receive(
                    &tx,
                    2,
                    &mut writer_rx,
                    &mut activity_rx,
                    receive_lifecycle(),
                    established,
                    &flow,
                );
                tokio::pin!(send);
                tokio::select! {
                    biased;
                    result = &mut send => panic!("busy consumer must wait: {result}"),
                    _ = tokio::task::yield_now() => {}
                }
                // Dropping the reader future cancels its reservation and
                // the message it holds.
            }
            writer.send_replace(true);
            assert!(
                !enqueue_tls_receive(
                    &tx,
                    3,
                    &mut writer_rx,
                    &mut activity_rx,
                    receive_lifecycle(),
                    established,
                    &flow,
                )
                .await
            );
            assert_eq!(rx.recv().await, Some(1));
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tls_receive_backpressure_observes_writer_and_consumer_shutdown_while_waiting() {
        for flow in both_policies() {
            for close_writer in [true, false] {
                let (tx, mut rx) = mpsc::channel(1);
                tx.send(1u8).await.unwrap();
                let established = tokio::time::Instant::now();
                let (_activity, mut activity_rx) = watch::channel(established);
                let (writer, mut writer_rx) = watch::channel(false);
                let send = enqueue_tls_receive(
                    &tx,
                    2,
                    &mut writer_rx,
                    &mut activity_rx,
                    receive_lifecycle(),
                    established,
                    &flow,
                );
                tokio::pin!(send);
                tokio::select! {
                    biased;
                    result = &mut send => panic!("busy consumer must wait: {result}"),
                    _ = tokio::task::yield_now() => {}
                }
                if close_writer {
                    writer.send_replace(true);
                } else {
                    rx.close();
                }
                assert!(!send.await);
                assert_eq!(rx.recv().await, Some(1));
                assert!(rx.try_recv().is_err());
            }
            // Shutdown is not a backpressure close.
            assert_eq!(flow.stats().receive_backpressure_closes, 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tls_receive_backpressure_refreshes_idle_but_keeps_authentication_deadline() {
        for flow in both_policies() {
            for authentication_expiry in [false, true] {
                let (tx, mut rx) = mpsc::channel(1);
                tx.send(1u8).await.unwrap();
                let established = tokio::time::Instant::now();
                let (activity, mut activity_rx) = watch::channel(established);
                let (_writer, mut writer_rx) = watch::channel(false);
                let mut lifecycle = receive_lifecycle();
                lifecycle.idle_timeout = Duration::from_millis(20);
                lifecycle.authentication_lifetime = Duration::from_millis(25);
                let send = enqueue_tls_receive(
                    &tx,
                    2,
                    &mut writer_rx,
                    &mut activity_rx,
                    lifecycle,
                    established,
                    &flow,
                );
                tokio::pin!(send);
                tokio::select! {
                    biased;
                    result = &mut send => panic!("busy consumer must wait: {result}"),
                    _ = tokio::task::yield_now() => {}
                }
                if authentication_expiry {
                    tokio::time::advance(Duration::from_millis(10)).await;
                    activity.send_replace(tokio::time::Instant::now());
                    tokio::select! {
                        biased;
                        result = &mut send => panic!("activity must refresh idle deadline: {result}"),
                        _ = tokio::task::yield_now() => {}
                    }
                }
                assert!(!send.await);
                assert_eq!(
                    established.elapsed(),
                    if authentication_expiry {
                        Duration::from_millis(25)
                    } else {
                        Duration::from_millis(20)
                    }
                );
                assert_eq!(rx.recv().await, Some(1));
                assert!(rx.try_recv().is_err());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tls_receive_backpressure_survives_a_burst_longer_than_250ms() {
        for flow in both_policies() {
            let (tx, mut rx) = mpsc::channel(1);
            tx.send(1u8).await.unwrap();
            let established = tokio::time::Instant::now();
            let (_activity, mut activity_rx) = watch::channel(established);
            let (_writer, mut writer_rx) = watch::channel(false);
            let send = enqueue_tls_receive(
                &tx,
                2,
                &mut writer_rx,
                &mut activity_rx,
                receive_lifecycle(),
                established,
                &flow,
            );
            tokio::pin!(send);
            tokio::select! {
                biased;
                result = &mut send => panic!("busy consumer must wait: {result}"),
                _ = tokio::task::yield_now() => {}
            }
            tokio::time::advance(Duration::from_millis(300)).await;
            tokio::select! {
                biased;
                result = &mut send => panic!("temporary burst must preserve the shared flow: {result}"),
                _ = tokio::task::yield_now() => {}
            }
            assert_eq!(rx.recv().await, Some(1));
            assert!(send.await);
            assert_eq!(rx.recv().await, Some(2));
            assert!(rx.try_recv().is_err());
            let stats = flow.stats();
            assert_eq!(stats.receive_pauses, 1);
            assert_eq!(stats.receive_max_pause_micros, 300_000);
            assert_eq!(stats.receive_paused_micros, 300_000);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tls_receive_backpressure_bounds_permanently_stalled_consumer() {
        let flow = close_policy();
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(1u8).await.unwrap();
        let established = tokio::time::Instant::now();
        let (_activity, mut activity_rx) = watch::channel(established);
        let (_writer, mut writer_rx) = watch::channel(false);
        assert!(
            !enqueue_tls_receive(
                &tx,
                2,
                &mut writer_rx,
                &mut activity_rx,
                receive_lifecycle(),
                established,
                &flow,
            )
            .await
        );
        assert_eq!(
            established.elapsed(),
            receive_lifecycle()
                .write_timeout
                .min(TLS_RECEIVE_CLOSE_GRACE_MAX)
        );
        assert_eq!(rx.recv().await, Some(1));
        assert!(rx.try_recv().is_err());
        let stats = flow.stats();
        assert_eq!(stats.receive_pauses, 1);
        assert_eq!(stats.receive_backpressure_closes, 1);
        assert_eq!(stats.receive_max_pause_micros, 1_000_000);
    }

    fn pause_lifecycle() -> ConnectionLifecycleConfig {
        // 30 s handshake => 900 s idle window, beyond the 600 s pause bound.
        ConnectionLifecycleConfig::from_handshake(HandshakeAdmissionConfig::new(
            Duration::from_secs(30),
            1,
        ))
    }

    #[tokio::test(start_paused = true)]
    async fn tls_receive_pause_policy_survives_consumer_stall_beyond_close_deadline() {
        let flow = TlsFlowConfig::default();
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(1u8).await.unwrap();
        let established = tokio::time::Instant::now();
        let (_activity, mut activity_rx) = watch::channel(established);
        let (_writer, mut writer_rx) = watch::channel(false);
        let send = enqueue_tls_receive(
            &tx,
            2,
            &mut writer_rx,
            &mut activity_rx,
            pause_lifecycle(),
            established,
            &flow,
        );
        tokio::pin!(send);
        // The close policy would have given up after min(30 s, 1 s).
        tokio::select! {
            biased;
            result = &mut send => panic!("pause policy closed during a 5 s stall: {result}"),
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
        assert_eq!(rx.recv().await, Some(1));
        assert!(send.await);
        assert_eq!(rx.recv().await, Some(2));
        assert_eq!(flow.stats().receive_backpressure_closes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn tls_receive_pause_policy_still_bounds_a_permanently_stalled_consumer() {
        let flow = TlsFlowConfig::default();
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(1u8).await.unwrap();
        let established = tokio::time::Instant::now();
        let (_activity, mut activity_rx) = watch::channel(established);
        let (_writer, mut writer_rx) = watch::channel(false);
        assert!(
            !enqueue_tls_receive(
                &tx,
                2,
                &mut writer_rx,
                &mut activity_rx,
                pause_lifecycle(),
                established,
                &flow,
            )
            .await
        );
        assert_eq!(established.elapsed(), DEFAULT_TLS_RECEIVE_PAUSE_MAX);
        assert_eq!(rx.recv().await, Some(1));
        assert!(rx.try_recv().is_err());
        assert_eq!(flow.stats().receive_backpressure_closes, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn tls_receive_pause_bound_follows_configuration_without_overflow() {
        // A zero bound closes as soon as the queue is full.
        let flow = TlsFlowConfig::default().with_receive_pause_max(Duration::ZERO);
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(1u8).await.unwrap();
        let established = tokio::time::Instant::now();
        let (_activity, mut activity_rx) = watch::channel(established);
        let (_writer, mut writer_rx) = watch::channel(false);
        assert!(
            !enqueue_tls_receive(
                &tx,
                2,
                &mut writer_rx,
                &mut activity_rx,
                pause_lifecycle(),
                established,
                &flow,
            )
            .await
        );
        assert_eq!(established.elapsed(), Duration::ZERO);
        assert_eq!(flow.stats().receive_backpressure_closes, 1);

        // An unrepresentable bound must not panic; the lifecycle deadline
        // still ends the wait.
        let flow = TlsFlowConfig::default().with_receive_pause_max(Duration::MAX);
        let mut lifecycle = pause_lifecycle();
        lifecycle.idle_timeout = Duration::from_millis(20);
        let established = tokio::time::Instant::now();
        let (_activity, mut activity_rx) = watch::channel(established);
        assert!(
            !enqueue_tls_receive(
                &tx,
                2,
                &mut writer_rx,
                &mut activity_rx,
                lifecycle,
                established,
                &flow,
            )
            .await
        );
        assert_eq!(established.elapsed(), Duration::from_millis(20));
        assert_eq!(flow.stats().receive_backpressure_closes, 0);
        assert_eq!(rx.recv().await, Some(1));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn tls_writer_backpressure_waits_for_space_without_duplicate_write() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Bytes::from_static(b"first")).await.unwrap();
        let send = enqueue_tls_write(&tx, Bytes::from_static(b"second"), Duration::from_secs(1));
        tokio::pin!(send);
        tokio::select! {
            biased;
            result = &mut send => panic!("full queue must wait: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(rx.recv().await.unwrap(), b"first"[..]);
        send.await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), b"second"[..]);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn tls_writer_backpressure_timeout_never_enqueues_later() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Bytes::from_static(b"first")).await.unwrap();
        let started = tokio::time::Instant::now();
        let result =
            enqueue_tls_write(&tx, Bytes::from_static(b"second"), Duration::from_secs(1)).await;
        assert!(matches!(result, Err(Error::BufferCapacityExceeded)));
        assert_eq!(started.elapsed(), Duration::from_secs(1));
        assert_eq!(rx.recv().await.unwrap(), b"first"[..]);
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn tls_writer_backpressure_cancel_and_closed_do_not_enqueue() {
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Bytes::from_static(b"first")).await.unwrap();
        {
            let send =
                enqueue_tls_write(&tx, Bytes::from_static(b"second"), Duration::from_secs(1));
            tokio::pin!(send);
            tokio::select! {
                biased;
                result = &mut send => panic!("full queue must wait: {result:?}"),
                _ = tokio::task::yield_now() => {}
            }
        }
        assert_eq!(rx.recv().await.unwrap(), b"first"[..]);
        assert!(rx.try_recv().is_err());
        drop(rx);
        assert!(matches!(
            enqueue_tls_write(&tx, Bytes::from_static(b"third"), Duration::from_secs(1)).await,
            Err(Error::TransportClosed)
        ));
    }

    fn options_request(call_id: &str) -> Request {
        SimpleRequestBuilder::new(Method::Options, "sips:service@localhost")
            .unwrap()
            .from("alice", "sips:alice@localhost", Some("tag"))
            .to("service", "sips:service@localhost", None)
            .call_id(call_id)
            .cseq(1)
            .build()
    }

    #[tokio::test]
    async fn ingress_admission_hook_answers_and_absorbs_before_the_event_queue() {
        let (_directory, cert_path, key_path) = write_test_certificate();
        let client_config = TlsClientConfig {
            extra_ca_path: Some(cert_path.clone()),
            ..TlsClientConfig::default()
        };
        let hook = IngressAdmissionHook::new(|message, source| {
            assert!(source.ip().is_loopback());
            let Message::Request(request) = message else {
                return IngressVerdict::Pass;
            };
            match request.call_id().map(|call_id| call_id.as_str()) {
                Some("ingress-respond") => {
                    let response = SimpleResponseBuilder::response_from_request(
                        request,
                        StatusCode::ServiceUnavailable,
                        Some("Service Unavailable"),
                    )
                    .build();
                    IngressVerdict::Respond(Bytes::from(Message::Response(response).to_bytes()))
                }
                Some("ingress-absorb") => IngressVerdict::Absorb,
                _ => IngressVerdict::Pass,
            }
        });
        let flow = TlsFlowConfig::default().with_ingress_admission(hook);
        let (server, mut server_events) = TlsTransport::bind_with_role_and_flow_config(
            "127.0.0.1:0".parse().unwrap(),
            &cert_path,
            &key_path,
            None,
            None,
            client_config.clone(),
            TlsServerClientAuthConfig::default(),
            TlsRole::ServerOnly,
            HandshakeAdmissionConfig::default(),
            flow.clone(),
        )
        .await
        .unwrap();
        let destination = server.local_addr().unwrap();
        let (client, mut client_events) =
            TlsTransport::client_only("127.0.0.1:0".parse().unwrap(), None, client_config)
                .await
                .unwrap();
        let route = TransportRoute::new(destination)
            .with_transport_type(TransportType::Tls)
            .with_authority(TransportAuthority::dns("localhost").unwrap());
        for call_id in ["ingress-respond", "ingress-absorb", "ingress-pass"] {
            client
                .send_message_on_route(Message::Request(options_request(call_id)), route.clone())
                .await
                .unwrap();
        }

        // The stateless answer arrives on the same flow.
        match tokio::time::timeout(Duration::from_secs(2), client_events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            TransportEvent::MessageReceived {
                message: Message::Response(response),
                ..
            } => {
                assert_eq!(response.status(), StatusCode::ServiceUnavailable);
                assert_eq!(
                    response.call_id().map(|call_id| call_id.as_str()),
                    Some("ingress-respond")
                );
            }
            event => panic!("expected the hook's response, got {event:?}"),
        }

        // Only the passed request reaches the transport event queue.
        let passed = loop {
            match tokio::time::timeout(Duration::from_secs(2), server_events.recv())
                .await
                .unwrap()
                .unwrap()
            {
                TransportEvent::MessageReceived {
                    message: Message::Request(request),
                    ..
                } => break request,
                TransportEvent::MessageReceived { message, .. } => {
                    panic!("unexpected inbound message {message:?}")
                }
                _ => continue,
            }
        };
        assert_eq!(
            passed.call_id().map(|call_id| call_id.as_str()),
            Some("ingress-pass")
        );

        let stats = server.flow_stats();
        assert_eq!(stats, flow.stats());
        assert_eq!(stats.ingress_responded, 1);
        assert_eq!(stats.ingress_absorbed, 1);
        assert_eq!(stats.ingress_responses_dropped, 0);

        client.close().await.unwrap();
        server.close().await.unwrap();
    }

    /// A TLS connection whose message exceeds the configured limit is closed;
    /// the listener keeps serving the next connection.
    #[tokio::test]
    async fn over_limit_message_closes_tls_flow_and_listener_keeps_serving() {
        let (_directory, cert_path, key_path) = write_test_certificate();
        let client_config = TlsClientConfig {
            extra_ca_path: Some(cert_path.clone()),
            ..TlsClientConfig::default()
        };
        let (server, mut server_events) = TlsTransport::bind_with_role_and_flow_config(
            "127.0.0.1:0".parse().unwrap(),
            &cert_path,
            &key_path,
            None,
            None,
            client_config.clone(),
            TlsServerClientAuthConfig::default(),
            TlsRole::ServerOnly,
            HandshakeAdmissionConfig::default(),
            TlsFlowConfig::default().with_max_message_bytes(2048),
        )
        .await
        .unwrap();
        let destination = server.local_addr().unwrap();
        let (client, mut client_events) =
            TlsTransport::client_only("127.0.0.1:0".parse().unwrap(), None, client_config)
                .await
                .unwrap();
        let route = TransportRoute::new(destination)
            .with_transport_type(TransportType::Tls)
            .with_authority(TransportAuthority::dns("localhost").unwrap());

        let oversized = options_request("tls-over-limit").with_body(vec![b'x'; 4096]);
        client
            .send_message_on_route(Message::Request(oversized), route.clone())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client_events.recv().await {
                    Some(TransportEvent::ConnectionClosed { remote_addr, .. })
                        if remote_addr == destination =>
                    {
                        break
                    }
                    Some(_) => continue,
                    None => panic!("client event channel closed"),
                }
            }
        })
        .await
        .expect("server must close the over-limit flow");

        client
            .send_message_on_route(Message::Request(options_request("tls-within-limit")), route)
            .await
            .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match server_events.recv().await {
                    Some(TransportEvent::MessageReceived {
                        message: Message::Request(request),
                        ..
                    }) => break request,
                    Some(_) => continue,
                    None => panic!("server event channel closed"),
                }
            }
        })
        .await
        .expect("a message within the limit must be delivered");
        assert_eq!(
            received.call_id().map(|call_id| call_id.as_str()),
            Some("tls-within-limit")
        );

        client.close().await.unwrap();
        server.close().await.unwrap();
    }

    #[tokio::test]
    async fn listening_flow_config_constructor_rejects_client_only_role() {
        let (_directory, cert_path, key_path) = write_test_certificate();
        let result = TlsTransport::bind_with_role_and_flow_config(
            "127.0.0.1:0".parse().unwrap(),
            &cert_path,
            &key_path,
            None,
            None,
            TlsClientConfig::default(),
            TlsServerClientAuthConfig::default(),
            TlsRole::ClientOnly,
            HandshakeAdmissionConfig::default(),
            TlsFlowConfig::default(),
        )
        .await;
        assert!(matches!(result, Err(Error::InvalidState(_))));
    }

    /// Linux routes all of 127.0.0.0/8 to loopback; other hosts (macOS) only
    /// answer on 127.0.0.1 unless an alias is configured.
    fn second_loopback_address() -> Option<std::net::IpAddr> {
        let address: std::net::IpAddr = "127.0.0.2".parse().unwrap();
        std::net::TcpListener::bind((address, 0))
            .is_ok()
            .then_some(address)
    }

    #[tokio::test]
    async fn dialed_tls_flow_leaves_from_local_ip_only_when_configured() {
        let Some(source_ip) = second_loopback_address() else {
            eprintln!("skipping: 127.0.0.2 is not a local address on this host");
            return;
        };
        let (_directory, cert_path, key_path) = write_test_certificate();
        let client_config = TlsClientConfig {
            extra_ca_path: Some(cert_path.clone()),
            ..TlsClientConfig::default()
        };
        let (server, mut server_events) = TlsTransport::bind_with_client_config(
            "127.0.0.1:0".parse().unwrap(),
            &cert_path,
            &key_path,
            None,
            client_config.clone(),
        )
        .await
        .unwrap();
        let destination = server.local_addr().unwrap();

        for (bind_outbound, expected_ip) in [
            (true, source_ip),
            (false, "127.0.0.1".parse::<std::net::IpAddr>().unwrap()),
        ] {
            let (client, _client_events) = TlsTransport::client_only_with_flow_config(
                SocketAddr::new(source_ip, 0),
                None,
                None,
                client_config.clone(),
                HandshakeAdmissionConfig::default(),
                TlsFlowConfig::default().with_bind_outbound_to_local_ip(bind_outbound),
            )
            .await
            .unwrap();
            let request = SimpleRequestBuilder::new(Method::Options, "sips:service@localhost")
                .unwrap()
                .from("alice", "sips:alice@localhost", Some("tag"))
                .to("service", "sips:service@localhost", None)
                .call_id(&format!("tls-source-bind-{bind_outbound}"))
                .cseq(1)
                .build();
            client
                .send_message_on_route(
                    Message::Request(request),
                    TransportRoute::new(destination)
                        .with_transport_type(TransportType::Tls)
                        .with_authority(TransportAuthority::dns("localhost").unwrap()),
                )
                .await
                .unwrap();
            // Skip lifecycle events, such as the previous client's close.
            let source = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match server_events.recv().await {
                        Some(TransportEvent::MessageReceived { source, .. }) => break source,
                        Some(_) => continue,
                        None => panic!("server event channel closed"),
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(
                source.ip(),
                expected_ip,
                "bind_outbound_to_local_ip = {bind_outbound}"
            );
            client.close().await.unwrap();
        }
        server.close().await.unwrap();
    }

    /// SIP TLS/WSS configurations name the crate's ring provider explicitly.
    /// This test binary links both rustls providers (the `aws_lc_rs`
    /// dev-dependency feature), so rustls cannot infer a process default:
    /// building either configuration through the implicit default would panic.
    #[test]
    fn tls_configs_use_the_explicit_provider_with_both_rustls_providers_linked() {
        let (_directory, cert_path, key_path) = write_test_certificate();
        let server = build_server_config(
            &cert_path,
            &key_path,
            &TlsServerClientAuthConfig::default(),
            "SIP TLS",
        )
        .expect("server config");
        let client = build_client_config(&TlsClientConfig::default()).expect("client config");
        let provider = rustls_crypto_provider();
        assert!(Arc::ptr_eq(server.crypto_provider(), &provider));
        assert!(Arc::ptr_eq(client.crypto_provider(), &provider));
    }

    pub(super) fn write_test_certificate() -> (tempfile::TempDir, PathBuf, PathBuf) {
        use std::io::Write;

        let directory = tempfile::tempdir().unwrap();
        let cert_path = directory.path().join("server.pem");
        let key_path = directory.path().join("server.key");
        let certificate =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        std::fs::File::create(&cert_path)
            .unwrap()
            .write_all(certificate.cert.pem().as_bytes())
            .unwrap();
        std::fs::File::create(&key_path)
            .unwrap()
            .write_all(certificate.signing_key.serialize_pem().as_bytes())
            .unwrap();
        (directory, cert_path, key_path)
    }

    #[test]
    fn tls_accept_backoff_is_bounded_and_exponential() {
        assert_eq!(tls_accept_error_backoff(1), Duration::from_millis(10));
        assert_eq!(tls_accept_error_backoff(2), Duration::from_millis(20));
        assert_eq!(tls_accept_error_backoff(3), Duration::from_millis(40));
        assert_eq!(tls_accept_error_backoff(100), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn exact_live_tls_flow_carries_structured_and_cached_raw_responses() {
        let (_directory, cert_path, key_path) = write_test_certificate();
        let client_config = TlsClientConfig {
            extra_ca_path: Some(cert_path.clone()),
            ..TlsClientConfig::default()
        };
        let (server, mut server_events) = TlsTransport::bind_with_client_config(
            "127.0.0.1:0".parse().unwrap(),
            &cert_path,
            &key_path,
            None,
            client_config.clone(),
        )
        .await
        .unwrap();
        let destination = server.local_addr().unwrap();
        let (client, mut client_events) =
            TlsTransport::client_only("127.0.0.1:0".parse().unwrap(), None, client_config)
                .await
                .unwrap();
        let request = SimpleRequestBuilder::new(Method::Options, "sips:service@localhost")
            .unwrap()
            .from("alice", "sips:alice@localhost", Some("tag"))
            .to("service", "sips:service@localhost", None)
            .call_id("exact-live-tls")
            .cseq(1)
            .build();
        client
            .send_message_on_route(
                Message::Request(request.clone()),
                TransportRoute::new(destination)
                    .with_transport_type(TransportType::Tls)
                    .with_authority(TransportAuthority::dns("localhost").unwrap()),
            )
            .await
            .unwrap();

        let route = match tokio::time::timeout(Duration::from_secs(2), server_events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            TransportEvent::MessageReceived {
                source,
                flow_id: Some(flow_id),
                ..
            } => TransportRoute::new(source)
                .with_transport_type(TransportType::Tls)
                .with_flow_id(flow_id),
            event => panic!("expected exact TLS ingress route, got {event:?}"),
        };
        let response =
            SimpleResponseBuilder::response_from_request(&request, StatusCode::Ok, Some("OK"))
                .build();
        server
            .send_message_via(Message::Response(response.clone()), route.clone())
            .await
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), client_events.recv())
                .await
                .unwrap()
                .unwrap(),
            TransportEvent::MessageReceived {
                message: Message::Response(_),
                ..
            }
        ));

        server
            .send_message_raw_via(Bytes::from(Message::Response(response).to_bytes()), route)
            .await
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), client_events.recv())
                .await
                .unwrap()
                .unwrap(),
            TransportEvent::MessageReceived {
                message: Message::Response(_),
                ..
            }
        ));

        client.close().await.unwrap();
        server.close().await.unwrap();
    }

    #[tokio::test]
    async fn tls_control_close_bypasses_saturated_message_lane() {
        // The data lane below is never drained. Under the close policy the
        // reader gives up on the flow after min(write timeout, 1 s), and that
        // close must still reach the separately reserved control lane. Under
        // the pause policy the saturated flow must stay open instead.
        for policy in [
            TlsReceiveBackpressurePolicy::Close,
            TlsReceiveBackpressurePolicy::Pause,
        ] {
            let (_directory, cert_path, key_path) = write_test_certificate();
            let client_config = TlsClientConfig {
                extra_ca_path: Some(cert_path.clone()),
                ..TlsClientConfig::default()
            };
            let flow = TlsFlowConfig::default().with_receive_backpressure(policy);
            let (data_tx, _data_rx) = mpsc::channel(1);
            let (control_tx, mut control_rx) = mpsc::channel(8);
            let (server, _unused) = TlsTransport::bind_with_role_and_flow_config(
                "127.0.0.1:0".parse().unwrap(),
                &cert_path,
                &key_path,
                Some(data_tx),
                Some(control_tx),
                client_config.clone(),
                TlsServerClientAuthConfig::default(),
                TlsRole::ClientAndServer,
                HandshakeAdmissionConfig::default(),
                flow.clone(),
            )
            .await
            .unwrap();
            let destination = server.local_addr().unwrap();
            let (client, _events) =
                TlsTransport::client_only("127.0.0.1:0".parse().unwrap(), None, client_config)
                    .await
                    .unwrap();

            for cseq in 1..=3 {
                let request = SimpleRequestBuilder::new(Method::Options, "sips:service@localhost")
                    .unwrap()
                    .from("alice", "sips:alice@localhost", Some("tag"))
                    .to("service", "sips:service@localhost", None)
                    .call_id("saturated-live-tls")
                    .cseq(cseq)
                    .build();
                let _ = client
                    .send_message_on_route(
                        Message::Request(request),
                        TransportRoute::new(destination)
                            .with_transport_type(TransportType::Tls)
                            .with_authority(TransportAuthority::dns("localhost").unwrap()),
                    )
                    .await;
            }

            let closed = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(TransportEvent::ConnectionClosed {
                        flow_id: Some(_), ..
                    }) = control_rx.recv().await
                    {
                        break;
                    }
                }
            })
            .await;
            match policy {
                TlsReceiveBackpressurePolicy::Close => {
                    assert!(
                        closed.is_ok(),
                        "control close was blocked by saturated SIP data"
                    );
                    assert_eq!(flow.stats().receive_backpressure_closes, 1);
                }
                _ => {
                    assert!(
                        closed.is_err(),
                        "pause policy closed a flow whose consumer is only busy"
                    );
                    let stats = flow.stats();
                    assert_eq!(stats.receive_pauses, 1);
                    assert_eq!(stats.receive_backpressure_closes, 0);
                }
            }

            client.close().await.unwrap();
            server.close().await.unwrap();
        }
    }

    #[test]
    fn response_reuses_only_an_unambiguous_authenticated_outbound_tls_flow() {
        let destination: SocketAddr = "127.0.0.1:5061".parse().unwrap();
        let dns_name = ServerName::try_from("sip.example.test".to_string()).unwrap();
        let response_key =
            TlsConnectionKey::outbound(destination, &ip_to_server_name(destination), 7);
        let (first_tx, _first_rx) = mpsc::channel(1);
        let mut connections = HashMap::new();
        connections.insert(
            TlsConnectionKey::outbound(destination, &dns_name, 7),
            TlsConnectionRecord {
                generation: 1,
                flow_id: TransportFlowId::for_test(1),
                sender: first_tx.clone(),
            },
        );

        let selected = select_tls_sender(&connections, &response_key, true)
            .unwrap()
            .expect("sole authenticated flow must carry the response");
        assert!(selected.same_channel(&first_tx));

        let (second_tx, _second_rx) = mpsc::channel(1);
        let second_name = ServerName::try_from("other.example.test".to_string()).unwrap();
        connections.insert(
            TlsConnectionKey::outbound(destination, &second_name, 7),
            TlsConnectionRecord {
                generation: 2,
                flow_id: TransportFlowId::for_test(2),
                sender: second_tx,
            },
        );
        assert!(matches!(
            select_tls_sender(&connections, &response_key, true),
            Err(Error::InvalidState(_))
        ));
    }

    #[tokio::test]
    async fn typed_tls_send_rejects_auth_before_connect() {
        let (transport, _rx) = TlsTransport::client_only(
            "127.0.0.1:0".parse().unwrap(),
            None,
            TlsClientConfig::default(),
        )
        .await
        .unwrap();
        let destination = "127.0.0.1:9".parse().unwrap();
        let mut request = SimpleRequestBuilder::new(Method::Options, "sips:example.com")
            .unwrap()
            .build();
        request.headers.push(TypedHeader::Other(
            HeaderName::Other("proxy-Authorization".into()),
            HeaderValue::Raw(b"Digest safe\r\nX-Injected: tls".to_vec()),
        ));

        let invalid_reason =
            Response::new(StatusCode::Ok).with_reason("OK\r\nX-Injected: tls-reason-secret");
        let mut invalid_header = Request::new(Method::Options, Uri::sip("example.test"));
        invalid_header.headers.push(TypedHeader::CallId(CallId::new(
            "safe\r\nX-Injected: tls-header-secret",
        )));
        let invalid_uri = Request::new(
            Method::Options,
            Uri::custom("sips:bob@example.test\r\nX-Injected: tls-uri-secret"),
        );

        for message in [
            Message::Request(request),
            Message::Response(invalid_reason),
            Message::Request(invalid_header),
            Message::Request(invalid_uri),
        ] {
            let error = transport
                .send_message(message, destination)
                .await
                .expect_err("typed TLS send must reject unsafe fields");
            assert!(matches!(error, Error::ProtocolError(_)));
            assert!(!error.to_string().contains("X-Injected"));
        }
        transport.close().await.unwrap();
    }

    #[test]
    fn stale_tls_reader_cannot_evict_replacement() {
        let remote_addr = "127.0.0.1:5061".parse().unwrap();
        let key = TlsConnectionKey::outbound(remote_addr, &ip_to_server_name(remote_addr), 7);
        let (sender, _receiver) = mpsc::channel(1);
        let mut connections = HashMap::from([(
            key.clone(),
            TlsConnectionRecord {
                generation: 2,
                flow_id: TransportFlowId::for_test(2),
                sender,
            },
        )]);

        assert!(!remove_tls_connection_if_generation(
            &mut connections,
            &key,
            1,
        ));
        assert_eq!(connections[&key].generation, 2);
        assert!(remove_tls_connection_if_generation(
            &mut connections,
            &key,
            2,
        ));
    }

    #[tokio::test]
    async fn outbound_tls_handshake_has_end_to_end_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let destination = listener.local_addr().unwrap();
        let stalled = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let (transport, _events) = TlsTransport::client_only_with_handshake_config(
            "127.0.0.1:0".parse().unwrap(),
            None,
            TlsClientConfig::default(),
            HandshakeAdmissionConfig::new(Duration::from_millis(50), 1),
        )
        .await
        .unwrap();

        assert!(matches!(
            transport.connect(destination).await,
            Err(Error::ConnectionTimeout(address)) if address == destination
        ));
        transport.close().await.unwrap();
        stalled.abort();
    }

    #[tokio::test]
    async fn close_cancels_and_joins_outbound_tls_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let destination = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let stalled = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            let _ = accepted_tx.send(());
            std::future::pending::<()>().await;
        });
        let (transport, _events) = TlsTransport::client_only_with_handshake_config(
            "127.0.0.1:0".parse().unwrap(),
            None,
            TlsClientConfig::default(),
            HandshakeAdmissionConfig::new(Duration::from_secs(30), 1),
        )
        .await
        .unwrap();
        let transport = Arc::new(transport);
        let dialing = {
            let transport = transport.clone();
            tokio::spawn(async move { transport.connect(destination).await })
        };
        accepted_rx.await.unwrap();
        transport.close().await.unwrap();

        assert!(matches!(
            dialing.await.unwrap(),
            Err(Error::TransportClosed)
        ));
        stalled.abort();
    }

    #[tokio::test]
    async fn concurrent_tls_dials_to_one_destination_are_singleflight() {
        let (_directory, cert_path, key_path) = write_test_certificate();
        let (server, _server_events) =
            TlsTransport::bind("127.0.0.1:0".parse().unwrap(), &cert_path, &key_path, None)
                .await
                .unwrap();
        let destination = server.local_addr().unwrap();
        let (client, _client_events) = TlsTransport::client_only_with_handshake_config(
            "127.0.0.1:0".parse().unwrap(),
            None,
            TlsClientConfig {
                extra_ca_path: Some(cert_path),
                ..TlsClientConfig::default()
            },
            HandshakeAdmissionConfig::new(Duration::from_secs(2), 8),
        )
        .await
        .unwrap();

        let (first, second) =
            tokio::join!(client.connect(destination), client.connect(destination));
        assert!(first.is_ok(), "first dial failed: {first:?}");
        assert!(second.is_ok(), "second dial failed: {second:?}");
        assert_eq!(client.connections.lock().await.len(), 1);
        // The client's handshake can finish before the server's accept task
        // records the connection; wait for it rather than for one yield.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while server.connections.lock().await.is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "server never recorded the accepted connection"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(server.connections.lock().await.len(), 1);

        client.close().await.unwrap();
        server.close().await.unwrap();
    }

    #[cfg(feature = "dev-insecure-tls")]
    #[tokio::test]
    async fn same_address_different_tls_authorities_never_share_connection() {
        let (_directory, cert_path, key_path) = write_test_certificate();
        let (server, _server_events) =
            TlsTransport::bind("127.0.0.1:0".parse().unwrap(), &cert_path, &key_path, None)
                .await
                .unwrap();
        let destination = server.local_addr().unwrap();
        let (client, _client_events) = TlsTransport::client_only(
            "127.0.0.1:0".parse().unwrap(),
            None,
            TlsClientConfig {
                insecure_skip_verify: true,
                ..TlsClientConfig::default()
            },
        )
        .await
        .unwrap();

        client
            .connect_with_server_name(
                destination,
                ServerName::try_from("authority-a.example".to_string()).unwrap(),
            )
            .await
            .unwrap();
        client
            .connect_with_server_name(
                destination,
                ServerName::try_from("authority-b.example".to_string()).unwrap(),
            )
            .await
            .unwrap();

        let connections = client.connections.lock().await;
        assert_eq!(connections.len(), 2);
        let authorities = connections
            .keys()
            .map(|key| key.authority.as_str())
            .collect::<std::collections::HashSet<_>>();
        assert!(authorities.contains("authority-a.example"));
        assert!(authorities.contains("authority-b.example"));
        drop(connections);

        client.close().await.unwrap();
        server.close().await.unwrap();
    }

    #[tokio::test]
    async fn connection_registry_lock_is_inside_tls_dial_deadline() {
        let (client, _events) = TlsTransport::client_only_with_handshake_config(
            "127.0.0.1:0".parse().unwrap(),
            None,
            TlsClientConfig::default(),
            HandshakeAdmissionConfig::new(Duration::from_millis(40), 1),
        )
        .await
        .unwrap();
        let destination = "127.0.0.1:9".parse().unwrap();
        let _registry_guard = client.connections.lock().await;
        let started = tokio::time::Instant::now();
        assert!(matches!(
            client.connect(destination).await,
            Err(Error::ConnectionTimeout(address)) if address == destination
        ));
        assert!(started.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn tls_dial_diagnostics_expose_only_sni_presence_and_length() {
        const SECRET_SNI: &str = "tenant-secret.sip.example";
        let server_name = ServerName::try_from(SECRET_SNI.to_string()).unwrap();
        assert_eq!(
            sni_diagnostic_metadata(&server_name),
            (true, SECRET_SNI.len())
        );

        let source = include_str!("mod.rs");
        for fragments in [
            ["SNI ", "{:?}"],
            ["server_name = ", "?"],
            ["%server", "_name"],
        ] {
            assert!(!source.contains(&fragments.concat()));
        }
        assert!(source.contains("sni_present"));
        assert!(source.contains("sni_len"));
    }

    #[test]
    fn tls_and_websocket_handshakes_never_format_lower_errors() {
        let tls = include_str!("mod.rs");
        let websocket = include_str!("../ws/mod.rs");
        let listener = include_str!("../ws/listener.rs");
        for fragments in [
            ["TLS handshake with {}", " failed: {}"],
            ["TLS handshake to {}", ": {}"],
            ["WSS client handshake with {}", ": {}"],
            ["WSS TLS handshake with {}", " failed: {}"],
            ["WebSocket handshake failed with {}", ": {}"],
            ["WebSocketHandshakeFailed(e", ".to_string())"],
        ] {
            let forbidden = fragments.concat();
            assert!(
                !tls.contains(&forbidden)
                    && !websocket.contains(&forbidden)
                    && !listener.contains(&forbidden),
                "lower handshake error relay returned: {forbidden}"
            );
        }
    }

    #[test]
    fn runtime_tls_failures_preserve_certificate_vs_handshake_class() {
        let certificate = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding),
        );
        assert_eq!(
            tls_runtime_failure_class(&certificate),
            "tls_certificate_failed"
        );
        assert!(matches!(
            classify_tls_runtime_error(certificate, "certificate".to_string()),
            Error::TlsCertificateError(_)
        ));

        for alert in [
            rustls::AlertDescription::NoCertificate,
            rustls::AlertDescription::BadCertificate,
            rustls::AlertDescription::UnsupportedCertificate,
            rustls::AlertDescription::CertificateRevoked,
            rustls::AlertDescription::CertificateExpired,
            rustls::AlertDescription::CertificateUnknown,
            rustls::AlertDescription::UnknownCA,
            rustls::AlertDescription::BadCertificateStatusResponse,
            rustls::AlertDescription::BadCertificateHashValue,
            rustls::AlertDescription::CertificateRequired,
        ] {
            let certificate_alert = std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                rustls::Error::AlertReceived(alert),
            );
            assert_eq!(
                tls_runtime_failure_class(&certificate_alert),
                "tls_certificate_failed"
            );
            assert!(matches!(
                classify_tls_runtime_error(certificate_alert, "certificate alert".into()),
                Error::TlsCertificateError(_)
            ));
        }

        let invalid_crl = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertRevocationList(rustls::CertRevocationListError::BadSignature),
        );
        assert_eq!(
            tls_runtime_failure_class(&invalid_crl),
            "tls_certificate_failed"
        );
        assert!(matches!(
            classify_tls_runtime_error(invalid_crl, "invalid CRL".into()),
            Error::TlsCertificateError(_)
        ));

        let handshake = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::General("handshake".to_string()),
        );
        assert_eq!(
            tls_runtime_failure_class(&handshake),
            "tls_handshake_failed"
        );
        assert!(matches!(
            classify_tls_runtime_error(handshake, "handshake".to_string()),
            Error::TlsHandshakeFailed(_)
        ));
    }
}

/// A keep-alive frame pulled off the front of a TLS receive buffer.
#[derive(Debug)]
enum KeepAliveFrame {
    /// CRLF received — server pong.
    Pong,
    /// CRLFCRLF received — server-initiated ping.
    Ping,
}

/// Select the workspace's canonical rustls provider before using rustls's
/// process-default builders.
///
/// Every SIP TLS/WSS configuration is built on this provider explicitly.
///
/// A dependency graph can compile both rustls provider features (for example
/// MoQ brings `aws-lc-rs` while SIP transport is pinned to `ring`); rustls
/// then cannot infer a process-level provider and its `builder()` functions
/// panic. Naming the provider here keeps SIP TLS independent of, and from
/// ever installing, the process-level default.
pub(crate) fn rustls_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: std::sync::OnceLock<Arc<rustls::crypto::CryptoProvider>> =
        std::sync::OnceLock::new();
    PROVIDER
        .get_or_init(|| Arc::new(rustls::crypto::ring::default_provider()))
        .clone()
}

fn tls_protocol_error(error: rustls::Error) -> Error {
    Error::TlsCertificateError(format!("TLS protocol versions: {error}"))
}

/// Strip a leading RFC 5626 §3.5.1 keep-alive frame (pong / ping) off
/// `buffer` if present. Mirrors the logic in
/// `transport::tcp::connection::TcpConnection::receive_frame` so TCP
/// and TLS see the same semantics.
fn try_consume_keepalive_frame(buffer: &mut BytesMut) -> Option<KeepAliveFrame> {
    if buffer.len() >= 4 && &buffer[0..4] == b"\r\n\r\n" {
        buffer.advance(4);
        return Some(KeepAliveFrame::Ping);
    }
    if buffer.len() >= 2 && &buffer[0..2] == b"\r\n" {
        buffer.advance(2);
        return Some(KeepAliveFrame::Pong);
    }
    None
}

/// Build the inbound rustls server configuration shared by SIP TLS and WSS.
pub(crate) fn build_server_config(
    cert_path: &Path,
    key_path: &Path,
    client_auth: &TlsServerClientAuthConfig,
    transport_label: &str,
) -> Result<ServerConfig> {
    let provider = rustls_crypto_provider();
    let certs = load_certs(cert_path)?;
    let key = load_private_key(key_path)?;
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(tls_protocol_error)?;
    let builder = match client_auth.mode {
        TlsClientAuthMode::Disabled => builder.with_no_client_auth(),
        TlsClientAuthMode::Optional | TlsClientAuthMode::Required => {
            let ca_path = client_auth.client_ca_path.as_ref().ok_or_else(|| {
                Error::InvalidState(format!(
                    "{} client authentication requires client_ca_path",
                    transport_label
                ))
            })?;
            let mut roots = RootCertStore::empty();
            for cert in load_certs(ca_path)? {
                roots.add(cert).map_err(|error| {
                    Error::TlsCertificateError(format!(
                        "{} client CA {} is invalid: {}",
                        transport_label,
                        ca_path.display(),
                        error
                    ))
                })?;
            }
            if roots.is_empty() {
                return Err(Error::InvalidState(format!(
                    "{} client CA bundle {} contains no certificates",
                    transport_label,
                    ca_path.display()
                )));
            }
            let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider);
            let verifier = if client_auth.mode == TlsClientAuthMode::Optional {
                verifier.allow_unauthenticated().build()
            } else {
                verifier.build()
            }
            .map_err(|error| {
                Error::TlsCertificateError(format!(
                    "{} client certificate verifier: {}",
                    transport_label, error
                ))
            })?;
            builder.with_client_cert_verifier(verifier)
        }
    };
    builder.with_single_cert(certs, key).map_err(|error| {
        Error::TlsCertificateError(format!(
            "{} server certificate/key config: {}",
            transport_label, error
        ))
    })
}

/// Convert the successfully verified peer certificate chain retained by
/// rustls into bounded transport metadata. `None` means the optional verifier
/// admitted an unauthenticated client or client authentication was disabled.
pub(crate) fn verified_peer_metadata(
    peer_certificates: Option<&[CertificateDer<'static>]>,
) -> Option<TransportConnectionMetadata> {
    let certificates = peer_certificates?;
    let leaf = certificates.first()?;
    let digest = Sha256::digest(leaf.as_ref());
    let mut fingerprint = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut fingerprint, "{byte:02x}").expect("writing to a String cannot fail");
    }
    Some(TransportConnectionMetadata {
        tls_peer_identity: TlsPeerIdentity {
            leaf_certificate_sha256: fingerprint,
            presented_chain_len: certificates.len(),
        },
    })
}

/// Build a rustls `ClientConfig` honouring the supplied
/// [`TlsClientConfig`]. Default behaviour: load system roots via
/// `rustls-native-certs`, fall back to bundled `webpki-roots`, refuse
/// any cert that fails standard validation. Optional extras: an extra
/// CA bundle (added to the same root store) and an insecure-skip mode
/// (dev only — accepts any cert without identity verification).
pub(crate) fn build_client_config(cfg: &TlsClientConfig) -> Result<ClientConfig> {
    let client_builder = || {
        ClientConfig::builder_with_provider(rustls_crypto_provider())
            .with_safe_default_protocol_versions()
            .map_err(tls_protocol_error)
    };
    if cfg.client_cert_path.is_some() ^ cfg.client_key_path.is_some() {
        return Err(Error::InvalidState(
            "TLS client certificate and key must be provided together".to_string(),
        ));
    }

    #[cfg(feature = "dev-insecure-tls")]
    {
        if cfg.insecure_skip_verify {
            warn!(
                "TLS client built with insecure_skip_verify=true — \
                 server certificates will NOT be validated. Dev only."
            );
            let builder = client_builder()?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(InsecureCertVerifier));
            return match (&cfg.client_cert_path, &cfg.client_key_path) {
                (Some(cert_path), Some(key_path)) => {
                    let certs = load_certs(cert_path)?;
                    let key = load_private_key(key_path)?;
                    builder.with_client_auth_cert(certs, key).map_err(|e| {
                        Error::TlsCertificateError(format!(
                            "TLS client certificate/key config failed: {}",
                            e
                        ))
                    })
                }
                _ => Ok(builder.with_no_client_auth()),
            };
        }
    }
    #[cfg(not(feature = "dev-insecure-tls"))]
    {
        // Field exists (kept for API stability) but has no effect under
        // the default build — the `InsecureCertVerifier` type isn't even
        // compiled.
        let _ = cfg.insecure_skip_verify;
    }

    // System trust anchors are loaded once per process and cached. Reading the
    // OS trust store (`rustls_native_certs::load_native_certs()` → the macOS
    // keychain via the Security framework) can take *seconds* — pathologically
    // so on some hosts — and the anchors don't change over a process's
    // lifetime. Load them once, then clone the cached store per config; extras
    // supplied by the caller are still added below.
    let mut root_store = {
        static SYSTEM_ROOTS: std::sync::OnceLock<RootCertStore> = std::sync::OnceLock::new();
        SYSTEM_ROOTS
            .get_or_init(|| {
                let mut root_store = RootCertStore::empty();
                let mut loaded_any_system = false;
                let certs = rustls_native_certs::load_native_certs();
                for cert in certs.certs {
                    if root_store.add(cert).is_ok() {
                        loaded_any_system = true;
                    }
                }
                if !certs.errors.is_empty() {
                    warn!(
                        failed_anchor_count = certs.errors.len(),
                        "TLS client failed to load system trust anchors"
                    );
                }
                if loaded_any_system {
                    debug!(
                        "TLS client root store loaded {} system certs",
                        root_store.len()
                    );
                } else if !certs.errors.is_empty() {
                    warn!(
                        error_class = "system_trust_store_unavailable",
                        "TLS client is falling back to bundled trust roots"
                    );
                } else {
                    warn!(
                        "TLS client: no system trust anchors found; falling back to webpki-roots"
                    );
                }
                if !loaded_any_system {
                    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                    debug!(
                        "TLS client root store fell back to webpki-roots ({} anchors)",
                        root_store.len()
                    );
                }
                root_store
            })
            .clone()
    };

    if let Some(extra_path) = &cfg.extra_ca_path {
        let extras = load_certs(extra_path)?;
        for cert in extras {
            root_store.add(cert).map_err(|e| {
                Error::TlsCertificateError(format!(
                    "Failed to add extra CA from {}: {}",
                    extra_path.display(),
                    e
                ))
            })?;
        }
        info!(
            root_count = root_store.len(),
            extra_ca_configured = true,
            "TLS client added configured trust roots"
        );
    }

    let builder = client_builder()?.with_root_certificates(root_store);
    match (&cfg.client_cert_path, &cfg.client_key_path) {
        (Some(cert_path), Some(key_path)) => {
            let certs = load_certs(cert_path)?;
            let key = load_private_key(key_path)?;
            builder.with_client_auth_cert(certs, key).map_err(|e| {
                Error::TlsCertificateError(format!(
                    "TLS client certificate/key config failed: {}",
                    e
                ))
            })
        }
        _ => Ok(builder.with_no_client_auth()),
    }
}

/// Cert verifier that accepts every server cert. Dev only — gated
/// behind the `dev-insecure-tls` Cargo feature so production builds
/// physically cannot bypass TLS validation.
#[cfg(feature = "dev-insecure-tls")]
#[derive(Debug)]
struct InsecureCertVerifier;

#[cfg(feature = "dev-insecure-tls")]
impl ServerCertVerifier for InsecureCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ED25519,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
        ]
    }
}

/// Best-effort SNI server-name from a destination `SocketAddr`.
/// Loopback maps to `"localhost"` so test certs that include the
/// `localhost` SAN match.
pub(crate) fn ip_to_server_name(addr: SocketAddr) -> ServerName<'static> {
    if addr.ip().is_loopback() {
        if let Ok(name) = ServerName::try_from("localhost".to_string()) {
            return name;
        }
    }
    ServerName::from(addr.ip()).to_owned()
}

/// Load PEM-encoded certificates from a file.
pub(crate) fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let mut cert_file = File::open(path).map_err(|error| {
        Error::TlsCertificateError(format!(
            "failed to open certificate (I/O class {:?})",
            error.kind()
        ))
    })?;
    let mut cert_data = Vec::new();
    cert_file.read_to_end(&mut cert_data).map_err(|error| {
        Error::TlsCertificateError(format!(
            "failed to read certificate (I/O class {:?})",
            error.kind()
        ))
    })?;
    rustls_pemfile::certs(&mut cert_data.as_slice())
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| {
            let _ = e;
            Error::TlsCertificateError("failed to parse certificate".to_string())
        })
}

/// Load a PEM-encoded private key from a file.
pub(crate) fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let mut key_file = File::open(path).map_err(|error| {
        Error::TlsCertificateError(format!(
            "failed to open private key (I/O class {:?})",
            error.kind()
        ))
    })?;
    let mut key_data = Vec::new();
    key_file.read_to_end(&mut key_data).map_err(|error| {
        Error::TlsCertificateError(format!(
            "failed to read private key (I/O class {:?})",
            error.kind()
        ))
    })?;
    rustls_pemfile::private_key(&mut key_data.as_slice())
        .map_err(|e| {
            let _ = e;
            Error::TlsCertificateError("failed to parse private key".to_string())
        })?
        .ok_or_else(|| Error::TlsCertificateError("no private key found".to_string()))
}
/// Try to parse a single complete SIP message off the front of `buffer`.
///
/// Returns `Ok(Some(message))` (and removes those bytes) when a complete
/// message is present per RFC 3261 §18.3 Content-Length framing,
/// `Ok(None)` when more bytes are needed, or an error for malformed or
/// over-limit framing. Mirrors
/// `transport::tcp::connection::TcpConnection::try_parse_message` so TLS
/// framing matches TCP's behaviour exactly.
/// One framed unit read from a TLS stream.
enum TlsFrame {
    Message(rvoip_sip_core::Message, bytes::Bytes),
    /// A framed request that does not parse, reduced to what a 400 (Bad
    /// Request) needs; the stream stays framed (RFC 4475 §3.1.2).
    MalformedRequest(rvoip_sip_core::Request),
}

/// [`try_parse_tls_frame`] for tests that expect a parsed message.
#[cfg(test)]
fn try_parse_one(buffer: &mut BytesMut) -> Result<Option<(rvoip_sip_core::Message, bytes::Bytes)>> {
    match try_parse_tls_frame(
        buffer,
        crate::transport::DEFAULT_MAX_STREAM_MESSAGE_BYTES,
        &IngressFailures::default(),
    )? {
        Some(TlsFrame::Message(message, raw_bytes)) => Ok(Some((message, raw_bytes))),
        Some(TlsFrame::MalformedRequest(_)) => Err(Error::ParseError(
            "SIP parser rejected framed TLS message".to_string(),
        )),
        None => Ok(None),
    }
}

fn try_parse_tls_frame(
    buffer: &mut BytesMut,
    max_message_bytes: usize,
    ingress_failures: &IngressFailures,
) -> Result<Option<TlsFrame>> {
    if buffer.is_empty() {
        return Ok(None);
    }

    let status = match inspect_sip_frame_with_policy(buffer, SipFramingPolicy::Stream) {
        Ok(status) => status,
        Err(error) => {
            ingress_failures.record(IngressFailureReason::from_framing(error));
            warn!(
                error_class = error.class(),
                "Rejecting malformed SIP TLS frame"
            );
            return Err(Error::ParseError(error.to_string()));
        }
    };
    if let Err(error) =
        crate::transport::enforce_stream_message_limit(status, buffer.len(), max_message_bytes)
    {
        ingress_failures.record(IngressFailureReason::FrameTooLarge);
        *buffer = BytesMut::new();
        warn!(
            max_message_bytes,
            "Closing SIP TLS connection: inbound message exceeds the size limit"
        );
        return Err(error);
    }
    let frame = match status {
        SipFrameStatus::Incomplete { .. } => return Ok(None),
        SipFrameStatus::Complete(frame) => frame,
    };

    // Snapshot the wire bytes BEFORE parsing so we can hand them
    // downstream byte-exact (RFC 8224 STIR/SHAKEN, SBC signature
    // preservation, replay tooling). Matches the TCP path's shape.
    let raw_bytes = bytes::Bytes::copy_from_slice(&buffer[..frame.total_bytes]);
    match rvoip_sip_core::parse_message(&raw_bytes) {
        Ok(message) => {
            buffer.advance(frame.total_bytes);
            Ok(Some(TlsFrame::Message(message, raw_bytes)))
        }
        Err(_) => {
            ingress_failures.record(IngressFailureReason::Parse);
            let Some(request) =
                rvoip_sip_core::validation::recover_request_for_rejection(&raw_bytes)
            else {
                warn!(
                    error_class = "sip-syntax",
                    "Rejecting malformed SIP TLS message"
                );
                return Err(Error::ParseError(
                    "SIP parser rejected framed TLS message".to_string(),
                ));
            };
            debug!(
                error_class = "sip-syntax",
                "Answering malformed SIP TLS request with 400"
            );
            buffer.advance(frame.total_bytes);
            Ok(Some(TlsFrame::MalformedRequest(request)))
        }
    }
}

#[cfg(all(test, feature = "sip-policy"))]
mod policy_tests;

#[cfg(test)]
mod inbound_framing_tests {
    use super::*;
    use rvoip_sip_core::framing::{MAX_SIP_BODY_BYTES, MAX_SIP_HEADER_BYTES};

    fn minimal_request(content_length_headers: &[u8], body: &[u8]) -> Vec<u8> {
        let mut message = b"OPTIONS sip:service.example SIP/2.0\r\n".to_vec();
        message.extend_from_slice(content_length_headers);
        message.extend_from_slice(b"\r\n\r\n");
        message.extend_from_slice(body);
        message
    }

    #[test]
    fn tls_framing_accepts_compact_and_hcolon_content_length() {
        for header in [b"l: 4".as_slice(), b"Content-Length \t : 4".as_slice()] {
            let message = minimal_request(header, b"body");
            let mut buffer = BytesMut::from(message.as_slice());
            let (parsed, raw) = try_parse_one(&mut buffer)
                .unwrap()
                .expect("Content-Length frame");
            assert!(buffer.is_empty());
            assert_eq!(raw.as_ref(), message);
            let rvoip_sip_core::Message::Request(request) = parsed else {
                panic!("request expected");
            };
            assert_eq!(request.body(), b"body");
        }
    }

    #[test]
    fn tls_rejects_all_ambiguous_content_lengths_without_consuming_following_request() {
        let valid_second = minimal_request(b"Content-Length: 0", b"");
        for (headers, class) in [
            (b"Via: missing-length".as_slice(), "missing-content-length"),
            (
                b"Content-Length: 0\r\nContent-Length: 0".as_slice(),
                "duplicate-content-length",
            ),
            (
                b"Content-Length: 0\r\nl: 1".as_slice(),
                "duplicate-content-length",
            ),
            (
                b"Content-Length \t: 0\r\nl : 1".as_slice(),
                "duplicate-content-length",
            ),
            (
                b"L: 1\r\nCONTENT-LENGTH: 0".as_slice(),
                "duplicate-content-length",
            ),
            (b"Content-Length: nope".as_slice(), "invalid-content-length"),
            (b"l: \xff".as_slice(), "invalid-content-length"),
            (
                b"Content-Length: 184467440737095516160".as_slice(),
                "content-length-overflow",
            ),
        ] {
            let mut bytes = minimal_request(headers, b"");
            bytes.extend_from_slice(&valid_second);
            let original = bytes.clone();
            let mut buffer = BytesMut::from(bytes.as_slice());

            let error = try_parse_one(&mut buffer).expect_err("ambiguous frame must be rejected");
            assert!(
                matches!(&error, Error::ParseError(detail) if detail.contains(class)),
                "unexpected framing class: {error}"
            );
            assert_eq!(buffer.as_ref(), original);
        }
    }

    #[test]
    fn tls_rejects_slow_endless_headers_and_huge_bodies_at_shared_bounds() {
        let mut slow =
            BytesMut::from(&b"OPTIONS sip:service.example SIP/2.0\r\nX-Fold: value\r\n"[..]);
        let mut continuation = vec![b'a'; 1_022];
        continuation[0] = b' ';
        continuation.extend_from_slice(b"\r\n");
        while slow.len() <= MAX_SIP_HEADER_BYTES {
            slow.extend_from_slice(&continuation);
            if slow.len() <= MAX_SIP_HEADER_BYTES {
                assert!(try_parse_one(&mut slow).unwrap().is_none());
            }
        }
        let original = slow.clone();
        let error = try_parse_one(&mut slow).unwrap_err();
        assert!(matches!(
            &error,
            Error::ParseError(detail) if detail.contains("header-too-large")
        ));
        assert_eq!(slow, original);

        let huge = minimal_request(
            format!("Content-Length: {}", MAX_SIP_BODY_BYTES + 1).as_bytes(),
            b"",
        );
        let mut buffer = BytesMut::from(huge.as_slice());
        let error = try_parse_one(&mut buffer).unwrap_err();
        assert!(matches!(
            &error,
            Error::ParseError(detail) if detail.contains("body-too-large")
        ));
        assert_eq!(buffer.as_ref(), huge);
    }

    #[test]
    fn tls_refuses_messages_over_the_connection_limit_and_releases_the_buffer() {
        let declared = minimal_request(b"Content-Length: 2048", b"");
        let mut buffer = BytesMut::from(declared.as_slice());
        assert!(matches!(
            try_parse_tls_frame(&mut buffer, 1024, &IngressFailures::default()),
            Err(Error::MessageTooLarge(needed)) if needed > 1024
        ));
        assert!(buffer.is_empty());
        assert_eq!(buffer.capacity(), 0);

        let mut partial = b"OPTIONS sip:service.example SIP/2.0\r\n".to_vec();
        while partial.len() <= 1024 {
            partial.extend_from_slice(b"X-Filler: 0123456789abcdef\r\n");
        }
        let mut buffer = BytesMut::from(partial.as_slice());
        assert!(matches!(
            try_parse_tls_frame(&mut buffer, 1024, &IngressFailures::default()),
            Err(Error::MessageTooLarge(_))
        ));

        let small = minimal_request(b"Content-Length: 4", b"body");
        let mut buffer = BytesMut::from(small.as_slice());
        assert!(matches!(
            try_parse_tls_frame(&mut buffer, 1024, &IngressFailures::default()),
            Ok(Some(TlsFrame::Message(..)))
        ));
    }
}
