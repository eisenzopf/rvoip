//! Standalone policy evaluation for parsed SIP messages.
//!
//! The application owns framing, parsing and the transport. Supply a parsed
//! message and the listener's observations at ingress. The default engine
//! continues processing with the application's existing checks.
//!
//! ```
//! use std::time::Instant;
//!
//! use rvoip_sip_core::parse_message;
//! use rvoip_sip_policy::{Action, IngressContext, PolicyEngine};
//!
//! let message = parse_message(concat!(
//!     "OPTIONS sip:service@example.invalid SIP/2.0\r\n",
//!     "Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-policy-example\r\n",
//!     "From: <sip:fixture@example.invalid>;tag=fixture\r\n",
//!     "To: <sip:service@example.invalid>\r\n",
//!     "Call-ID: policy-example@example.invalid\r\n",
//!     "CSeq: 1 OPTIONS\r\n",
//!     "Max-Forwards: 70\r\n",
//!     "Content-Length: 0\r\n\r\n",
//! ).as_bytes())?;
//! let ingress = IngressContext::new("inbound", "127.0.0.1:5060".parse()?);
//! let now = Instant::now();
//! let engine = PolicyEngine::with_clock(move || now);
//!
//! let decision = engine.screen_message(&message, &ingress);
//! assert_eq!(decision.action, Action::Continue);
//! assert_eq!(decision.evaluated_at, now);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::net::SocketAddr;
use std::time::Instant;

use rvoip_sip_core::Message;

/// Monotonic time source for policy evaluation.
pub trait Clock: Send + Sync {
    /// Return the current instant in this clock's time domain.
    ///
    /// Provide nondecreasing values from the same time domain for the
    /// lifetime of the engine.
    fn now(&self) -> Instant;
}

impl<F> Clock for F
where
    F: Fn() -> Instant + Send + Sync,
{
    fn now(&self) -> Instant {
        self()
    }
}

/// Listener observations supplied by the caller for one SIP message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct IngressContext<'a> {
    /// Application-defined identity of the receiving listener.
    pub listener_id: &'a str,
    /// Remote socket address observed by the receiving transport.
    pub source: SocketAddr,
}

impl<'a> IngressContext<'a> {
    /// Describe the listener and remote socket for the received message.
    pub fn new(listener_id: &'a str, source: SocketAddr) -> Self {
        Self {
            listener_id,
            source,
        }
    }
}

/// Action returned to the caller after policy evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// Proceed to the application's normal authentication and routing checks.
    Continue,
}

/// Result of screening one SIP message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
#[non_exhaustive]
pub struct Decision {
    /// Action for the caller to apply.
    pub action: Action,
    /// Instant supplied by the engine's clock for this evaluation.
    pub evaluated_at: Instant,
}

/// Evaluates borrowed SIP messages with application-supplied ingress context.
pub struct PolicyEngine {
    clock: Box<dyn Clock>,
}

impl Default for PolicyEngine {
    fn default() -> Self {
        Self::with_clock(Instant::now)
    }
}

impl PolicyEngine {
    /// Create an inert engine using a caller-provided monotonic clock.
    pub fn with_clock(clock: impl Clock + 'static) -> Self {
        Self {
            clock: Box::new(clock),
        }
    }

    /// Screen a decoded SIP message before delivering it to the application.
    ///
    /// The inert engine returns `Action::Continue` for every message and
    /// borrows the message and context only for the duration of the call.
    pub fn screen_message(&self, _message: &Message, _ingress: &IngressContext<'_>) -> Decision {
        Decision {
            action: Action::Continue,
            evaluated_at: self.clock.now(),
        }
    }
}
