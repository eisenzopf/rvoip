use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use rvoip_infra_common::events::cross_crate::SipTransportContext;
use rvoip_sip_core::Method;
use rvoip_sip_policy::auth_failure::{AuthFailureObserver, AuthFailureScope};
use rvoip_sip_policy::telemetry::{TelemetryAuthOutcome, TelemetryScope, TelemetryTransport};
use rvoip_sip_policy::{
    AuthorizationContext, Decision, Mode, PolicyEngine, PolicySnapshot, RouteFacts, RouteOperation,
    VerifiedPrincipal,
};
use rvoip_sip_registrar::{
    api::{FailedRegisterDigestTarget, RegisterAuthentication},
    AddressOfRecord,
};

use crate::auth::digest_policy::DigestFailureObserver;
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
    auth_failure_observer: Option<DigestFailureObserver>,
    telemetry: Option<TelemetryScope>,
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
            auth_failure_observer: None,
            telemetry: None,
        }
    }

    /// Observe completed Digest failures on this tenant's registrar listener.
    ///
    /// The host supplies the listener and tenant scope from its configuration.
    /// Statistics and alerts have no effect on challenges, authorization or writes.
    pub fn with_auth_failure_observer(
        mut self,
        scope: AuthFailureScope,
        observer: Arc<AuthFailureObserver>,
    ) -> crate::errors::Result<Self> {
        self.bindings.validate_tenant(scope.tenant_id())?;
        self.auth_failure_observer = Some(DigestFailureObserver::new(scope, observer));
        Ok(self)
    }

    /// Observe native REGISTER authentication and route decisions.
    ///
    /// Tenant-scoped export requires the installed account bindings to belong
    /// to that tenant. For a mixed-tenant registrar use a listener-only scope.
    pub fn with_telemetry(mut self, telemetry: TelemetryScope) -> crate::errors::Result<Self> {
        self.bindings.validate_telemetry_scope(&telemetry)?;
        self.telemetry = Some(telemetry);
        Ok(self)
    }

    pub(crate) fn observe_authentication(
        &self,
        context: Option<&SipTransportContext>,
        authentication: &RegisterAuthentication,
        credential_present: bool,
        failed_proof: bool,
        stale_challenge: bool,
    ) {
        if self.telemetry.is_none() {
            return;
        }
        let outcome = match authentication {
            RegisterAuthentication::Anonymous => TelemetryAuthOutcome::Anonymous,
            RegisterAuthentication::Verified(_) => TelemetryAuthOutcome::Authenticated,
            RegisterAuthentication::Challenge(_) if failed_proof => {
                TelemetryAuthOutcome::VerifiedFailure
            }
            RegisterAuthentication::Challenge(_) if !credential_present => {
                TelemetryAuthOutcome::InitialChallenge
            }
            RegisterAuthentication::Challenge(_) if stale_challenge => {
                TelemetryAuthOutcome::StaleChallenge
            }
            _ => TelemetryAuthOutcome::Rejected,
        };
        self.record_authentication(context, outcome);
    }

    pub(crate) fn record_authentication(
        &self,
        context: Option<&SipTransportContext>,
        outcome: TelemetryAuthOutcome,
    ) {
        if let Some(telemetry) = &self.telemetry {
            let (transport, source) = telemetry_transport(context);
            if let Some(source) = source {
                telemetry.record_authentication(&Method::Register, transport, source, outcome);
            }
        }
    }

    pub(crate) fn observe_failed_proof(
        &self,
        context: Option<&SipTransportContext>,
        failed_target: &FailedRegisterDigestTarget,
    ) {
        let (Some(observer), Some(context)) = (&self.auth_failure_observer, context) else {
            return;
        };
        let Ok(remote) = context.remote_addr.parse::<SocketAddr>() else {
            return;
        };
        let target = self
            .bindings
            .resolve_verified_account(failed_target.realm(), failed_target.username());
        // The authoritative registrar dispatch consumes ingress metadata
        // once. Retransmissions stay with the existing server transaction.
        observer.record_committed(remote.ip(), target);
    }

    pub(crate) fn begin_request(&self) -> PolicySnapshot {
        self.engine.begin_request()
    }

    pub(crate) fn authorize(
        &self,
        snapshot: &PolicySnapshot,
        aor: &AddressOfRecord,
        authentication: &RegisterAuthentication,
        transport_context: Option<&SipTransportContext>,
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
        let decision = snapshot.authorize_operations(
            &AuthorizationContext::new(principal),
            &facts,
            &[RouteOperation::Register],
        );
        if let Some(telemetry) = &self.telemetry {
            let (transport, source) = telemetry_transport(transport_context);
            telemetry.record_authorization(&Method::Register, transport, source, &facts, &decision);
        }
        decision
    }
}

fn telemetry_transport(
    context: Option<&SipTransportContext>,
) -> (TelemetryTransport, Option<IpAddr>) {
    let Some(context) = context else {
        return (TelemetryTransport::Unknown, None);
    };
    let transport = match context.transport.as_str() {
        "UDP" | "Udp" => TelemetryTransport::Udp,
        "TCP" | "Tcp" => TelemetryTransport::Tcp,
        "TLS" | "Tls" => TelemetryTransport::Tls,
        "WS" | "Ws" => TelemetryTransport::Ws,
        "WSS" | "Wss" => TelemetryTransport::Wss,
        _ => TelemetryTransport::Unknown,
    };
    let source = context
        .remote_addr
        .parse::<SocketAddr>()
        .ok()
        .map(|remote| remote.ip());
    (transport, source)
}
