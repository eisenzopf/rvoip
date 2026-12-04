use std::fmt;
use std::sync::Arc;

use rvoip_sip_core::{Method, Request, Uri};
use rvoip_sip_policy::telemetry::{TelemetryScope, TelemetryTransport};
use rvoip_sip_policy::{
    Action, AuthorizationContext, Mode, PolicyEngine, PolicySnapshot, ProvisionedTrunk, RouteFacts,
    RouteOperation, VerifiedPrincipal,
};
use rvoip_sip_transport::TransportRoute;

/// Why the proxy is considering a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProxyRouteOperation {
    /// Forward to a provisioned inbound or outbound destination.
    Forward,
    /// Forward a registration operation.
    Register,
    /// Follow a redirect selected by the proxy application.
    Redirect,
    /// Evaluate a transfer target or forward its REFER.
    Transfer,
}

impl ProxyRouteOperation {
    pub(crate) fn for_request(request: &Request) -> Self {
        match request.method() {
            Method::Register => Self::Register,
            Method::Refer => Self::Transfer,
            _ => Self::Forward,
        }
    }

    fn expected(self) -> &'static [RouteOperation] {
        match self {
            Self::Forward => &[RouteOperation::Inbound, RouteOperation::Relay],
            Self::Register => &[RouteOperation::Register],
            Self::Redirect => &[RouteOperation::Redirect],
            Self::Transfer => &[RouteOperation::Transfer],
        }
    }
}

/// Target being checked at a proxy authorization boundary.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub enum ProxyRouteTarget<'a> {
    /// The effective SIP next hop, before the proxy performs DNS resolution.
    Uri {
        /// Next hop after target and Route processing.
        next_hop: &'a Uri,
    },
    /// Exact socket, selected transport, and authority before dialing.
    Socket(&'a TransportRoute),
    /// Transfer subject taken from the single parsed Refer-To header.
    ReferTo(&'a Uri),
}

/// Input for a trusted application route lookup.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct ProxyRouteLookup<'a> {
    /// Request after routing processing applicable to this lookup.
    pub request: &'a Request,
    /// Authentication fact retained by the incoming transaction.
    pub principal: Option<VerifiedPrincipal<'a>>,
    /// Operation being authorized.
    pub operation: ProxyRouteOperation,
    /// URI, exact socket candidate, or transfer destination being checked.
    pub target: ProxyRouteTarget<'a>,
}

/// Resolve targets and grants from trusted application provisioning.
///
/// The URI, socket, and SIP headers in a lookup describe the proposed
/// operation. Use provisioned route data to classify the destination and
/// grant permission. This synchronous callback runs on the proxy task.
pub trait ProxyRouteResolver: Send + Sync {
    /// Return the resolved route and any exact grant for this operation.
    fn resolve<'a>(&'a self, query: ProxyRouteLookup<'a>) -> RouteFacts<'a>;
}

/// Opt-in proxy route authorization using an application-owned resolver.
#[derive(Clone)]
pub struct ProxyRoutePolicy {
    engine: Arc<PolicyEngine>,
    resolver: Arc<dyn ProxyRouteResolver>,
    telemetry: Option<TelemetryScope>,
}

impl fmt::Debug for ProxyRoutePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyRoutePolicy")
            .field("engine", &self.engine)
            .finish_non_exhaustive()
    }
}

impl ProxyRoutePolicy {
    /// Install a policy engine and synchronous lookups for candidate routes.
    pub fn new(engine: Arc<PolicyEngine>, resolver: Arc<dyn ProxyRouteResolver>) -> Self {
        Self {
            engine,
            resolver,
            telemetry: None,
        }
    }

    /// Observe each evaluated route candidate through a configured scope.
    ///
    /// Use a listener-only scope for a proxy shared by several tenants.
    pub fn with_telemetry(mut self, telemetry: TelemetryScope) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    pub(crate) fn pin(&self, principal: Option<ProvisionedTrunk>) -> ProxyRequestPolicy {
        ProxyRequestPolicy {
            principal,
            snapshot: self.engine.begin_request(),
            resolver: self.resolver.clone(),
            telemetry: self.telemetry.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ProxyRequestPolicy {
    principal: Option<ProvisionedTrunk>,
    snapshot: PolicySnapshot,
    resolver: Arc<dyn ProxyRouteResolver>,
    telemetry: Option<TelemetryScope>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProxyRouteAuthorization {
    Continue,
    Bound,
    Denied,
}

impl ProxyRequestPolicy {
    pub(crate) fn allows(
        &self,
        request: &Request,
        operation: ProxyRouteOperation,
        target: Option<ProxyRouteTarget<'_>>,
    ) -> bool {
        self.authorize(request, operation, target) != ProxyRouteAuthorization::Denied
    }

    pub(crate) fn authorize(
        &self,
        request: &Request,
        operation: ProxyRouteOperation,
        target: Option<ProxyRouteTarget<'_>>,
    ) -> ProxyRouteAuthorization {
        if self.snapshot.mode() == Mode::Disabled {
            return ProxyRouteAuthorization::Continue;
        }
        let principal = self
            .principal
            .as_ref()
            .map(ProvisionedTrunk::verified_principal);
        let facts = match target {
            Some(target) => self.resolver.resolve(ProxyRouteLookup {
                request,
                principal,
                operation,
                target,
            }),
            None => RouteFacts::new(None, None),
        };
        let decision = self.snapshot.authorize_operations(
            &AuthorizationContext::new(principal),
            &facts,
            operation.expected(),
        );
        if let Some(telemetry) = &self.telemetry {
            let transport = match target {
                Some(ProxyRouteTarget::Socket(route)) => route.transport_type.map(Into::into),
                _ => None,
            };
            telemetry.record_authorization(
                &request.method,
                transport.unwrap_or(TelemetryTransport::Unknown),
                None,
                &facts,
                &decision,
            );
        }
        if decision.action != Action::Continue {
            return ProxyRouteAuthorization::Denied;
        }
        if decision.mode == Mode::Enforce && decision.rule_id.is_some() {
            ProxyRouteAuthorization::Bound
        } else {
            ProxyRouteAuthorization::Continue
        }
    }
}
