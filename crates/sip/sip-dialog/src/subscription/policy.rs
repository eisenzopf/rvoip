//! Admission and resource policy for inbound SUBSCRIBE requests (RFC 6665).
//!
//! An inbound SUBSCRIBE asks this endpoint to act as a notifier: to keep a
//! subscription dialog, an expiry timer and NOTIFY state for a remote party.
//! RFC 6665 §4.2.1.2 leaves the decision to accept a subscription to the
//! notifier's authorization policy. [`SubscriptionPolicy`] is that policy for
//! [`SubscriptionManager`](super::SubscriptionManager):
//!
//! - **Admission.** Which event packages accept new subscriptions. The
//!   default, [`SubscriptionAdmission::RejectAll`], answers every new
//!   subscription with `403 Forbidden`, so an endpoint never becomes a
//!   notifier for anonymous parties unless the application opts in. An
//!   application can opt in per event package
//!   ([`SubscriptionAdmission::EventPackages`]), restore the legacy
//!   accept-everything behaviour ([`SubscriptionAdmission::AcceptAll`]), or
//!   install a [`SubscribeAuthorizer`] that decides each request (for example
//!   after checking credentials or a consent list).
//! - **Expiry clamp.** Granted durations never exceed
//!   [`SubscriptionPolicy::max_expires_secs`].
//! - **Capacity.** At most [`SubscriptionPolicy::max_subscriptions`]
//!   subscriptions exist at once, and at most
//!   [`SubscriptionPolicy::max_subscriptions_per_source`] from one source IP
//!   address. A SUBSCRIBE beyond either cap gets `503 Service Unavailable`
//!   with `Retry-After`.
//!
//! The policy covers subscriptions created by an inbound SUBSCRIBE only. The
//! implicit subscription a REFER creates (RFC 3515) is owned by the REFER
//! transfer path and is not affected.

use async_trait::async_trait;
use rvoip_sip_core::{Request, StatusCode, TypedHeader};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

/// Default cap on a granted subscription duration, in seconds.
pub const DEFAULT_SUBSCRIPTION_MAX_EXPIRES_SECS: u32 = 3600;
/// Default cap on concurrent inbound subscriptions.
pub const DEFAULT_MAX_SUBSCRIPTIONS: usize = 1024;
/// Default cap on concurrent inbound subscriptions from one source IP.
pub const DEFAULT_MAX_SUBSCRIPTIONS_PER_SOURCE: usize = 64;
/// `Retry-After` seconds sent with a `503` when a subscription cap is full.
pub const SUBSCRIPTION_CAPACITY_RETRY_AFTER_SECS: u32 = 60;

/// Which event packages accept new inbound subscriptions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SubscriptionAdmission {
    /// Reject every new subscription with `403 Forbidden` (the default).
    #[default]
    RejectAll,
    /// Accept new subscriptions only for the listed event package names
    /// (for example `"presence"`). Packages not listed get `403 Forbidden`.
    /// A listed package must also be registered with the manager; an
    /// unregistered package still gets `489 Bad Event`.
    EventPackages(Vec<String>),
    /// Accept a new subscription for any registered event package. This is
    /// the behaviour before the policy existed; it lets any party that can
    /// reach the endpoint create subscription state.
    AcceptAll,
}

impl SubscriptionAdmission {
    /// Whether this admission accepts a new subscription to `event_package`.
    pub fn admits(&self, event_package: &str) -> bool {
        match self {
            Self::RejectAll => false,
            Self::EventPackages(packages) => {
                packages.iter().any(|package| package == event_package)
            }
            Self::AcceptAll => true,
        }
    }
}

/// Admission and resource policy for inbound SUBSCRIBE requests.
///
/// The [`Default`] is safe for an endpoint reachable by untrusted parties:
/// new subscriptions are rejected, and the limits below bound the state an
/// opted-in endpoint keeps.
///
/// # Examples
///
/// ```rust
/// use rvoip_sip_dialog::subscription::{SubscriptionAdmission, SubscriptionPolicy};
///
/// // Default: no inbound subscriptions are accepted.
/// let policy = SubscriptionPolicy::default();
/// assert_eq!(policy.admission, SubscriptionAdmission::RejectAll);
/// assert_eq!(policy.max_expires_secs, 3600);
///
/// // Opt in to presence and dialog subscriptions only.
/// let policy = SubscriptionPolicy::default()
///     .accept_event_packages(["presence", "dialog"])
///     .with_max_subscriptions_per_source(16);
/// assert!(policy.admission.admits("presence"));
/// assert!(!policy.admission.admits("message-summary"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SubscriptionPolicy {
    /// Which event packages accept new subscriptions. Default:
    /// [`SubscriptionAdmission::RejectAll`]. Ignored while a
    /// [`SubscribeAuthorizer`] is installed on the manager, which then makes
    /// the decision instead.
    #[serde(default)]
    pub admission: SubscriptionAdmission,

    /// Largest subscription duration granted, in seconds. A SUBSCRIBE asking
    /// for more (or for an event package's longer default) is granted this
    /// value in the `200 OK` `Expires`. Default: 3600. A value of 0 is
    /// treated as 1.
    #[serde(default = "default_max_expires_secs")]
    pub max_expires_secs: u32,

    /// Most inbound subscriptions held at once. A new subscription beyond it
    /// gets `503 Service Unavailable` with `Retry-After`. Default: 1024.
    #[serde(default = "default_max_subscriptions")]
    pub max_subscriptions: usize,

    /// Most inbound subscriptions held at once for one source IP address
    /// (all ports). A new subscription beyond it gets `503 Service
    /// Unavailable` with `Retry-After`. Default: 64. Raise it when every
    /// subscriber reaches this endpoint through one proxy.
    #[serde(default = "default_max_subscriptions_per_source")]
    pub max_subscriptions_per_source: usize,
}

fn default_max_expires_secs() -> u32 {
    DEFAULT_SUBSCRIPTION_MAX_EXPIRES_SECS
}

fn default_max_subscriptions() -> usize {
    DEFAULT_MAX_SUBSCRIPTIONS
}

fn default_max_subscriptions_per_source() -> usize {
    DEFAULT_MAX_SUBSCRIPTIONS_PER_SOURCE
}

impl Default for SubscriptionPolicy {
    fn default() -> Self {
        Self {
            admission: SubscriptionAdmission::RejectAll,
            max_expires_secs: DEFAULT_SUBSCRIPTION_MAX_EXPIRES_SECS,
            max_subscriptions: DEFAULT_MAX_SUBSCRIPTIONS,
            max_subscriptions_per_source: DEFAULT_MAX_SUBSCRIPTIONS_PER_SOURCE,
        }
    }
}

impl SubscriptionPolicy {
    /// The default policy with [`SubscriptionAdmission::AcceptAll`]: accept a
    /// new subscription for any registered event package, as before the
    /// policy existed. The expiry clamp and capacity limits still apply; set
    /// [`Self::with_max_expires_secs`] to `86400` to also restore the old
    /// one-day maximum.
    pub fn accept_all() -> Self {
        Self::default().with_admission(SubscriptionAdmission::AcceptAll)
    }

    /// Replace the admission rule.
    pub fn with_admission(mut self, admission: SubscriptionAdmission) -> Self {
        self.admission = admission;
        self
    }

    /// Accept new subscriptions only for these event packages.
    pub fn accept_event_packages<I, S>(self, packages: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.with_admission(SubscriptionAdmission::EventPackages(
            packages.into_iter().map(Into::into).collect(),
        ))
    }

    /// Set the largest granted subscription duration, in seconds.
    pub fn with_max_expires_secs(mut self, seconds: u32) -> Self {
        self.max_expires_secs = seconds;
        self
    }

    /// Set the most inbound subscriptions held at once.
    pub fn with_max_subscriptions(mut self, max: usize) -> Self {
        self.max_subscriptions = max;
        self
    }

    /// Set the most inbound subscriptions held at once for one source IP.
    pub fn with_max_subscriptions_per_source(mut self, max: usize) -> Self {
        self.max_subscriptions_per_source = max;
        self
    }

    /// The effective duration cap, in seconds (never 0).
    pub(crate) fn effective_max_expires_secs(&self) -> u32 {
        self.max_expires_secs.max(1)
    }
}

/// What a [`SubscribeAuthorizer`] decided for one new subscription.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum SubscribeDecision {
    /// Accept the subscription. The expiry clamp and capacity limits of the
    /// [`SubscriptionPolicy`] still apply.
    Accept,
    /// Reject the subscription with this final status (for example
    /// `403 Forbidden` or `401 Unauthorized`) and any extra headers, such as
    /// a `WWW-Authenticate` challenge. A non-error status is sent as
    /// `403 Forbidden`.
    Reject {
        /// The final response status, 400 to 699.
        status: StatusCode,
        /// Headers added to the rejection, for example `WWW-Authenticate`.
        headers: Vec<TypedHeader>,
    },
}

impl SubscribeDecision {
    /// Reject with `status` and no extra headers.
    pub fn reject(status: StatusCode) -> Self {
        Self::Reject {
            status,
            headers: Vec::new(),
        }
    }

    /// Reject with `status` and the given extra headers.
    pub fn reject_with_headers(status: StatusCode, headers: Vec<TypedHeader>) -> Self {
        Self::Reject { status, headers }
    }
}

/// The application's consent decision for inbound SUBSCRIBE requests.
///
/// Installed with
/// [`SubscriptionManager::set_subscribe_authorizer`](super::SubscriptionManager::set_subscribe_authorizer).
/// While installed it decides every new subscription to a registered event
/// package, instead of [`SubscriptionPolicy::admission`]. It is not consulted
/// for refreshes or removals of a subscription it already accepted.
#[async_trait]
pub trait SubscribeAuthorizer: Send + Sync {
    /// Decide whether to accept the new subscription `request` received from
    /// `source` for `event_package`.
    async fn authorize(
        &self,
        request: &Request,
        source: SocketAddr,
        event_package: &str,
    ) -> SubscribeDecision;
}
