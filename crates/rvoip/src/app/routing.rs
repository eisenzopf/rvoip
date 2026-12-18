//! Where calls go: the router that admits and assigns each caller, and the
//! directory that says how to reach an employee.

use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::pin;
use std::task::Poll;

use async_trait::async_trait;
use rvoip_core::adapter::RejectReason as CoreRejectReason;
use rvoip_core::ids::{ConnectionId, TenantId};

use super::{CallerInfo, Transport, VoiceRoutingPolicy};

/// Decides, for each caller, whether the app takes the call and which
/// employee it is assigned to.
///
/// The router runs in the caller's own task, before the app opens the call's
/// Conversation, so a slow lookup delays only that caller. It has
/// [`RvoipAppBuilder::router_timeout`](super::RvoipAppBuilder::router_timeout)
/// to decide (5 seconds by default). A router that runs out of time, or
/// panics, turns the caller away as [`RejectReason::Unavailable`].
///
/// [`AssignmentPolicy`] is the built-in router. With no router, every caller
/// the limits allow is taken and none is assigned.
#[async_trait]
pub trait CallRouter: Send + Sync {
    /// Decide what to do with `call`.
    async fn route(&self, call: &IncomingCall) -> CallDecision;
}

/// A caller the app has not taken yet, as a [`CallRouter`] sees it.
///
/// `Debug` shows only which parts of the caller are present.
#[derive(Debug)]
pub struct IncomingCall {
    pub(super) connection_id: ConnectionId,
    pub(super) tenant: TenantId,
    pub(super) caller: CallerInfo,
}

impl IncomingCall {
    /// The caller's connection.
    pub fn connection_id(&self) -> &ConnectionId {
        &self.connection_id
    }

    /// The tenant the call will belong to: the caller's authenticated tenant,
    /// or the app's.
    pub fn tenant(&self) -> &TenantId {
        &self.tenant
    }

    /// Who is calling: transport, identity and what they dialed.
    pub fn caller(&self) -> &CallerInfo {
        &self.caller
    }
}

/// What a [`CallRouter`] decided.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CallDecision {
    /// Take the call.
    Accept {
        /// The employee the call is assigned to, if any. It must be allowed
        /// by the app's [`EmployeePolicy`](super::EmployeePolicy); a caller
        /// assigned to anyone else is turned away as
        /// [`RejectReason::Unavailable`].
        assign_to: Option<String>,
    },
    /// Turn the caller away.
    Reject(RejectReason),
}

impl CallDecision {
    /// Take the call without assigning it.
    pub fn accept() -> Self {
        Self::Accept { assign_to: None }
    }

    /// Take the call and assign it to `employee`.
    pub fn assign_to(employee: impl Into<String>) -> Self {
        Self::Accept {
            assign_to: Some(employee.into()),
        }
    }
}

/// Why a [`CallRouter`] turned a caller away. Each reason has a fixed status
/// on every transport, and nothing the router writes reaches the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RejectReason {
    /// Everyone who could take the call is busy. SIP `486 Busy Here`.
    Busy,
    /// Nobody can take the call now; the caller may try again later. SIP
    /// `503 Service Unavailable`.
    Unavailable,
    /// This caller may not call here. SIP `403 Forbidden`.
    Forbidden,
    /// Nothing answers to what the caller dialed. SIP `404 Not Found`.
    NotFound,
}

impl RejectReason {
    pub(super) fn to_core(self) -> CoreRejectReason {
        match self {
            Self::Busy => CoreRejectReason::Busy,
            Self::Unavailable => CoreRejectReason::ServiceUnavailable {
                retry_after_secs: None,
            },
            Self::Forbidden => CoreRejectReason::Forbidden,
            Self::NotFound => CoreRejectReason::NotFound,
        }
    }
}

/// Run `router` for `call`, turning a panic into
/// [`RejectReason::Unavailable`]. The caller bounds the time.
pub(super) async fn route(router: &dyn CallRouter, call: &IncomingCall) -> CallDecision {
    let mut routing = pin!(router.route(call));
    std::future::poll_fn(|context| {
        match catch_unwind(AssertUnwindSafe(|| routing.as_mut().poll(context))) {
            Ok(poll) => poll,
            Err(_) => {
                tracing::error!(
                    connection_id = %call.connection_id,
                    "call router panicked; turning the caller away"
                );
                Poll::Ready(CallDecision::Reject(RejectReason::Unavailable))
            }
        }
    })
    .await
}

/// Conversation assignment policy: the built-in [`CallRouter`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum AssignmentPolicy {
    /// Take every call and assign it to the named employee.
    Fixed(String),
}

impl AssignmentPolicy {
    /// Take every call and assign it to `employee`.
    pub fn fixed(employee: impl Into<String>) -> Self {
        Self::Fixed(employee.into())
    }
}

#[async_trait]
impl CallRouter for AssignmentPolicy {
    async fn route(&self, _call: &IncomingCall) -> CallDecision {
        match self {
            Self::Fixed(employee) => CallDecision::assign_to(employee.clone()),
        }
    }
}

/// How an employee can be reached for voice.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EmployeeContact {
    /// A SIP address-of-record, dialed at the contact it registered.
    SipAor(String),
    /// A WebRTC or UCTP connection the employee already has open.
    ActiveConnection {
        /// Transport of the connection.
        transport: Transport,
        /// The connection.
        connection_id: ConnectionId,
    },
}

/// Says how to reach an employee for voice.
///
/// The built-in directory is used unless
/// [`RvoipAppBuilder::directory`](super::RvoipAppBuilder::directory) sets
/// another. The app tells the directory about every contact it learns, and
/// about every employee connection that ends; a directory that keeps its own
/// records may ignore both.
#[async_trait]
pub trait EmployeeDirectory: Send + Sync {
    /// The contact to ring or bridge for `employee`, preferring transports in
    /// the order `policy` lists them. `None` when the employee cannot be
    /// reached.
    async fn resolve(&self, employee: &str, policy: &VoiceRoutingPolicy)
        -> Option<EmployeeContact>;

    /// The app learned a contact for `employee`: a SIP address-of-record for
    /// each named employee when SIP is configured, and each connection passed
    /// to [`RvoipApp::register_employee_connection`](super::RvoipApp::register_employee_connection).
    fn contact_added(&self, employee: &str, contact: EmployeeContact) {
        let _ = (employee, contact);
    }

    /// A connection has ended. Called for every connection that ends, from
    /// the app's event dispatcher, so it must return at once and never block.
    fn connection_ended(&self, connection_id: &ConnectionId) {
        let _ = connection_id;
    }
}
