use rvoip_sip_core::Message;
use rvoip_sip_policy::telemetry::{TelemetryScope, TelemetryTransport};
use rvoip_sip_policy::{Action, Decision, IngressContext, PolicyEngine, PolicySnapshot};
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::TransportType;

impl From<TransportType> for TelemetryTransport {
    fn from(transport: TransportType) -> Self {
        match transport {
            TransportType::Udp => Self::Udp,
            TransportType::Tcp => Self::Tcp,
            TransportType::Tls => Self::Tls,
            TransportType::Ws => Self::Ws,
            TransportType::Wss => Self::Wss,
        }
    }
}

/// Parsed-request screen for a single receiving adapter.
///
/// Each adapter can have its own listener label and share an engine with
/// other adapters. Clones of this value share its counters. Installing it on a
/// native transport covers decoded requests on both accepted and managed
/// dialed flows through that transport.
#[derive(Clone)]
pub struct IngressPolicy {
    inner: Arc<IngressPolicyInner>,
    telemetry: Option<TelemetryScope>,
}

struct IngressPolicyInner {
    engine: Arc<PolicyEngine>,
    listener_id: Arc<str>,
    evaluated: AtomicU64,
    discarded: AtomicU64,
    would_discard: AtomicU64,
}

/// Sample of fixed-cardinality ingress screening counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct IngressPolicyStats {
    /// Fully decoded SIP requests screened, including Disabled mode.
    pub evaluated: u64,
    /// Requests that received an effective discard decision in Enforce mode.
    pub discarded: u64,
    /// Requests that continued in Observe mode and would be discarded in Enforce mode.
    pub would_discard: u64,
}

/// Ingress decision and the request's pinned policy revision for custom receive loops.
#[derive(Debug)]
#[must_use]
#[non_exhaustive]
pub struct ScreenedRequest {
    /// Effective action, hypothetical action and decision metadata.
    pub decision: Decision,
    /// Use this snapshot at later stages of the same request.
    pub snapshot: PolicySnapshot,
}

impl fmt::Debug for IngressPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IngressPolicy")
            .field("engine", &self.inner.engine)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl IngressPolicy {
    /// Configure a receiving-adapter label supplied by the application.
    pub fn new(engine: Arc<PolicyEngine>, listener_id: impl Into<Arc<str>>) -> Self {
        Self {
            inner: Arc::new(IngressPolicyInner {
                engine,
                listener_id: listener_id.into(),
                evaluated: AtomicU64::new(0),
                discarded: AtomicU64::new(0),
                would_discard: AtomicU64::new(0),
            }),
            telemetry: None,
        }
    }

    /// Attach a bounded observation scope to this adapter.
    ///
    /// Select a scope from trusted deployment configuration. Use a listener-only
    /// scope when this socket accepts SIP traffic for more than one tenant.
    pub fn with_telemetry(mut self, telemetry: TelemetryScope) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    /// Evaluate a decoded SIP request. Responses continue without screening.
    pub fn screen_message(&self, message: &Message, source: SocketAddr) -> Option<ScreenedRequest> {
        self.screen_on_transport(message, source, TelemetryTransport::Unknown)
    }

    fn screen_on_transport(
        &self,
        message: &Message,
        source: SocketAddr,
        transport: TelemetryTransport,
    ) -> Option<ScreenedRequest> {
        let Message::Request(request) = message else {
            return None;
        };
        let snapshot = self.inner.engine.begin_request();
        let context = IngressContext::new(&self.inner.listener_id, source);
        let decision = snapshot.screen_message(message, &context);
        self.inner.evaluated.fetch_add(1, Ordering::Relaxed);
        if decision.action == Action::Discard {
            self.inner.discarded.fetch_add(1, Ordering::Relaxed);
        }
        if decision.would_action == Some(Action::Discard) {
            self.inner.would_discard.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(telemetry) = &self.telemetry {
            telemetry.record_ingress(&request.method, transport, source.ip(), &decision);
        }
        Some(ScreenedRequest { decision, snapshot })
    }

    /// Sample this adapter's cumulative counts.
    pub fn stats(&self) -> IngressPolicyStats {
        IngressPolicyStats {
            evaluated: self.inner.evaluated.load(Ordering::Relaxed),
            discarded: self.inner.discarded.load(Ordering::Relaxed),
            would_discard: self.inner.would_discard.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn discards(
        &self,
        message: &Message,
        source: SocketAddr,
        transport: TransportType,
    ) -> bool {
        self.screen_on_transport(message, source, transport.into())
            .is_some_and(|screened| screened.decision.action == Action::Discard)
    }
}
