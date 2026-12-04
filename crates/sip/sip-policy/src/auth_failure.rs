//! Bounded, observe-only counters for completed authentication failures.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::hash::{BuildHasher, Hash, RandomState};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::Instant;

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::Clock;

/// Volume rule for completed failures from one listener, tenant and source.
pub const AUTH_FAILURE_VOLUME_RULE_ID: &str = "crowdsec-asterisk-failed-auth-volume";
/// Distinct provisioned target rule for one listener, tenant and source.
pub const AUTH_FAILURE_ENUMERATION_RULE_ID: &str = "crowdsec-asterisk-distinct-targets";

/// Hard ceiling per observer for concurrently tracked listener/tenant/source groups.
pub const MAX_AUTH_FAILURE_GROUPS: usize = 4_096;
/// Hard ceiling per observer for tracked transaction identities.
pub const MAX_AUTH_FAILURE_TRANSACTIONS: usize = 65_536;
/// Hard ceiling per group for tracked distinct targets.
pub const MAX_AUTH_FAILURE_TARGETS_PER_GROUP: usize = 128;

const MAX_COMPONENT_BYTES: usize = 512;
const CLEANUP_BATCH: usize = 8;
const LEAK_NS: u128 = 10_000_000_000;
const WINDOW_NS: u128 = 6 * LEAK_NS;
const BURST_CREDIT: u128 = 5 * LEAK_NS;

type TargetMac = Hmac<Sha256>;
type TargetTag = [u8; 32];

/// Capacity configuration for an authentication failure observer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthFailureObserverConfig {
    max_groups: usize,
    max_transactions: usize,
    max_targets_per_group: usize,
}

impl AuthFailureObserverConfig {
    /// Set positive caps, subject to the documented hard maxima.
    pub fn new(
        max_groups: usize,
        max_transactions: usize,
        max_targets_per_group: usize,
    ) -> Result<Self, InvalidAuthFailureConfig> {
        if !(1..=MAX_AUTH_FAILURE_GROUPS).contains(&max_groups)
            || !(1..=MAX_AUTH_FAILURE_TRANSACTIONS).contains(&max_transactions)
            || !(1..=MAX_AUTH_FAILURE_TARGETS_PER_GROUP).contains(&max_targets_per_group)
        {
            return Err(InvalidAuthFailureConfig);
        }
        Ok(Self {
            max_groups,
            max_transactions,
            max_targets_per_group,
        })
    }
}

impl Default for AuthFailureObserverConfig {
    fn default() -> Self {
        Self {
            max_groups: 1_024,
            max_transactions: 16_384,
            max_targets_per_group: 64,
        }
    }
}

/// A capacity is outside the supported range or a scope component is invalid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidAuthFailureConfig;

impl fmt::Display for InvalidAuthFailureConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid authentication failure observer capacity or scope")
    }
}

impl std::error::Error for InvalidAuthFailureConfig {}

/// Application-provisioned listener and tenant for the observation.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AuthFailureScope {
    listener: Arc<str>,
    tenant: Arc<str>,
}

impl AuthFailureScope {
    /// Set exact trusted listener and tenant identifiers.
    pub fn new(
        listener: impl Into<Arc<str>>,
        tenant: impl Into<Arc<str>>,
    ) -> Result<Self, InvalidAuthFailureConfig> {
        let listener = listener.into();
        let tenant = tenant.into();
        if !valid_component(&listener) || !valid_component(&tenant) {
            return Err(InvalidAuthFailureConfig);
        }
        Ok(Self { listener, tenant })
    }

    /// Application-provisioned tenant. Use it to check adapter configuration.
    pub fn tenant_id(&self) -> &str {
        &self.tenant
    }
}

impl fmt::Debug for AuthFailureScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthFailureScope").finish_non_exhaustive()
    }
}

/// An opaque transaction identity from the application's SIP transaction matcher.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AuthFailureTransactionId([u8; 16]);

impl AuthFailureTransactionId {
    /// Wrap the application's fixed-width transaction token.
    pub fn new(id: [u8; 16]) -> Self {
        Self(id)
    }
}

impl fmt::Debug for AuthFailureTransactionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthFailureTransactionId")
            .finish_non_exhaustive()
    }
}

/// A canonical provisioned target associated with a failed proof.
/// It expresses which account was targeted and grants no authority.
#[derive(Clone, Copy)]
pub struct AuthFailureTarget<'a> {
    issuer: &'a str,
    target: &'a str,
}

impl<'a> AuthFailureTarget<'a> {
    /// Use configured identifiers chosen by the application.
    /// A claimed SIP username alone cannot supply this target.
    pub fn new(issuer: &'a str, target: &'a str) -> Option<Self> {
        (valid_component(issuer) && valid_component(target)).then_some(Self { issuer, target })
    }
}

impl fmt::Debug for AuthFailureTarget<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthFailureTarget").finish_non_exhaustive()
    }
}

fn valid_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_COMPONENT_BYTES
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

/// Completed failed proof supplied by the application's authoritative verifier.
pub struct VerifiedAuthFailure<'a> {
    scope: &'a AuthFailureScope,
    source: IpAddr,
    transaction: AuthFailureTransactionId,
    target: Option<AuthFailureTarget<'a>>,
}

impl<'a> VerifiedAuthFailure<'a> {
    /// Supply an independently configured scope, transport source, transaction
    /// token and optional provisioned target. Use this only after the
    /// verifier reports a final failed proof.
    pub fn new(
        scope: &'a AuthFailureScope,
        source: IpAddr,
        transaction: AuthFailureTransactionId,
        target: Option<AuthFailureTarget<'a>>,
    ) -> Self {
        Self {
            scope,
            source,
            transaction,
            target,
        }
    }
}

impl fmt::Debug for VerifiedAuthFailure<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedAuthFailure")
            .field("target_present", &self.target.is_some())
            .finish_non_exhaustive()
    }
}

/// Whether the observer recorded a failed-proof event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthFailureDisposition {
    /// The volume detector processed the event.
    Recorded,
    /// The exact transaction was already observed within its retention window.
    Duplicate,
    /// A group or transaction capacity prevented tracking this event.
    Capacity,
    /// Another operation held the observer lock.
    Busy,
}

/// A hypothetical alert at one behavior rule's overflow boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AuthFailureAlert {
    /// Stable identifier of the adapted rule.
    pub rule_id: &'static str,
    /// The observation timestamp from the injected monotonic clock.
    pub observed_at: Instant,
}

/// Independent outcomes of observing a failed proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AuthFailureObservation {
    /// Whether the event reached the detectors.
    pub disposition: AuthFailureDisposition,
    /// An unsuppressed failed-auth volume alert.
    pub volume: Option<AuthFailureAlert>,
    /// An unsuppressed distinct-target alert.
    pub enumeration: Option<AuthFailureAlert>,
}

impl AuthFailureObservation {
    fn skipped(disposition: AuthFailureDisposition) -> Self {
        Self {
            disposition,
            volume: None,
            enumeration: None,
        }
    }
}

/// Fixed-cardinality observer statistics. Retained counts include lazy expiry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AuthFailureStats {
    /// Retained scoped source groups.
    pub groups: usize,
    /// Retained transaction identities.
    pub transactions: usize,
    /// Retained target tags across all groups.
    pub targets: usize,
    /// Failed proofs admitted to the volume detector.
    pub recorded: u64,
    /// Deduplicated failed proofs.
    pub duplicates: u64,
    /// Events skipped at the group or transaction cap.
    pub dropped_capacity: u64,
    /// Events skipped while the observer state was busy.
    pub dropped_busy: u64,
    /// Target updates skipped at the per-group target cap.
    pub dropped_targets: u64,
    /// Unsuppressed volume alerts.
    pub volume_alerts: u64,
    /// Unsuppressed enumeration alerts.
    pub enumeration_alerts: u64,
}

/// Rotation was deferred because a previously rotated key can still match live tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthFailureRotationDeferred;

impl fmt::Display for AuthFailureRotationDeferred {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("previous authentication target key remains active")
    }
}

impl std::error::Error for AuthFailureRotationDeferred {}

/// An observe-only, process-local adapter for authoritative failed proofs.
///
/// Observation uses a nonblocking lock attempt. Saturation, lock contention and
/// alert suppression do not change the application's authentication or routing.
pub struct AuthFailureObserver {
    config: AuthFailureObserverConfig,
    clock: Arc<dyn Clock>,
    origin: Instant,
    transaction_hashers: [RandomState; 2],
    state: Mutex<ObserverState>,
    dropped_busy: AtomicU64,
}

impl fmt::Debug for AuthFailureObserver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthFailureObserver")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AuthFailureObserver {
    /// Construct with a deployment-provided secret key and system monotonic time.
    pub fn new(config: AuthFailureObserverConfig, target_key: [u8; 32]) -> Self {
        Self::with_clock(config, target_key, Instant::now)
    }

    /// Construct with an injected monotonic clock for deterministic evaluation.
    pub fn with_clock(
        config: AuthFailureObserverConfig,
        target_key: [u8; 32],
        clock: impl Clock + 'static,
    ) -> Self {
        let origin = clock.now();
        Self {
            config,
            clock: Arc::new(clock),
            origin,
            transaction_hashers: [RandomState::new(), RandomState::new()],
            state: Mutex::new(ObserverState {
                now: origin,
                current_key: target_mac(target_key),
                previous_key: None,
                groups: Expiring::default(),
                transactions: Expiring::default(),
                stats: AuthFailureStats::default(),
            }),
            dropped_busy: AtomicU64::new(0),
        }
    }

    /// Hash a matcher-defined transaction identity without storing its raw fields.
    /// Tokens are local to this observer and stable across target-key rotation.
    pub fn transaction_id<T: Hash + ?Sized>(&self, identity: &T) -> AuthFailureTransactionId {
        let mut token = [0; 16];
        for (part, hasher) in token.chunks_exact_mut(8).zip(&self.transaction_hashers) {
            part.copy_from_slice(&hasher.hash_one(identity).to_be_bytes());
        }
        AuthFailureTransactionId::new(token)
    }

    /// Rotate the target key while recognizing still-live previous target tags.
    ///
    /// Keep the previous key for one 60-second window. A new rotation during
    /// that window is deferred. Existing counts, suppression and transaction
    /// identities survive rotation.
    pub fn rotate_target_key(
        &self,
        target_key: [u8; 32],
    ) -> Result<(), AuthFailureRotationDeferred> {
        let sample = self.clock.now();
        let mut state = self.lock();
        let now = self.advance(&mut state, sample);
        if state.previous_key.is_some() {
            return Err(AuthFailureRotationDeferred);
        }
        let previous = std::mem::replace(&mut state.current_key, target_mac(target_key));
        state.previous_key = Some((now + WINDOW_NS, previous));
        Ok(())
    }

    /// Record one final failed proof and return either rule's unsuppressed alert.
    pub fn observe_failure(&self, event: VerifiedAuthFailure<'_>) -> AuthFailureObservation {
        let sample = self.clock.now();
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => {
                self.dropped_busy.fetch_add(1, Ordering::Relaxed);
                return AuthFailureObservation::skipped(AuthFailureDisposition::Busy);
            }
        };
        let now = self.advance(&mut state, sample);
        state.groups.reap(now, CLEANUP_BATCH);
        state.transactions.reap(now, CLEANUP_BATCH);
        let group_key = GroupKey {
            scope: event.scope.clone(),
            source: event.source.to_canonical(),
        };
        let txn = (group_key.clone(), event.transaction);
        if state.transactions.contains_live(&txn, now) {
            state.stats.duplicates = state.stats.duplicates.saturating_add(1);
            return AuthFailureObservation::skipped(AuthFailureDisposition::Duplicate);
        }
        state.transactions.remove(&txn);
        if state.transactions.len() >= self.config.max_transactions
            || (state.groups.len() >= self.config.max_groups
                && !state.groups.entries.contains_key(&group_key))
        {
            state.stats.dropped_capacity = state.stats.dropped_capacity.saturating_add(1);
            return AuthFailureObservation::skipped(AuthFailureDisposition::Capacity);
        }

        let tags = event.target.map(|target| {
            let current = target_tag(&state.current_key, event.scope, target);
            let previous = state
                .previous_key
                .as_ref()
                .map(|(_, key)| target_tag(key, event.scope, target));
            (current, previous)
        });
        let mut group = state
            .groups
            .remove(&group_key)
            .filter(|(expiry, _)| *expiry > now)
            .map(|(_, group)| group)
            .unwrap_or_default();
        let volume = group.volume.observe(now);
        let enumeration = tags.is_some_and(|(current, previous)| {
            group.observe_target(
                now,
                current,
                previous,
                self.config.max_targets_per_group,
                &mut state.stats.dropped_targets,
            )
        });
        state.groups.insert(group_key, now + WINDOW_NS, group);
        state.transactions.insert(txn, now + WINDOW_NS, ());
        state.stats.recorded = state.stats.recorded.saturating_add(1);
        state.stats.volume_alerts = state.stats.volume_alerts.saturating_add(u64::from(volume));
        state.stats.enumeration_alerts = state
            .stats
            .enumeration_alerts
            .saturating_add(u64::from(enumeration));

        AuthFailureObservation {
            disposition: AuthFailureDisposition::Recorded,
            volume: volume.then_some(AuthFailureAlert {
                rule_id: AUTH_FAILURE_VOLUME_RULE_ID,
                observed_at: state.now,
            }),
            enumeration: enumeration.then_some(AuthFailureAlert {
                rule_id: AUTH_FAILURE_ENUMERATION_RULE_ID,
                observed_at: state.now,
            }),
        }
    }

    /// Reclaim all expired state using the current time.
    ///
    /// Schedule this on an application maintenance path. Ingress cleanup
    /// remains bounded and uses a nonblocking lock attempt.
    pub fn prune_expired(&self) {
        let sample = self.clock.now();
        let mut state = self.lock();
        let now = self.advance(&mut state, sample);
        state.groups.reap(now, usize::MAX);
        state.transactions.reap(now, usize::MAX);
        for (_, group) in state.groups.entries.values_mut() {
            group.targets.reap(now, usize::MAX);
        }
    }

    /// Sample aggregate observations and bounded retained state.
    pub fn stats(&self) -> AuthFailureStats {
        let state = self.lock();
        AuthFailureStats {
            groups: state.groups.len(),
            transactions: state.transactions.len(),
            targets: state
                .groups
                .entries
                .values()
                .map(|(_, group)| group.targets.len())
                .sum(),
            dropped_busy: self.dropped_busy.load(Ordering::Relaxed),
            ..state.stats
        }
    }

    fn advance(&self, state: &mut ObserverState, sample: Instant) -> u128 {
        state.now = state.now.max(sample);
        let elapsed = state.now.duration_since(self.origin).as_nanos();
        if state
            .previous_key
            .as_ref()
            .is_some_and(|(expiry, _)| *expiry <= elapsed)
        {
            state.previous_key = None;
        }
        elapsed
    }

    fn lock(&self) -> MutexGuard<'_, ObserverState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn target_mac(key: [u8; 32]) -> TargetMac {
    TargetMac::new_from_slice(&key).expect("HMAC accepts 32-byte keys")
}

fn target_tag(
    mac: &TargetMac,
    scope: &AuthFailureScope,
    target: AuthFailureTarget<'_>,
) -> TargetTag {
    let mut mac = mac.clone();
    mac.update(b"rvoip/sip-policy/auth-failure-target/v1");
    for component in [
        scope.listener.as_ref(),
        scope.tenant.as_ref(),
        target.issuer,
        target.target,
    ] {
        mac.update(&(component.len() as u16).to_be_bytes());
        mac.update(component.as_bytes());
    }
    mac.finalize().into_bytes().into()
}

struct ObserverState {
    now: Instant,
    current_key: TargetMac,
    previous_key: Option<(u128, TargetMac)>,
    groups: Expiring<GroupKey, Group>,
    transactions: Expiring<(GroupKey, AuthFailureTransactionId), ()>,
    stats: AuthFailureStats,
}

#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct GroupKey {
    scope: AuthFailureScope,
    source: IpAddr,
}

#[derive(Default)]
struct Group {
    volume: LeakyWindow,
    enumeration: LeakyWindow,
    targets: Expiring<TargetTag, ()>,
}

impl Group {
    fn observe_target(
        &mut self,
        now: u128,
        current: TargetTag,
        previous: Option<TargetTag>,
        capacity: usize,
        dropped: &mut u64,
    ) -> bool {
        if self.enumeration.is_idle(now) {
            self.targets = Expiring::default();
        }
        self.targets.reap(now, CLEANUP_BATCH);
        if self.targets.contains_live(&current, now)
            || previous.is_some_and(|tag| self.targets.contains_live(&tag, now))
        {
            return false;
        }
        self.targets.remove(&current);
        if self.targets.len() >= capacity {
            *dropped = dropped.saturating_add(1);
            return false;
        }
        if self.enumeration.pour(now) {
            self.targets = Expiring::default();
            self.enumeration.unsuppressed_alert(now)
        } else {
            self.targets.insert(current, now + WINDOW_NS, ());
            false
        }
    }
}

#[derive(Default)]
struct LeakyWindow {
    credit: u128,
    last_pour: Option<u128>,
    suppress_until: u128,
}

impl LeakyWindow {
    fn is_idle(&self, now: u128) -> bool {
        self.last_pour.is_none_or(|last| now - last >= WINDOW_NS)
    }

    fn observe(&mut self, now: u128) -> bool {
        self.pour(now) && self.unsuppressed_alert(now)
    }

    /// Return whether the event overflowed a five-token bucket.
    fn pour(&mut self, now: u128) -> bool {
        let available = self.last_pour.map_or(BURST_CREDIT, |last| {
            (self.credit + now - last).min(BURST_CREDIT)
        });
        if let Some(remaining) = available.checked_sub(LEAK_NS) {
            self.credit = remaining;
            self.last_pour = Some(now);
            false
        } else {
            self.last_pour = None;
            true
        }
    }

    fn unsuppressed_alert(&mut self, now: u128) -> bool {
        if now < self.suppress_until {
            return false;
        }
        self.suppress_until = now + WINDOW_NS;
        true
    }
}

struct Expiring<K, V> {
    entries: HashMap<K, (u128, V)>,
    deadlines: BTreeSet<(u128, K)>,
}

impl<K, V> Default for Expiring<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            deadlines: BTreeSet::new(),
        }
    }
}

impl<K: Clone + Eq + Hash + Ord, V> Expiring<K, V> {
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn contains_live(&self, key: &K, now: u128) -> bool {
        self.entries
            .get(key)
            .is_some_and(|(expiry, _)| *expiry > now)
    }

    fn insert(&mut self, key: K, expiry: u128, value: V) {
        let previous = self.entries.insert(key.clone(), (expiry, value));
        debug_assert!(previous.is_none());
        self.deadlines.insert((expiry, key));
    }

    fn remove(&mut self, key: &K) -> Option<(u128, V)> {
        let (expiry, value) = self.entries.remove(key)?;
        self.deadlines.remove(&(expiry, key.clone()));
        Some((expiry, value))
    }

    fn reap(&mut self, now: u128, limit: usize) {
        for _ in 0..limit {
            if !self
                .deadlines
                .first()
                .is_some_and(|(expiry, _)| *expiry <= now)
            {
                break;
            }
            if let Some((_, key)) = self.deadlines.pop_first() {
                self.entries.remove(&key);
            }
        }
    }
}
