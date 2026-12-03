use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::{Clock, VerifiedPrincipal};

use super::{LimitConfigError, PrincipalKey, PrincipalKeys};

/// Largest number of keyed buckets one [`RateLimiter`] can track.
pub const MAX_RATE_KEYS: usize = 65_536;

const MAX_EXPIRATIONS_PER_CHECK: usize = 8;

/// A continuously refilled token bucket that charges one token at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimit {
    tokens: u32,
    interval: Duration,
    burst: u32,
}

impl RateLimit {
    /// Refill `tokens` per `interval`, with at most `burst` available at once.
    /// New buckets start full. All three values must be positive.
    pub fn new(tokens: u32, interval: Duration, burst: u32) -> Result<Self, LimitConfigError> {
        if tokens == 0 || interval.is_zero() || burst == 0 {
            return Err(LimitConfigError::InvalidRate);
        }
        Ok(Self {
            tokens,
            interval,
            burst,
        })
    }

    // Credit is expressed in units of one token divided by interval.as_nanos().
    // A nanosecond of elapsed time earns exactly tokens credit units.
    fn capacity(self) -> u128 {
        self.interval.as_nanos() * u128::from(self.burst)
    }

    fn full(self, now: u128) -> Bucket {
        Bucket {
            credit: self.capacity(),
            updated_at: now,
        }
    }

    fn charge(self, bucket: Bucket, now: u128) -> Option<Bucket> {
        let refill = (now - bucket.updated_at).saturating_mul(u128::from(self.tokens));
        let available = bucket.credit.saturating_add(refill).min(self.capacity());
        Some(Bucket {
            credit: available.checked_sub(self.interval.as_nanos())?,
            updated_at: now,
        })
    }

    fn full_after(self, charged: Bucket) -> u128 {
        (self.capacity() - charged.credit).div_ceil(u128::from(self.tokens))
    }
}

/// Mandatory aggregate budget and optional keyed tracking for a rate limiter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimiterConfig {
    aggregate: RateLimit,
    per_key: RateLimit,
    max_keys: usize,
    idle_timeout: Duration,
}

impl RateLimiterConfig {
    /// Set the aggregate and per-key limits. A zero key cap selects aggregate
    /// fallback for all valid keys. An expired key must be idle for at least
    /// `idle_timeout` and its bucket must have refilled to the full burst.
    pub fn new(
        aggregate: RateLimit,
        per_key: RateLimit,
        max_keys: usize,
        idle_timeout: Duration,
    ) -> Result<Self, LimitConfigError> {
        if max_keys > MAX_RATE_KEYS {
            return Err(LimitConfigError::RateKeyCapacity);
        }
        if idle_timeout.is_zero() {
            return Err(LimitConfigError::InvalidIdleTimeout);
        }
        Ok(Self {
            aggregate,
            per_key,
            max_keys,
            idle_timeout,
        })
    }
}

/// Result of charging a single observed source or verified principal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
#[non_exhaustive]
pub enum RateDecision {
    /// Both budgets admitted and charged the request.
    Allowed,
    /// The aggregate admitted and charged the request while key tracking was full.
    AllowedAggregateFallback,
    /// The aggregate budget is exhausted.
    AggregateLimited,
    /// The applicable keyed budget is exhausted.
    KeyLimited,
    /// One or more trusted principal identifiers are empty or too long.
    InvalidPrincipal,
}

/// Fixed-cardinality diagnostics for one local rate limiter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RateLimiterStats {
    /// Number of currently retained keyed buckets, after lazy expiry.
    pub tracked_keys: usize,
    /// Attempts using a valid key absent from a full table, including
    /// attempts subsequently denied by the aggregate budget.
    pub saturation_count: u64,
}

/// One local aggregate and keyed rate budget.
///
/// Use separate instances for different receive listeners or for independently
/// budgeted ingress and post-authentication work. A successful charge always
/// uses the aggregate budget. A denied charge consumes neither budget.
/// Instances hold their own state independent of rule-pack revisions.
pub struct RateLimiter {
    config: RateLimiterConfig,
    clock: Box<dyn Clock>,
    epoch: Instant,
    principals: PrincipalKeys,
    state: Mutex<RateState>,
}

impl fmt::Debug for RateLimiter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RateLimiter")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum RateKey {
    Source(IpAddr),
    Principal(PrincipalKey),
}

#[derive(Clone, Copy)]
struct Bucket {
    credit: u128,
    updated_at: u128,
}

#[derive(Clone, Copy)]
struct KeyBucket {
    bucket: Bucket,
    expires_at: u128,
}

struct RateState {
    now: u128,
    aggregate: Bucket,
    keys: HashMap<RateKey, KeyBucket>,
    expiries: BTreeSet<(u128, RateKey)>,
    saturation_count: u64,
}

impl RateState {
    fn expire(&mut self, limit: usize) {
        for _ in 0..limit {
            let Some(&(expires_at, key)) = self.expiries.first() else {
                break;
            };
            if expires_at > self.now {
                break;
            }
            self.expiries.pop_first();
            self.keys.remove(&key);
        }
    }
}

impl RateLimiter {
    /// Create one full aggregate bucket using the supplied monotonic clock.
    pub fn new(config: RateLimiterConfig, clock: impl Clock + 'static) -> Self {
        let epoch = clock.now();
        Self {
            config,
            clock: Box::new(clock),
            epoch,
            principals: PrincipalKeys::default(),
            state: Mutex::new(RateState {
                now: 0,
                aggregate: config.aggregate.full(0),
                keys: HashMap::new(),
                expiries: BTreeSet::new(),
                saturation_count: 0,
            }),
        }
    }

    /// Charge one packet for the socket-observed source IP. Socket ports
    /// do not make separate rate keys. Mapped IPv6 addresses share their
    /// IPv4 address's key.
    pub fn check_source(&self, source: IpAddr) -> RateDecision {
        self.check(RateKey::Source(source.to_canonical()))
    }

    /// Charge one verified operation against the issuer, tenant, and subject.
    /// Only supply an identity already verified by the application. Keys
    /// use per-limiter fingerprints. A collision shares the same budget.
    pub fn check_principal(&self, principal: VerifiedPrincipal<'_>) -> RateDecision {
        let Some(key) = self.principals.key(principal) else {
            return RateDecision::InvalidPrincipal;
        };
        self.check(RateKey::Principal(key))
    }

    /// Expire all due keys and report the current number of retained keys.
    /// Individual checks do a fixed amount of expiry maintenance instead.
    pub fn stats(&self) -> RateLimiterStats {
        let mut state = self.lock_current();
        state.expire(self.config.max_keys);
        RateLimiterStats {
            tracked_keys: state.keys.len(),
            saturation_count: state.saturation_count,
        }
    }

    fn lock_current(&self) -> MutexGuard<'_, RateState> {
        let sample = self
            .clock
            .now()
            .saturating_duration_since(self.epoch)
            .as_nanos();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // Concurrent callers can acquire the lock out of clock-sample order.
        // A late sample cannot rewind the aggregate or any keyed bucket.
        state.now = state.now.max(sample);
        state
    }

    fn check(&self, key: RateKey) -> RateDecision {
        let mut state = self.lock_current();
        state.expire(MAX_EXPIRATIONS_PER_CHECK);
        let now = state.now;

        let tracked = state.keys.get(&key).copied();
        let fallback = tracked.is_none() && state.keys.len() == self.config.max_keys;
        if fallback {
            state.saturation_count = state.saturation_count.saturating_add(1);
        }

        let Some(aggregate) = self.config.aggregate.charge(state.aggregate, now) else {
            return RateDecision::AggregateLimited;
        };
        if fallback {
            state.aggregate = aggregate;
            return RateDecision::AllowedAggregateFallback;
        }

        let previous = tracked.map_or_else(|| self.config.per_key.full(now), |entry| entry.bucket);
        let Some(bucket) = self.config.per_key.charge(previous, now) else {
            return RateDecision::KeyLimited;
        };

        let idle = self.config.idle_timeout.as_nanos();
        let expires_at = now.saturating_add(idle.max(self.config.per_key.full_after(bucket)));
        if let Some(previous) = tracked {
            state.expiries.remove(&(previous.expires_at, key));
        }
        state.keys.insert(key, KeyBucket { bucket, expires_at });
        state.expiries.insert((expires_at, key));
        state.aggregate = aggregate;
        RateDecision::Allowed
    }
}
