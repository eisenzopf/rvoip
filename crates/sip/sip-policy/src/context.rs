use std::fmt;
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

/// Listener observations supplied by the transport adapter for one SIP message.
#[derive(Clone, Copy, PartialEq, Eq)]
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

impl fmt::Debug for IngressContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IngressContext").finish_non_exhaustive()
    }
}

/// Result of transaction lookup, supplied by the transaction owner.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TransactionMatch {
    /// The stack classified the message as a new transaction.
    New,
    /// The message belongs to an existing transaction.
    Existing,
    /// The stack identified a retransmission of an existing request.
    Retransmission,
    /// Transaction lookup found no match for a message that required one.
    Unmatched,
}

/// Transport observations and a transaction-layer classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TransactionContext<'a> {
    /// Transport observations for this message.
    pub ingress: &'a IngressContext<'a>,
    /// The matching result established by the transaction layer.
    pub transaction: TransactionMatch,
}

impl<'a> TransactionContext<'a> {
    /// Supply the observed ingress context and a stack-determined match.
    pub fn new(ingress: &'a IngressContext<'a>, transaction: TransactionMatch) -> Self {
        Self {
            ingress,
            transaction,
        }
    }
}

/// Identity verified by the caller's authentication system.
///
/// Issuer, tenant, and subject together identify the authenticated principal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct VerifiedPrincipal<'a> {
    issuer: &'a str,
    tenant_id: &'a str,
    subject: &'a str,
}

impl<'a> VerifiedPrincipal<'a> {
    /// Construct from canonical identifiers after successful verification.
    ///
    /// Use the authenticated identity returned by the application verifier.
    /// SIP header values are caller assertions and cannot establish this fact.
    pub fn new(issuer: &'a str, tenant_id: &'a str, subject: &'a str) -> Self {
        Self {
            issuer,
            tenant_id,
            subject,
        }
    }

    /// Canonical issuer of this verified identity.
    pub fn issuer(self) -> &'a str {
        self.issuer
    }

    /// Tenant that owns this verified identity.
    pub fn tenant_id(self) -> &'a str {
        self.tenant_id
    }

    /// Canonical account or trunk identifier in the issuer and tenant namespace.
    pub fn subject(self) -> &'a str {
        self.subject
    }

    pub(crate) fn canonical_parts(self) -> (&'a str, &'a str, &'a str) {
        (self.issuer, self.tenant_id, self.subject)
    }

    pub(crate) fn is_complete(self) -> bool {
        !self.issuer.is_empty() && !self.tenant_id.is_empty() && !self.subject.is_empty()
    }
}

impl fmt::Debug for VerifiedPrincipal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedPrincipal").finish_non_exhaustive()
    }
}

/// The authenticated identity available at the authorization stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AuthorizationContext<'a> {
    /// Verified principal for this operation, if authentication succeeded.
    pub principal: Option<VerifiedPrincipal<'a>>,
}

impl<'a> AuthorizationContext<'a> {
    /// Supply the authentication result for the requested operation.
    pub fn new(principal: Option<VerifiedPrincipal<'a>>) -> Self {
        Self { principal }
    }
}

/// Application operation for which a destination was resolved.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RouteOperation {
    /// Deliver to an inbound destination.
    Inbound,
    /// Register or update a contact.
    Register,
    /// Relay to an outbound destination.
    Relay,
    /// Transfer a call to another destination.
    Transfer,
    /// Follow a redirected destination.
    Redirect,
}

/// Access classification configured by the route resolver.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RouteAccess {
    /// A published inbound destination can accept anonymous delivery.
    Public,
    /// The operation requires an explicit verified grant.
    Protected,
}

/// Exact destination and operation resolved by the application router.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ResolvedRoute<'a> {
    tenant_id: &'a str,
    destination_id: &'a str,
    operation: RouteOperation,
    access: RouteAccess,
}

impl<'a> ResolvedRoute<'a> {
    /// Describe the resolved route using the application's canonical keys.
    pub fn new(
        tenant_id: &'a str,
        destination_id: &'a str,
        operation: RouteOperation,
        access: RouteAccess,
    ) -> Self {
        Self {
            tenant_id,
            destination_id,
            operation,
            access,
        }
    }

    pub(crate) fn is_complete(self) -> bool {
        !self.tenant_id.is_empty() && !self.destination_id.is_empty()
    }

    pub(crate) fn tenant_id(self) -> &'a str {
        self.tenant_id
    }

    pub(crate) fn destination_id(self) -> &'a str {
        self.destination_id
    }

    pub(crate) fn access(self) -> RouteAccess {
        self.access
    }

    pub(crate) fn operation(self) -> RouteOperation {
        self.operation
    }

    pub(crate) fn admits_anonymous(self) -> bool {
        self.access == RouteAccess::Public && self.operation == RouteOperation::Inbound
    }
}

impl fmt::Debug for ResolvedRoute<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedRoute")
            .field("operation", &self.operation)
            .field("access", &self.access)
            .finish_non_exhaustive()
    }
}

/// Immutable grant for an exact verified principal and resolved route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoutePermission<'a> {
    principal: VerifiedPrincipal<'a>,
    route: ResolvedRoute<'a>,
}

impl<'a> RoutePermission<'a> {
    /// Record the grant after the application has checked its route permissions.
    ///
    /// The engine compares the issuer, tenant, subject, destination, operation
    /// and access classification. Equality uses the application's canonical
    /// keys, so changes to a SIP URI or header cannot update this grant.
    pub fn new(principal: VerifiedPrincipal<'a>, route: ResolvedRoute<'a>) -> Self {
        Self { principal, route }
    }

    pub(crate) fn matches(
        self,
        principal: VerifiedPrincipal<'a>,
        route: ResolvedRoute<'a>,
    ) -> bool {
        principal.tenant_id == route.tenant_id && self.principal == principal && self.route == route
    }
}

/// Independently resolved destination and route permission for authorization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RouteFacts<'a> {
    /// The route that the application would use if policy continues.
    pub route: Option<ResolvedRoute<'a>>,
    /// A grant issued by the application for the verified caller and route.
    pub permission: Option<RoutePermission<'a>>,
}

impl<'a> RouteFacts<'a> {
    /// Supply the route lookup result and the application's exact grant.
    pub fn new(route: Option<ResolvedRoute<'a>>, permission: Option<RoutePermission<'a>>) -> Self {
        Self { route, permission }
    }
}
