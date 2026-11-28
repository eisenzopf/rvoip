//! Subscription management for SIP event subscriptions (RFC 6665)
//!
//! This module provides the subscription manager and related types for handling
//! SIP event subscriptions, including subscription lifecycle, refresh timers,
//! event package support, and the admission policy for inbound SUBSCRIBE.

pub mod event_package;
pub mod manager;
pub mod policy;

pub use event_package::{EventPackage, PresencePackage};
pub use manager::SubscriptionManager;
pub use policy::{
    SubscribeAuthorizer, SubscribeDecision, SubscriptionAdmission, SubscriptionPolicy,
    DEFAULT_MAX_SUBSCRIPTIONS, DEFAULT_MAX_SUBSCRIPTIONS_PER_SOURCE,
    DEFAULT_SUBSCRIPTION_MAX_EXPIRES_SECS,
};
