//! One-time-use tracking for SAML assertion IDs.
//!
//! [`SamlServiceProvider`](crate::SamlServiceProvider) records every accepted
//! assertion so the same assertion cannot be consumed twice. The record only
//! has to outlive the assertion's validity window: once an assertion can no
//! longer pass the time checks, replaying it is refused anyway, so the store
//! may forget it.
//!
//! [`InMemorySamlReplayStore`] is the default. It is bounded and prunes expired
//! entries, but it is local to one process: deployments that run several
//! service-provider instances behind a load balancer should supply a shared
//! store through
//! [`SamlServiceProvider::with_replay_store`](crate::SamlServiceProvider::with_replay_store).

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;

use crate::{Result, SamlError};

/// Default maximum number of unexpired assertions an
/// [`InMemorySamlReplayStore`] tracks at once.
pub const DEFAULT_SAML_REPLAY_STORE_CAPACITY: usize = 100_000;

/// Storage boundary for SAML assertion one-time-use checks.
///
/// Implementations must make `consume_once` atomic: when two callers consume
/// the same `(issuer, assertion_id)` pair concurrently, at most one of them
/// may see `Ok(true)`.
#[async_trait]
pub trait SamlReplayStore: Send + Sync {
    /// Record an assertion as used.
    ///
    /// Returns `Ok(true)` the first time the `(issuer, assertion_id)` pair is
    /// seen and `Ok(false)` when it was already consumed. `not_on_or_after`
    /// is the instant after which the assertion can no longer be accepted
    /// (the service provider passes the assertion's `NotOnOrAfter` plus its
    /// allowed clock skew); the record may be dropped after it. An `Err`
    /// means the store could not decide, and the caller must refuse the
    /// assertion.
    async fn consume_once(
        &self,
        assertion_id: &str,
        issuer: &str,
        not_on_or_after: DateTime<Utc>,
    ) -> Result<bool>;
}

type ReplayKey = (String, String);

#[derive(Default)]
struct ReplayState {
    entries: HashMap<ReplayKey, DateTime<Utc>>,
    expiries: BinaryHeap<Reverse<(DateTime<Utc>, ReplayKey)>>,
}

impl ReplayState {
    fn prune(&mut self, now: DateTime<Utc>) {
        while let Some(Reverse((expires_at, _))) = self.expiries.peek() {
            if *expires_at > now {
                break;
            }
            let Some(Reverse((expires_at, key))) = self.expiries.pop() else {
                break;
            };
            if self.entries.get(&key) == Some(&expires_at) {
                self.entries.remove(&key);
            }
        }
    }
}

/// Bounded, process-local [`SamlReplayStore`].
///
/// Entries are kept until their `not_on_or_after` instant and pruned on the
/// next call after it. An assertion with a very distant `NotOnOrAfter` (as
/// some identity providers issue) therefore holds its slot until then, so a
/// steady stream of such assertions can fill the store; the assertion
/// verifier or identity-provider policy should keep assertion lifetimes
/// short. When the store already holds `capacity` unexpired
/// assertions it refuses new ones with an error rather than forgetting an
/// entry early, because forgetting an unexpired assertion would allow it to
/// be replayed.
pub struct InMemorySamlReplayStore {
    capacity: usize,
    state: Mutex<ReplayState>,
}

impl InMemorySamlReplayStore {
    /// Store holding at most [`DEFAULT_SAML_REPLAY_STORE_CAPACITY`] entries.
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_SAML_REPLAY_STORE_CAPACITY)
    }

    /// Store holding at most `capacity` unexpired entries (minimum 1).
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            state: Mutex::new(ReplayState::default()),
        }
    }

    /// Maximum number of unexpired entries.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of entries currently held, including any expired entries that
    /// have not been pruned yet.
    pub fn len(&self) -> usize {
        self.state.lock().entries.len()
    }

    /// Whether the store holds no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn consume_once_at(
        &self,
        assertion_id: &str,
        issuer: &str,
        not_on_or_after: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let mut state = self.state.lock();
        state.prune(now);
        let key = (issuer.to_string(), assertion_id.to_string());
        if state.entries.contains_key(&key) {
            return Ok(false);
        }
        if state.entries.len() >= self.capacity {
            return Err(SamlError::Rejected(
                "assertion replay store is at capacity".to_string(),
            ));
        }
        state.entries.insert(key.clone(), not_on_or_after);
        state.expiries.push(Reverse((not_on_or_after, key)));
        Ok(true)
    }
}

impl Default for InMemorySamlReplayStore {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SamlReplayStore for InMemorySamlReplayStore {
    async fn consume_once(
        &self,
        assertion_id: &str,
        issuer: &str,
        not_on_or_after: DateTime<Utc>,
    ) -> Result<bool> {
        self.consume_once_at(assertion_id, issuer, not_on_or_after, Utc::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use std::sync::Arc;

    const ISSUER: &str = "https://idp.example.test";

    #[tokio::test]
    async fn second_consume_is_refused() {
        let store = InMemorySamlReplayStore::new();
        let expiry = Utc::now() + Duration::minutes(5);
        assert!(store.consume_once("a1", ISSUER, expiry).await.unwrap());
        assert!(!store.consume_once("a1", ISSUER, expiry).await.unwrap());
        assert_eq!(store.len(), 1);
    }

    #[tokio::test]
    async fn assertion_ids_are_scoped_by_issuer() {
        let store = InMemorySamlReplayStore::new();
        let expiry = Utc::now() + Duration::minutes(5);
        assert!(store.consume_once("a1", ISSUER, expiry).await.unwrap());
        assert!(store
            .consume_once("a1", "https://other-idp.example.test", expiry)
            .await
            .unwrap());
    }

    #[test]
    fn expired_entries_are_pruned() {
        let store = InMemorySamlReplayStore::new();
        let now = Utc::now();
        let short = now + Duration::minutes(1);
        let long = now + Duration::minutes(10);
        assert!(store.consume_once_at("short", ISSUER, short, now).unwrap());
        assert!(store.consume_once_at("long", ISSUER, long, now).unwrap());
        assert_eq!(store.len(), 2);

        // Still inside the window: both are remembered.
        let before = short - Duration::seconds(1);
        assert!(!store
            .consume_once_at("short", ISSUER, short, before)
            .unwrap());
        assert_eq!(store.len(), 2);

        // At the expiry instant the short entry is dropped; the long one stays.
        assert!(store.consume_once_at("other", ISSUER, long, short).unwrap());
        assert_eq!(store.len(), 2);
        assert!(!store.consume_once_at("long", ISSUER, long, short).unwrap());

        // Past every expiry the store empties on the next call.
        let later = long + Duration::seconds(1);
        assert!(store
            .consume_once_at("fresh", ISSUER, later + Duration::minutes(5), later)
            .unwrap());
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn capacity_refuses_new_entries_until_some_expire() {
        let store = InMemorySamlReplayStore::with_capacity(2);
        let now = Utc::now();
        let expiry = now + Duration::minutes(5);
        assert!(store.consume_once_at("a1", ISSUER, expiry, now).unwrap());
        assert!(store.consume_once_at("a2", ISSUER, expiry, now).unwrap());

        let full = store.consume_once_at("a3", ISSUER, expiry, now);
        assert!(matches!(full, Err(SamlError::Rejected(ref msg)) if msg.contains("capacity")));
        // A known assertion is still reported as a replay while full.
        assert!(!store.consume_once_at("a1", ISSUER, expiry, now).unwrap());
        assert_eq!(store.len(), 2);

        let after_expiry = expiry + Duration::seconds(1);
        assert!(store
            .consume_once_at(
                "a3",
                ISSUER,
                after_expiry + Duration::minutes(5),
                after_expiry
            )
            .unwrap());
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn zero_capacity_is_raised_to_one() {
        assert_eq!(InMemorySamlReplayStore::with_capacity(0).capacity(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_double_consume_is_refused() {
        let store = Arc::new(InMemorySamlReplayStore::new());
        let expiry = Utc::now() + Duration::minutes(5);
        let tasks: Vec<_> = (0..32)
            .map(|_| {
                let store = Arc::clone(&store);
                tokio::spawn(async move { store.consume_once("race", ISSUER, expiry).await })
            })
            .collect();
        let mut accepted = 0;
        for task in tasks {
            if task.await.unwrap().unwrap() {
                accepted += 1;
            }
        }
        assert_eq!(accepted, 1);
    }
}
