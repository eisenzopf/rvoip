use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::VerifiedPrincipal;

use super::{LimitConfigError, PrincipalKey, PrincipalKeys};

/// Largest global permit budget for one local [`ConcurrencyLimiter`].
pub const MAX_CONCURRENCY_PERMITS: usize = 65_536;

/// Reason a local concurrency reservation could not be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConcurrencyDenied {
    /// The local global concurrency budget is full.
    GlobalLimit,
    /// The verified principal's concurrency budget is full.
    PrincipalLimit,
    /// One or more trusted principal identifiers are empty or too long.
    InvalidPrincipal,
}

impl fmt::Display for ConcurrencyDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GlobalLimit => f.write_str("local concurrency limit reached"),
            Self::PrincipalLimit => f.write_str("verified principal concurrency limit reached"),
            Self::InvalidPrincipal => f.write_str("invalid verified principal identifiers"),
        }
    }
}

impl std::error::Error for ConcurrencyDenied {}

/// Current reservations under one local concurrency limiter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConcurrencyStats {
    /// Number of unreleased permits.
    pub in_flight: usize,
    /// Number of distinct quota keys with an unreleased permit.
    pub tracked_principals: usize,
}

/// Atomic local and per-verified-principal concurrency reservations.
///
/// Live reservations keep their principal entries. The global cap bounds
/// both permits and distinct entries, so every permit can be tracked without
/// bypassing per-principal enforcement. These limits apply to one shared
/// instance in the local process.
pub struct ConcurrencyLimiter {
    global_limit: usize,
    per_principal_limit: usize,
    principals: PrincipalKeys,
    state: Arc<Mutex<ConcurrencyState>>,
}

impl fmt::Debug for ConcurrencyLimiter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConcurrencyLimiter")
            .field("global_limit", &self.global_limit)
            .field("per_principal_limit", &self.per_principal_limit)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct ConcurrencyState {
    in_flight: usize,
    counts: HashMap<PrincipalKey, usize>,
}

impl ConcurrencyLimiter {
    /// Create an empty concurrency budget with positive local and principal limits.
    pub fn new(global_limit: usize, per_principal_limit: usize) -> Result<Self, LimitConfigError> {
        if per_principal_limit == 0
            || per_principal_limit > global_limit
            || global_limit > MAX_CONCURRENCY_PERMITS
        {
            return Err(LimitConfigError::InvalidConcurrency);
        }
        Ok(Self {
            global_limit,
            per_principal_limit,
            principals: PrincipalKeys::default(),
            state: Arc::default(),
        })
    }

    /// Reserve local and principal capacity together, prior to starting work.
    /// Only supply an identity already verified by the application. Keys
    /// use per-limiter fingerprints. A collision shares the same budget.
    pub fn try_reserve(
        &self,
        principal: VerifiedPrincipal<'_>,
    ) -> Result<ConcurrencyPermit, ConcurrencyDenied> {
        let key = self
            .principals
            .key(principal)
            .ok_or(ConcurrencyDenied::InvalidPrincipal)?;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.in_flight == self.global_limit {
            return Err(ConcurrencyDenied::GlobalLimit);
        }

        let count = state.counts.entry(key).or_default();
        if *count == self.per_principal_limit {
            return Err(ConcurrencyDenied::PrincipalLimit);
        }

        *count += 1;
        state.in_flight += 1;
        Ok(ConcurrencyPermit {
            state: Arc::clone(&self.state),
            key,
            released: AtomicBool::new(false),
        })
    }

    /// Number of current reservations.
    pub fn in_flight(&self) -> usize {
        self.stats().in_flight
    }

    /// Sample both concurrency counts while holding the state lock.
    pub fn stats(&self) -> ConcurrencyStats {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        ConcurrencyStats {
            in_flight: state.in_flight,
            tracked_principals: state.counts.len(),
        }
    }
}

/// A reservation owned by one operation.
///
/// Release when the operation terminates, including timeout or cancellation.
/// Dropping the permit also releases it. Share it through an `Arc` when
/// multiple terminal handlers can run for the same operation.
#[must_use]
pub struct ConcurrencyPermit {
    state: Arc<Mutex<ConcurrencyState>>,
    key: PrincipalKey,
    released: AtomicBool,
}

impl fmt::Debug for ConcurrencyPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConcurrencyPermit")
            .field("released", &self.released.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl ConcurrencyPermit {
    /// Release both budgets exactly once. Returns true for the first release.
    pub fn release(&self) -> bool {
        if self.released.load(Ordering::Acquire) {
            return false;
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if self.released.load(Ordering::Relaxed) {
            return false;
        }

        let count = state
            .counts
            .get_mut(&self.key)
            .expect("live permit has a principal entry");
        *count -= 1;
        if *count == 0 {
            state.counts.remove(&self.key);
        }
        state.in_flight -= 1;
        self.released.store(true, Ordering::Release);
        true
    }
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        self.release();
    }
}
