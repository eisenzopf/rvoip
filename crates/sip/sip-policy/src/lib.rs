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
mod user_agent;

use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use rvoip_sip_core::Message;
use serde::Deserialize;

use pack::CompiledPack;
use user_agent::Products;

pub use context::{
    AuthorizationContext, IngressContext, ResolvedRoute, RouteAccess, RouteFacts, RouteOperation,
    RoutePermission, TransactionContext, TransactionMatch, VerifiedPrincipal,
};
pub use pack::{
    PackError, PolicyPack, Rule, RuleCondition, RuleScope, RuleStageError, Stage,
    MAX_IDENTIFIER_BYTES, MAX_PACK_BYTES, MAX_PRIORITY, MAX_RULES, MAX_TOKEN_BYTES, SCHEMA_VERSION,
};
pub use user_agent::{MAX_SCREENED_HEADERS, MAX_USER_AGENT_BYTES, MAX_USER_AGENT_VALUES};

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
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Action {
    /// Proceed to the application's remaining checks for this operation.
    Continue,
    /// Silently discard a message at ingress.
    Discard,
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
    /// A configured User-Agent product matched.
    UserAgentProduct,
    /// A request exceeded an applicable ingress rule's inspection budget.
    InspectionLimit,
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
    policy: Option<CompiledPack>,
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

    /// Compile a pack for evaluation using the system monotonic clock.
    pub fn compile(pack: PolicyPack) -> Result<Self, PackError> {
        Self::compile_with_clock(pack, Instant::now)
    }

    /// Compile a pack for evaluation using a caller-provided clock.
    pub fn compile_with_clock(
        pack: PolicyPack,
        clock: impl Clock + 'static,
    ) -> Result<Self, PackError> {
        let policy = pack.compile()?;
        Ok(Self {
            clock: Box::new(clock),
            policy: Some(policy),
        })
    }

    /// Screen a decoded SIP request using the ingress listener and typed headers.
    ///
    /// An applicable User-Agent rule can inspect the request up to the
    /// documented bounds. Generic values that the SIP parser preserved without
    /// a typed User-Agent are outside product matching. Requests over the
    /// inspection limits continue with
    /// [`DecisionReason::InspectionLimit`] for the application's handling.
    pub fn screen_message(&self, message: &Message, ingress: &IngressContext<'_>) -> Decision {
        let (Some(policy), Message::Request(request)) = (&self.policy, message) else {
            return self.continue_without_rule(Stage::Ingress);
        };
        let mut relevant = policy
            .ingress_rules
            .iter()
            .filter(|rule| rule.scope.contains(ingress.listener_id))
            .peekable();
        if relevant.peek().is_none() {
            return self.continue_without_rule(Stage::Ingress);
        }
        let Some(products) = Products::inspect(request) else {
            return self.decision(
                Stage::Ingress,
                Action::Continue,
                DecisionReason::InspectionLimit,
                None,
            );
        };
        let Some(rule) =
            relevant.find(|rule| products.contains(&rule.product, rule.version.as_deref()))
        else {
            return self.continue_without_rule(Stage::Ingress);
        };
        self.decision(
            Stage::Ingress,
            rule.action,
            DecisionReason::UserAgentProduct,
            Some(Arc::clone(&rule.id)),
        )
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
        let Some(rule_id) = self
            .policy
            .as_ref()
            .and_then(|policy| policy.authorization_rule_id.as_ref())
        else {
            return self.continue_without_rule(Stage::Authorization);
        };

        let reason = route_permission_reason(verified, facts);
        let action = match reason {
            DecisionReason::PublicInbound | DecisionReason::PermissionGranted => Action::Continue,
            _ => Action::Deny,
        };
        self.decision(
            Stage::Authorization,
            action,
            reason,
            Some(Arc::clone(rule_id)),
        )
    }

    fn continue_without_rule(&self, stage: Stage) -> Decision {
        let reason = if self.policy.is_some() {
            DecisionReason::NoMatchingRule
        } else {
            DecisionReason::PolicyDisabled
        };
        self.decision(stage, Action::Continue, reason, None)
    }

    fn decision(
        &self,
        stage: Stage,
        action: Action,
        reason: DecisionReason,
        rule_id: Option<Arc<str>>,
    ) -> Decision {
        let revision = self.policy.as_ref().map(|policy| policy.revision);
        Decision {
            stage,
            action,
            reason,
            rule_id,
            mode: if revision.is_some() {
                Mode::Enforce
            } else {
                Mode::Disabled
            },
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
