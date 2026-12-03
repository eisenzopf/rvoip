use std::fmt;
use std::sync::Arc;

use rvoip_sip_policy::{
    AuthorizationContext, Decision, Mode, PolicyEngine, PolicySnapshot, RouteFacts, RouteOperation,
    VerifiedPrincipal,
};
use rvoip_sip_registrar::{api::RegisterAuthentication, AddressOfRecord};

use crate::auth::SipDigestPolicyBindings;

/// Resolves registration permissions for a canonical address of record.
pub trait SipRegistrationRouteResolver: Send + Sync {
    /// Return the route and permission for the exact AOR this request would write.
    fn resolve<'a>(
        &'a self,
        aor: &'a AddressOfRecord,
        principal: Option<VerifiedPrincipal<'a>>,
    ) -> RouteFacts<'a>;
}

/// Opt-in policy for network REGISTER before the bundled registrar writes a binding.
#[derive(Clone)]
pub struct SipRegistrationPolicy {
    engine: Arc<PolicyEngine>,
    bindings: SipDigestPolicyBindings,
    resolver: Arc<dyn SipRegistrationRouteResolver>,
}

impl fmt::Debug for SipRegistrationPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SipRegistrationPolicy")
            .field("engine", &self.engine)
            .finish_non_exhaustive()
    }
}

impl SipRegistrationPolicy {
    /// Configure trusted account bindings and a route resolver.
    ///
    /// The engine's `RequireRoutePermission` rule evaluates the exact REGISTER
    /// operation. The registrar's Digest verifier and SIP response handling
    /// remain authoritative for challenges.
    pub fn new(
        engine: Arc<PolicyEngine>,
        bindings: SipDigestPolicyBindings,
        resolver: impl SipRegistrationRouteResolver + 'static,
    ) -> Self {
        Self {
            engine,
            bindings,
            resolver: Arc::new(resolver),
        }
    }

    pub(crate) fn begin_request(&self) -> PolicySnapshot {
        self.engine.begin_request()
    }

    pub(crate) fn authorize(
        &self,
        snapshot: &PolicySnapshot,
        aor: &AddressOfRecord,
        authentication: &RegisterAuthentication,
    ) -> Decision {
        let principal = match authentication {
            RegisterAuthentication::Verified(proof) => self
                .bindings
                .resolve_verified_account(proof.realm(), proof.username())
                .map(|trunk| trunk.verified_principal()),
            _ => None,
        };
        let facts = if snapshot.mode() == Mode::Disabled {
            RouteFacts::new(None, None)
        } else {
            self.resolver.resolve(aor, principal)
        };
        snapshot.authorize_operations(
            &AuthorizationContext::new(principal),
            &facts,
            &[RouteOperation::Register],
        )
    }
}
