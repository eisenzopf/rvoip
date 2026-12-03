use rvoip_sip_core::Message;
use rvoip_sip_policy::{Action, Decision, IngressContext, PolicyEngine, PolicySnapshot};
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Parsed-request screen for a single receiving adapter.
///
/// Each adapter can have its own listener label and share an engine with
/// other adapters. Clones of this value share its counters. Installing it on a
/// native transport covers decoded requests on both accepted and managed
/// dialed flows through that transport.
#[derive(Clone)]
pub struct IngressPolicy(Arc<IngressPolicyInner>);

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
            .field("engine", &self.0.engine)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl IngressPolicy {
    /// Configure a receiving-adapter label supplied by the application.
    pub fn new(engine: Arc<PolicyEngine>, listener_id: impl Into<Arc<str>>) -> Self {
        Self(Arc::new(IngressPolicyInner {
            engine,
            listener_id: listener_id.into(),
            evaluated: AtomicU64::new(0),
            discarded: AtomicU64::new(0),
            would_discard: AtomicU64::new(0),
        }))
    }

    /// Evaluate a decoded SIP request. Responses continue without screening.
    pub fn screen_message(&self, message: &Message, source: SocketAddr) -> Option<ScreenedRequest> {
        let Message::Request(_) = message else {
            return None;
        };
        let snapshot = self.0.engine.begin_request();
        let context = IngressContext::new(&self.0.listener_id, source);
        let decision = snapshot.screen_message(message, &context);
        self.0.evaluated.fetch_add(1, Ordering::Relaxed);
        if decision.action == Action::Discard {
            self.0.discarded.fetch_add(1, Ordering::Relaxed);
        }
        if decision.would_action == Some(Action::Discard) {
            self.0.would_discard.fetch_add(1, Ordering::Relaxed);
        }
        Some(ScreenedRequest { decision, snapshot })
    }

    /// Sample this adapter's cumulative counts.
    pub fn stats(&self) -> IngressPolicyStats {
        IngressPolicyStats {
            evaluated: self.0.evaluated.load(Ordering::Relaxed),
            discarded: self.0.discarded.load(Ordering::Relaxed),
            would_discard: self.0.would_discard.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn discards(&self, message: &Message, source: SocketAddr) -> bool {
        self.screen_message(message, source)
            .is_some_and(|screened| screened.decision.action == Action::Discard)
    }
}
