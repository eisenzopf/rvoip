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

mod context;
mod pack;

use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use rvoip_sip_core::Message;

pub use context::{
    AuthorizationContext, IngressContext, ResolvedRoute, RouteAccess, RouteFacts, RouteOperation,
    RoutePermission, TransactionContext, TransactionMatch, VerifiedPrincipal,
};
pub use pack::{PolicyPack, Rule, RuleCondition, RuleStageError, Stage};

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

/// Action returned to the caller after policy evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// Proceed to the application's remaining checks for this operation.
    Continue,
    /// Reject the operation before its protected side effects.
    Deny,
}

/// Whether a decision is evaluating a configured policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// The caller uses its existing behavior.
    Disabled,
    /// Apply the configured policy action.
    Enforce,
}

/// Stable reason explaining the action at this stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecisionReason {
    /// No policy pack is installed.
    PolicyDisabled,
    /// No configured rule applies at this stage.
    NoMatchingRule,
    /// The router explicitly resolved a published inbound destination.
    PublicInbound,
    /// The supplied permission matches the verified identity and exact route.
    PermissionGranted,
    /// The router supplied no complete resolved route.
    MissingRoute,
    /// The caller supplied no complete verified identity.
    MissingVerifiedPrincipal,
    /// The application supplied no grant for a protected operation.
    MissingPermission,
    /// The supplied grant belongs to a different principal or route.
    PermissionMismatch,
}

/// Result of evaluating one processing stage.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
#[non_exhaustive]
pub struct Decision {
    /// Stage that produced the action.
    pub stage: Stage,
    /// Effective action for the caller to apply.
    pub action: Action,
    /// Reason that explains the decision.
    pub reason: DecisionReason,
    /// Rule identifier when a configured rule produced the decision.
    pub rule_id: Option<Arc<str>>,
    /// Mode applied to the decision.
    pub mode: Mode,
    /// Active policy revision, if installed.
    pub revision: Option<u64>,
    /// Instant supplied by the engine's clock for this evaluation.
    pub evaluated_at: Instant,
}

/// Evaluates SIP messages and independently supplied application facts.
pub struct PolicyEngine {
    clock: Box<dyn Clock>,
    policy: Option<PolicyPack>,
}

impl fmt::Debug for PolicyEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PolicyEngine")
            .field(
                "revision",
                &self.policy.as_ref().map(|policy| policy.revision),
            )
            .finish_non_exhaustive()
    }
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
            policy: None,
        }
    }

    /// Validate a pack and enable its rule using the system monotonic clock.
    pub fn compile(pack: PolicyPack) -> Result<Self, RuleStageError> {
        Self::compile_with_clock(pack, Instant::now)
    }

    /// Validate a pack before enabling it with a caller-provided clock.
    pub fn compile_with_clock(
        pack: PolicyPack,
        clock: impl Clock + 'static,
    ) -> Result<Self, RuleStageError> {
        pack.validate()?;
        Ok(Self {
            clock: Box::new(clock),
            policy: Some(pack),
        })
    }

    /// Screen a decoded message using only wire data and observed ingress.
    ///
    /// The authorization rule runs after route lookup. It leaves this stage
    /// open and cannot establish identity from the parsed message.
    pub fn screen_message(&self, _message: &Message, _ingress: &IngressContext<'_>) -> Decision {
        self.continue_without_rule(Stage::Ingress)
    }

    /// Evaluate transaction admission using the stack's transaction match.
    ///
    /// An authorization-only pack continues at this stage. The application's
    /// existing transaction and overload checks still run.
    pub fn admit_transaction(&self, _context: &TransactionContext<'_>) -> Decision {
        self.continue_without_rule(Stage::Transaction)
    }

    /// Evaluate the application's verified identity and independently resolved route.
    ///
    /// An installed authorization rule permits published inbound delivery.
    /// Other operations require a grant matching the verified principal and
    /// exact route. The caller applies the result before the protected effect.
    pub fn authorize(
        &self,
        verified: &AuthorizationContext<'_>,
        facts: &RouteFacts<'_>,
    ) -> Decision {
        let Some(policy) = &self.policy else {
            return self.continue_without_rule(Stage::Authorization);
        };

        let reason = match policy.rule.condition {
            RuleCondition::RequireRoutePermission => route_permission_reason(verified, facts),
        };
        let action = match reason {
            DecisionReason::PublicInbound | DecisionReason::PermissionGranted => Action::Continue,
            _ => Action::Deny,
        };
        Decision {
            stage: Stage::Authorization,
            action,
            reason,
            rule_id: Some(Arc::clone(&policy.rule.id)),
            mode: Mode::Enforce,
            revision: Some(policy.revision),
            evaluated_at: self.clock.now(),
        }
    }

    fn continue_without_rule(&self, stage: Stage) -> Decision {
        let (mode, reason, revision) = match &self.policy {
            Some(policy) => (
                Mode::Enforce,
                DecisionReason::NoMatchingRule,
                Some(policy.revision),
            ),
            None => (Mode::Disabled, DecisionReason::PolicyDisabled, None),
        };
        Decision {
            stage,
            action: Action::Continue,
            reason,
            rule_id: None,
            mode,
            revision,
            evaluated_at: self.clock.now(),
        }
    }
}

fn route_permission_reason(
    verified: &AuthorizationContext<'_>,
    facts: &RouteFacts<'_>,
) -> DecisionReason {
    let Some(route) = facts.route.filter(|route| route.is_complete()) else {
        return DecisionReason::MissingRoute;
    };
    if route.admits_anonymous() {
        return DecisionReason::PublicInbound;
    }
    let Some(principal) = verified
        .principal
        .filter(|principal| principal.is_complete())
    else {
        return DecisionReason::MissingVerifiedPrincipal;
    };
    let Some(permission) = facts.permission else {
        return DecisionReason::MissingPermission;
    };
    if permission.matches(principal, route) {
        DecisionReason::PermissionGranted
    } else {
        DecisionReason::PermissionMismatch
    }
}
