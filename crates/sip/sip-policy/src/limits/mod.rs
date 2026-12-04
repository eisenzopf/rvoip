use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::BuildHasher;

use crate::VerifiedPrincipal;

mod concurrency;
mod rate;

pub use concurrency::{
    ConcurrencyDenied, ConcurrencyLimiter, ConcurrencyPermit, ConcurrencyStats,
    MAX_CONCURRENCY_PERMITS,
};
pub use rate::{
    RateDecision, RateLimit, RateLimiter, RateLimiterConfig, RateLimiterStats, MAX_RATE_KEYS,
};

/// Maximum UTF-8 byte length of each trusted issuer, tenant, and subject identifier.
pub const MAX_PRINCIPAL_COMPONENT_BYTES: usize = 256;

/// Invalid configuration for a local rate or concurrency limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LimitConfigError {
    /// A rate needs a positive token count, refill interval, and burst.
    InvalidRate,
    /// Idle time before a rate key can expire must be positive.
    InvalidIdleTimeout,
    /// The requested rate table exceeds the supported key bound.
    RateKeyCapacity,
    /// Concurrency limits must satisfy `0 < per_principal <= global`
    /// and keep the global limit within [`MAX_CONCURRENCY_PERMITS`].
    InvalidConcurrency,
}

impl fmt::Display for LimitConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRate => f.write_str("rate token count, interval, and burst must be positive"),
            Self::InvalidIdleTimeout => f.write_str("rate key idle timeout must be positive"),
            Self::RateKeyCapacity => write!(f, "rate key capacity must be at most {MAX_RATE_KEYS}"),
            Self::InvalidConcurrency => write!(
                f,
                "concurrency limits must satisfy 0 < per_principal <= global <= {MAX_CONCURRENCY_PERMITS}"
            ),
        }
    }
}

impl std::error::Error for LimitConfigError {}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct PrincipalKey([u64; 2]);

#[derive(Default)]
struct PrincipalKeys([RandomState; 2]);

impl PrincipalKeys {
    fn key(&self, principal: VerifiedPrincipal<'_>) -> Option<PrincipalKey> {
        let parts = principal.canonical_parts();
        if [parts.0, parts.1, parts.2]
            .into_iter()
            .any(|part| part.is_empty() || part.len() > MAX_PRINCIPAL_COMPONENT_BYTES)
        {
            return None;
        }

        // Keep trusted identity strings out of retained quota state. A
        // fingerprint collision makes two identities share a budget.
        Some(PrincipalKey([
            self.0[0].hash_one(parts),
            self.0[1].hash_one(parts),
        ]))
    }
}
