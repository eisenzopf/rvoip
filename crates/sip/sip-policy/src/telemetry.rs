//! Bounded, sampled observations from the SIP policy processing boundaries.
//!
//! The receiving adapter only attempts nonblocking channel sends. Exporters
//! own the receiver and choose where to serialize, store or transmit details.

use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwapOption;
use hmac::{Hmac, KeyInit, Mac};
use rvoip_sip_core::Method;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::{
    Action, Clock, Decision, DecisionReason, Mode, RouteAccess, RouteFacts, RouteOperation,
    TransactionMatch,
};

/// Version of a serialized detail record.
pub const TELEMETRY_SCHEMA_VERSION: u16 = 1;
/// Maximum buffered detail records per sink.
pub const MAX_TELEMETRY_QUEUE_CAPACITY: usize = 16_384;
/// Maximum distinct listener and optional tenant cohorts per sink.
pub const MAX_TELEMETRY_SCOPES: usize = 1_024;
/// Maximum bytes in a provisioned identity used for telemetry.
pub const MAX_TELEMETRY_IDENTITY_BYTES: usize = 512;

type IdentityMac = Hmac<Sha256>;
type ScopeKey = (u16, Option<Arc<str>>);

/// A probability expressed as a rational number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SamplingRate {
    numerator: u32,
    denominator: u32,
}

impl SamplingRate {
    /// Construct a probability from zero through one, inclusive.
    pub fn new(numerator: u32, denominator: u32) -> Result<Self, TelemetryConfigError> {
        if denominator == 0 || numerator > denominator {
            return Err(TelemetryConfigError::SamplingRate);
        }
        Ok(Self {
            numerator,
            denominator,
        })
    }

    /// Configured selection numerator.
    pub fn numerator(self) -> u32 {
        self.numerator
    }

    /// Configured selection denominator.
    pub fn denominator(self) -> u32 {
        self.denominator
    }

    fn selected(self, seed: u64, ordinal: u64) -> bool {
        if self.numerator == self.denominator {
            return true;
        }
        if self.numerator == 0 {
            return false;
        }
        let sample = mix(seed.wrapping_add(ordinal));
        let bucket = (u128::from(sample) * u128::from(self.denominator)) >> 64;
        bucket < u128::from(self.numerator)
    }
}

// Finalizer for a counter-based SplitMix64 sample. This is separate from the
// secret identity keys and has no role in generating pseudonyms.
fn mix(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

/// Control-plane configuration for one detail channel.
pub struct TelemetryConfig {
    capacity: usize,
    sampling: SamplingRate,
    sampling_seed: Option<u64>,
    key: Option<(u64, [u8; 32])>,
}

impl TelemetryConfig {
    /// Set the positive detail queue capacity and sampling probability.
    pub fn new(capacity: usize, sampling: SamplingRate) -> Result<Self, TelemetryConfigError> {
        if !(1..=MAX_TELEMETRY_QUEUE_CAPACITY).contains(&capacity) {
            return Err(TelemetryConfigError::QueueCapacity);
        }
        Ok(Self {
            capacity,
            sampling,
            sampling_seed: None,
            key: None,
        })
    }

    /// Supply a deployment secret and its initial pseudonym epoch.
    #[must_use]
    pub fn with_key(mut self, epoch: u64, key: [u8; 32]) -> Self {
        self.key = Some((epoch, key));
        self
    }

    /// Fix the sampling seed to reproduce an offline event sequence.
    ///
    /// Without a supplied seed the process generates one. Sampling uses
    /// the cohort's event ordinal, leaving identity and time out of selection.
    #[must_use]
    pub fn with_sampling_seed(mut self, seed: u64) -> Self {
        self.sampling_seed = Some(seed);
        self
    }
}

impl fmt::Debug for TelemetryConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelemetryConfig")
            .field("capacity", &self.capacity)
            .field("sampling", &self.sampling)
            .field("key_configured", &self.key.is_some())
            .finish_non_exhaustive()
    }
}

/// Invalid telemetry channel, scope, or key update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TelemetryConfigError {
    /// Queue capacity is outside the supported range.
    QueueCapacity,
    /// Sampling probability must be between zero and one.
    SamplingRate,
    /// Tenant identity is empty, oversized or contains invalid text.
    InvalidTenant,
    /// The sink has already registered the maximum number of cohorts.
    ScopeCapacity,
    /// A tenant cohort or rotation requires an initial identity key.
    MissingKey,
    /// A replacement key must have a strictly greater epoch.
    KeyEpoch,
}

impl fmt::Display for TelemetryConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            Self::QueueCapacity => "invalid telemetry queue capacity",
            Self::SamplingRate => "invalid telemetry sampling probability",
            Self::InvalidTenant => "invalid provisioned telemetry tenant",
            Self::ScopeCapacity => "telemetry cohort capacity exhausted",
            Self::MissingKey => "telemetry identity key is not configured",
            Self::KeyEpoch => "telemetry key epoch must increase",
        };
        f.write_str(reason)
    }
}

impl std::error::Error for TelemetryConfigError {}

/// A boundary at which observations are counted independently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
#[non_exhaustive]
pub enum TelemetryStage {
    /// Parsed request screening.
    Ingress,
    /// Transaction matching or admission.
    Transaction,
    /// Authentication.
    Authentication,
    /// Route authorization before an application side effect.
    Authorization,
    /// Application concurrency reservation or release.
    Concurrency,
}

const STAGE_COUNT: usize = TelemetryStage::Concurrency as usize + 1;
const OUTCOME_COUNT: usize = TelemetryOutcome::Released as usize + 1;

/// Fixed-cardinality effective result of a recorded observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
#[non_exhaustive]
pub enum TelemetryOutcome {
    /// Continue to the application's remaining checks.
    Continue,
    /// Silently discard at this boundary.
    Discard,
    /// Deny this operation.
    Deny,
    /// A configured authenticator accepted the credential.
    Authenticated,
    /// The configured path has no credential verifier.
    Anonymous,
    /// Initial authentication challenge.
    InitialChallenge,
    /// Stale credential challenge.
    StaleChallenge,
    /// The verifier completed an invalid proof attempt.
    VerifiedFailure,
    /// An authentication or reservation rejection outside the typed alternatives.
    Rejected,
    /// Authenticator budget refused the attempt.
    RateLimited,
    /// Authenticator could not evaluate the request.
    Unavailable,
    /// Concurrency reservation was acquired.
    Acquired,
    /// Concurrency reservation was released.
    Released,
}

impl From<Action> for TelemetryOutcome {
    fn from(action: Action) -> Self {
        match action {
            Action::Continue => Self::Continue,
            Action::Discard => Self::Discard,
            Action::Deny => Self::Deny,
        }
    }
}

/// Verifier-supplied authentication classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TelemetryAuthOutcome {
    /// Accepted credential.
    Authenticated,
    /// No verifier was configured on this path.
    Anonymous,
    /// Challenge for an initial request.
    InitialChallenge,
    /// Challenge to refresh stale credentials.
    StaleChallenge,
    /// Completed failed proof from the authoritative verifier.
    VerifiedFailure,
    /// Other rejection, including malformed attempts and replay.
    Rejected,
    /// Rate-limited before credential evaluation.
    RateLimited,
    /// Verifier or backing service unavailable.
    Unavailable,
}

impl From<TelemetryAuthOutcome> for TelemetryOutcome {
    fn from(value: TelemetryAuthOutcome) -> Self {
        match value {
            TelemetryAuthOutcome::Authenticated => Self::Authenticated,
            TelemetryAuthOutcome::Anonymous => Self::Anonymous,
            TelemetryAuthOutcome::InitialChallenge => Self::InitialChallenge,
            TelemetryAuthOutcome::StaleChallenge => Self::StaleChallenge,
            TelemetryAuthOutcome::VerifiedFailure => Self::VerifiedFailure,
            TelemetryAuthOutcome::Rejected => Self::Rejected,
            TelemetryAuthOutcome::RateLimited => Self::RateLimited,
            TelemetryAuthOutcome::Unavailable => Self::Unavailable,
        }
    }
}

/// Application-supplied reservation state change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TelemetryConcurrencyOutcome {
    /// Reservation acquired.
    Acquired,
    /// Reservation denied.
    Rejected,
    /// Reservation released.
    Released,
}

impl From<TelemetryConcurrencyOutcome> for TelemetryOutcome {
    fn from(value: TelemetryConcurrencyOutcome) -> Self {
        match value {
            TelemetryConcurrencyOutcome::Acquired => Self::Acquired,
            TelemetryConcurrencyOutcome::Rejected => Self::Rejected,
            TelemetryConcurrencyOutcome::Released => Self::Released,
        }
    }
}

/// Transport class reported by the receiving adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TelemetryTransport {
    /// UDP datagram.
    Udp,
    /// TCP stream.
    Tcp,
    /// TLS stream.
    Tls,
    /// WebSocket connection.
    Ws,
    /// Secure WebSocket connection.
    Wss,
    /// Transport was unavailable at this stage.
    Unknown,
}

/// Known SIP method label. All extension methods share one label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(missing_docs)]
#[non_exhaustive]
pub enum TelemetryMethod {
    Invite,
    Ack,
    Bye,
    Cancel,
    Register,
    Options,
    Subscribe,
    Notify,
    Update,
    Refer,
    Info,
    Message,
    Prack,
    Publish,
    Other,
}

impl From<&Method> for TelemetryMethod {
    fn from(method: &Method) -> Self {
        match method {
            Method::Invite => Self::Invite,
            Method::Ack => Self::Ack,
            Method::Bye => Self::Bye,
            Method::Cancel => Self::Cancel,
            Method::Register => Self::Register,
            Method::Options => Self::Options,
            Method::Subscribe => Self::Subscribe,
            Method::Notify => Self::Notify,
            Method::Update => Self::Update,
            Method::Refer => Self::Refer,
            Method::Info => Self::Info,
            Method::Message => Self::Message,
            Method::Prack => Self::Prack,
            Method::Publish => Self::Publish,
            Method::Extension(_) => Self::Other,
        }
    }
}

/// Shipped rule labels on the telemetry export allowlist.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[allow(missing_docs)]
#[non_exhaustive]
pub enum TelemetryRuleId {
    BaselineFriendlyScanner,
    BaselinePplsip,
    BaselineSipcli,
    BaselineExactRoutePermission,
}

impl TelemetryRuleId {
    fn from_configured_label(label: &str) -> Option<Self> {
        match label {
            "baseline-friendly-scanner" => Some(Self::BaselineFriendlyScanner),
            "baseline-pplsip" => Some(Self::BaselinePplsip),
            "baseline-sipcli" => Some(Self::BaselineSipcli),
            "baseline-exact-route-permission" => Some(Self::BaselineExactRoutePermission),
            _ => None,
        }
    }
}

/// Opaque epoch-scoped HMAC tag. Contains no raw identifier bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TelemetryPseudonym([u8; 16]);

/// Current export identity for a provisioned telemetry scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryCohort {
    /// Application-assigned numeric listener label.
    pub listener: u16,
    /// Epoch for the configured tenant pseudonym.
    pub key_epoch: Option<u64>,
    /// Epoch-scoped tenant identity, if explicitly configured.
    pub tenant: Option<TelemetryPseudonym>,
}

/// One sampled detail containing bounded labels and optional keyed identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TelemetryDetail {
    /// Wire schema version.
    pub schema_version: u16,
    /// Unix milliseconds from the sink wall anchor plus monotonic elapsed time.
    pub unix_time_ms: u64,
    /// Application-assigned numeric listener label.
    pub listener: u16,
    /// Boundary that emitted the observation.
    pub stage: TelemetryStage,
    /// Actual outcome at that boundary.
    pub outcome: TelemetryOutcome,
    /// SIP method, when there is one.
    pub method: Option<TelemetryMethod>,
    /// Transport class, when already known.
    pub transport: TelemetryTransport,
    /// Match result from the authoritative transaction layer.
    pub transaction: Option<TransactionMatch>,
    /// Already resolved access class, when exportable for this cohort.
    pub route_access: Option<RouteAccess>,
    /// Already resolved route operation, when exportable for this cohort.
    pub route_operation: Option<RouteOperation>,
    /// Typed policy rationale, when a policy decision was supplied.
    pub reason: Option<DecisionReason>,
    /// Policy mode, when a policy decision was supplied.
    pub mode: Option<Mode>,
    /// Hypothetical action in Observe mode.
    pub would_action: Option<Action>,
    /// Known built-in rule ID. Arbitrary configured labels are omitted.
    pub rule_id: Option<TelemetryRuleId>,
    /// Policy revision that made the decision.
    pub revision: Option<u64>,
    /// Application reservation count when observing concurrency.
    pub concurrency_in_flight: Option<u32>,
    /// Selection probability numerator.
    pub sampling_numerator: u32,
    /// Selection probability denominator.
    pub sampling_denominator: u32,
    /// Key epoch to which all pseudonyms in the record belong.
    pub key_epoch: Option<u64>,
    /// Pseudonym of the explicitly configured tenant.
    pub tenant: Option<TelemetryPseudonym>,
    /// Pseudonym of the observed source IP.
    pub source: Option<TelemetryPseudonym>,
    /// Pseudonym of a provisioned, same-tenant destination.
    pub destination: Option<TelemetryPseudonym>,
}

/// Exact accumulated counts for the sink or one configured cohort.
///
/// This is a snapshot of independent counters. Compare their conservation
/// equations after concurrent recorders finish. Serialized matrices follow
/// the declared order of [`TelemetryStage`] and [`TelemetryOutcome`]. Hypothetical
/// columns are Continue, Discard and Deny. Transaction columns are New,
/// Existing, Retransmission and Unmatched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TelemetryStats {
    /// Version of this aggregate snapshot's schema.
    pub schema_version: u16,
    /// All observations offered to this recorder.
    pub offered: u64,
    /// Observations selected for detail, regardless of queue outcome.
    pub sampled: u64,
    /// Observations skipped by the sampling probability.
    pub not_sampled: u64,
    /// Selected records accepted by the detail queue.
    pub enqueued: u64,
    /// Selected records discarded because the queue was full.
    pub dropped_full: u64,
    /// Selected records discarded because the receiver was disconnected.
    pub dropped_disconnected: u64,
    counts: [[u64; OUTCOME_COUNT]; STAGE_COUNT],
    hypothetical: [[u64; 3]; STAGE_COUNT],
    transactions: [u64; 4],
}

impl TelemetryStats {
    /// Count observations for a specific stage and actual outcome.
    pub fn count(&self, stage: TelemetryStage, outcome: TelemetryOutcome) -> u64 {
        self.counts[stage as usize][outcome as usize]
    }

    /// Count hypothetical policy outcomes independently of sampled details.
    pub fn would_count(&self, stage: TelemetryStage, action: Action) -> u64 {
        self.hypothetical[stage as usize][action_index(action)]
    }

    /// Count transaction observations by authoritative match classification.
    pub fn transaction_count(&self, classification: TransactionMatch) -> u64 {
        self.transactions[transaction_index(classification)]
    }
}

fn action_index(action: Action) -> usize {
    match action {
        Action::Continue => 0,
        Action::Discard => 1,
        Action::Deny => 2,
    }
}

fn transaction_index(classification: TransactionMatch) -> usize {
    match classification {
        TransactionMatch::New => 0,
        TransactionMatch::Existing => 1,
        TransactionMatch::Retransmission => 2,
        TransactionMatch::Unmatched => 3,
    }
}

#[derive(Default)]
struct Counters {
    offered: AtomicU64,
    sampled: AtomicU64,
    not_sampled: AtomicU64,
    enqueued: AtomicU64,
    dropped_full: AtomicU64,
    dropped_disconnected: AtomicU64,
    counts: [[AtomicU64; OUTCOME_COUNT]; STAGE_COUNT],
    hypothetical: [[AtomicU64; 3]; STAGE_COUNT],
    transactions: [AtomicU64; 4],
}

impl Counters {
    fn offer(
        &self,
        stage: TelemetryStage,
        outcome: TelemetryOutcome,
        transaction: Option<TransactionMatch>,
        hypothetical: Option<Action>,
    ) -> u64 {
        self.counts[stage as usize][outcome as usize].fetch_add(1, Ordering::Relaxed);
        if let Some(action) = hypothetical {
            self.hypothetical[stage as usize][action_index(action)].fetch_add(1, Ordering::Relaxed);
        }
        if let Some(transaction) = transaction {
            self.transactions[transaction_index(transaction)].fetch_add(1, Ordering::Relaxed);
        }
        self.offered.fetch_add(1, Ordering::Relaxed)
    }

    fn stats(&self) -> TelemetryStats {
        TelemetryStats {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            offered: self.offered.load(Ordering::Relaxed),
            sampled: self.sampled.load(Ordering::Relaxed),
            not_sampled: self.not_sampled.load(Ordering::Relaxed),
            enqueued: self.enqueued.load(Ordering::Relaxed),
            dropped_full: self.dropped_full.load(Ordering::Relaxed),
            dropped_disconnected: self.dropped_disconnected.load(Ordering::Relaxed),
            counts: std::array::from_fn(|stage| {
                std::array::from_fn(|outcome| self.counts[stage][outcome].load(Ordering::Relaxed))
            }),
            hypothetical: std::array::from_fn(|stage| {
                std::array::from_fn(|action| {
                    self.hypothetical[stage][action].load(Ordering::Relaxed)
                })
            }),
            transactions: std::array::from_fn(|matched| {
                self.transactions[matched].load(Ordering::Relaxed)
            }),
        }
    }
}

/// Receive sampled details on a consumer thread or through nonblocking polling.
///
/// The bounded queue tracks enqueue outcomes. Export after receive is owned
/// by the application. Drain queued details before dropping the receiver if
/// delivery of the accepted records matters.
pub type TelemetryReceiver = Receiver<TelemetryDetail>;

/// Shared aggregate counters, configured scopes and bounded detail sender.
#[derive(Clone)]
pub struct TelemetrySink(Arc<SinkInner>);

struct SinkInner {
    sender: SyncSender<TelemetryDetail>,
    sampling: SamplingRate,
    sampling_seed: u64,
    clock: Arc<dyn Clock>,
    monotonic_start: Instant,
    unix_start_ms: u64,
    key: ArcSwapOption<EpochKey>,
    key_writer: Mutex<()>,
    global: Counters,
    scopes: Mutex<HashMap<ScopeKey, Arc<ScopedCounters>>>,
}

struct ScopedCounters {
    seed: u64,
    counts: Counters,
}

struct EpochKey {
    epoch: u64,
    mac: IdentityMac,
}

impl EpochKey {
    fn new(epoch: u64, key: [u8; 32]) -> Self {
        Self {
            epoch,
            mac: IdentityMac::new_from_slice(&key).expect("HMAC accepts 32-byte keys"),
        }
    }

    fn pseudonym(
        &self,
        listener: u16,
        tenant: &str,
        domain: u8,
        value: &[u8],
    ) -> TelemetryPseudonym {
        let mut mac = self.mac.clone();
        mac.update(b"rvoip/sip-policy/telemetry/v1");
        mac.update(&self.epoch.to_be_bytes());
        mac.update(&listener.to_be_bytes());
        mac.update(&[domain]);
        mac.update(&(tenant.len() as u16).to_be_bytes());
        mac.update(tenant.as_bytes());
        mac.update(&(value.len() as u16).to_be_bytes());
        mac.update(value);
        let output = mac.finalize().into_bytes();
        let mut truncated = [0; 16];
        truncated.copy_from_slice(&output[..16]);
        TelemetryPseudonym(truncated)
    }
}

impl fmt::Debug for TelemetrySink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelemetrySink").finish_non_exhaustive()
    }
}

impl TelemetrySink {
    /// Create a sink and an independently owned receiver.
    pub fn channel(config: TelemetryConfig) -> (Self, TelemetryReceiver) {
        Self::channel_with_clock(config, SystemTime::now(), Instant::now)
    }

    /// Create a sink with an injected wall anchor and monotonic clock.
    ///
    /// The caller can reproduce timestamps by injecting both values. Later
    /// wall-clock adjustments do not change the sink's time base. Concurrent
    /// producers may enqueue timestamps out of order.
    pub fn channel_with_clock(
        config: TelemetryConfig,
        wall_start: SystemTime,
        clock: impl Clock + 'static,
    ) -> (Self, TelemetryReceiver) {
        use std::hash::{BuildHasher, RandomState};

        let (sender, receiver) = mpsc::sync_channel(config.capacity);
        let sampling_seed = config
            .sampling_seed
            .unwrap_or_else(|| RandomState::new().hash_one(0_u8));
        let inner = SinkInner {
            sender,
            sampling: config.sampling,
            sampling_seed,
            monotonic_start: clock.now(),
            unix_start_ms: millis(wall_start.duration_since(UNIX_EPOCH).unwrap_or_default()),
            clock: Arc::new(clock),
            key: ArcSwapOption::new(
                config
                    .key
                    .map(|(epoch, key)| Arc::new(EpochKey::new(epoch, key))),
            ),
            key_writer: Mutex::new(()),
            global: Counters::default(),
            scopes: Mutex::new(HashMap::new()),
        };
        (Self(Arc::new(inner)), receiver)
    }

    /// Register a listener-only cohort without identity pseudonyms.
    ///
    /// Call this at configuration time. Repeated registration of the same
    /// label shares counters and consumes one cohort slot.
    pub fn scope(&self, listener: u16) -> Result<TelemetryScope, TelemetryConfigError> {
        self.register_scope(listener, None)
    }

    /// Register a cohort for one explicitly provisioned tenant on a listener.
    ///
    /// The tenant must come from application configuration or a verified
    /// identity. This control-plane operation does not belong on the receive
    /// path. Each sink retains at most [`MAX_TELEMETRY_SCOPES`] cohorts.
    pub fn tenant_scope(
        &self,
        listener: u16,
        tenant: impl Into<Arc<str>>,
    ) -> Result<TelemetryScope, TelemetryConfigError> {
        if self.0.key.load().is_none() {
            return Err(TelemetryConfigError::MissingKey);
        }
        let tenant = tenant.into();
        if tenant.trim() != tenant.as_ref() || !valid_identity(&tenant) {
            return Err(TelemetryConfigError::InvalidTenant);
        }
        self.register_scope(listener, Some(tenant))
    }

    fn register_scope(
        &self,
        listener: u16,
        tenant: Option<Arc<str>>,
    ) -> Result<TelemetryScope, TelemetryConfigError> {
        let mut scopes = self
            .0
            .scopes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (listener, tenant.clone());
        let counters = if let Some(counters) = scopes.get(&key) {
            Arc::clone(counters)
        } else {
            if scopes.len() >= MAX_TELEMETRY_SCOPES {
                return Err(TelemetryConfigError::ScopeCapacity);
            }
            let ordinal = scopes.len() as u64;
            let counters = Arc::new(ScopedCounters {
                seed: mix(self.0.sampling_seed ^ ordinal),
                counts: Counters::default(),
            });
            scopes.insert(key, Arc::clone(&counters));
            counters
        };
        Ok(TelemetryScope {
            sink: self.clone(),
            listener,
            tenant,
            counters,
        })
    }

    /// Install a new secret and strictly increasing identity epoch.
    ///
    /// In-progress records keep their original immutable key and epoch.
    /// Buffered records may drain later with their previous epoch. Compare
    /// pseudonyms only in their own epoch.
    pub fn rotate_key(&self, epoch: u64, key: [u8; 32]) -> Result<(), TelemetryConfigError> {
        let _guard = self
            .0
            .key_writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = self.0.key.load();
        let previous = previous.as_ref().ok_or(TelemetryConfigError::MissingKey)?;
        if epoch <= previous.epoch {
            return Err(TelemetryConfigError::KeyEpoch);
        }
        self.0.key.store(Some(Arc::new(EpochKey::new(epoch, key))));
        Ok(())
    }

    /// Snapshot aggregate counts spanning all scopes.
    pub fn stats(&self) -> TelemetryStats {
        self.0.global.stats()
    }
}

fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn valid_identity(identity: &str) -> bool {
    !identity.is_empty()
        && identity.len() <= MAX_TELEMETRY_IDENTITY_BYTES
        && !identity.chars().any(char::is_control)
}

/// Cloneable recorder for a trusted listener or listener-and-tenant cohort.
#[derive(Clone)]
pub struct TelemetryScope {
    sink: TelemetrySink,
    listener: u16,
    tenant: Option<Arc<str>>,
    counters: Arc<ScopedCounters>,
}

impl fmt::Debug for TelemetryScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelemetryScope")
            .field("listener", &self.listener)
            .field("tenant_scoped", &self.is_tenant_scoped())
            .finish_non_exhaustive()
    }
}

impl TelemetryScope {
    /// Whether the application configured this recorder for a tenant.
    pub fn is_tenant_scoped(&self) -> bool {
        self.tenant.is_some()
    }

    /// Whether this is a tenant-bound recorder for the exact supplied tenant.
    pub fn matches_tenant(&self, tenant: &str) -> bool {
        self.tenant.as_deref() == Some(tenant)
    }

    /// Current identity shown in detail records from this scope.
    pub fn cohort(&self) -> TelemetryCohort {
        let key = self.sink.0.key.load();
        self.cohort_with_key(key.as_deref())
    }

    fn cohort_with_key(&self, key: Option<&EpochKey>) -> TelemetryCohort {
        let identity = self.tenant.as_deref().zip(key);
        TelemetryCohort {
            listener: self.listener,
            key_epoch: identity.map(|(_, key)| key.epoch),
            tenant: identity.map(|(tenant, key)| key.pseudonym(self.listener, tenant, 0, &[])),
        }
    }

    /// Snapshot only this configured cohort's lifetime counts.
    ///
    /// Totals span key epochs. To qualify an epoch-local interval, compare
    /// snapshots taken on either side of an explicit collection boundary.
    pub fn stats(&self) -> TelemetryStats {
        self.counters.counts.stats()
    }

    /// Record a parsed request's ingress decision.
    pub fn record_ingress(
        &self,
        method: &Method,
        transport: TelemetryTransport,
        source: IpAddr,
        decision: &Decision,
    ) {
        let mut event = Event::new(TelemetryStage::Ingress, decision.action.into());
        event.method = Some(method);
        event.transport = transport;
        event.source = Some(source);
        event.decision = Some(decision);
        self.record(event);
    }

    /// Record the result for already resolved route facts and a policy decision.
    ///
    /// A tenant-bound scope only exports route metadata for its own tenant.
    /// Unscoped listeners can report typed route class without destination
    /// identifiers. This evaluates no resolver or authorization.
    pub fn record_authorization(
        &self,
        method: &Method,
        transport: TelemetryTransport,
        source: Option<IpAddr>,
        facts: &RouteFacts<'_>,
        decision: &Decision,
    ) {
        let mut event = Event::new(TelemetryStage::Authorization, decision.action.into());
        event.method = Some(method);
        event.transport = transport;
        event.source = source;
        let route = facts.route.filter(|route| route.is_complete());
        let cross_tenant = self
            .tenant
            .as_deref()
            .zip(route)
            .is_some_and(|(tenant, route)| tenant != route.tenant_id());
        if !cross_tenant {
            event.decision = Some(decision);
            if let Some(route) = route {
                event.route_access = Some(route.access());
                event.route_operation = Some(route.operation());
                event.destination = Some(route.destination_id());
            }
        }
        self.record(event);
    }

    /// Record one completed authentication evaluation at the verifier boundary.
    pub fn record_authentication(
        &self,
        method: &Method,
        transport: TelemetryTransport,
        source: IpAddr,
        outcome: TelemetryAuthOutcome,
    ) {
        let mut event = Event::new(TelemetryStage::Authentication, outcome.into());
        event.method = Some(method);
        event.transport = transport;
        event.source = Some(source);
        self.record(event);
    }

    /// Record a transaction classification supplied by the transaction layer.
    pub fn record_transaction(
        &self,
        method: &Method,
        transport: TelemetryTransport,
        source: Option<IpAddr>,
        transaction: TransactionMatch,
        action: Action,
    ) {
        let mut event = Event::new(TelemetryStage::Transaction, action.into());
        event.method = Some(method);
        event.transport = transport;
        event.source = source;
        event.transaction = Some(transaction);
        self.record(event);
    }

    /// Record a concurrency reservation result or release.
    pub fn record_concurrency(&self, outcome: TelemetryConcurrencyOutcome, in_flight: u32) {
        let mut event = Event::new(TelemetryStage::Concurrency, outcome.into());
        event.concurrency_in_flight = Some(in_flight);
        self.record(event);
    }

    fn record(&self, event: Event<'_>) {
        let sink = &self.sink.0;
        let local = &self.counters.counts;
        let hypothetical = event.decision.and_then(|decision| decision.would_action);
        sink.global
            .offer(event.stage, event.outcome, event.transaction, hypothetical);
        let ordinal = local.offer(event.stage, event.outcome, event.transaction, hypothetical);
        let both = |counter: fn(&Counters) -> &AtomicU64| {
            counter(&sink.global).fetch_add(1, Ordering::Relaxed);
            counter(local).fetch_add(1, Ordering::Relaxed);
        };
        if !sink.sampling.selected(self.counters.seed, ordinal) {
            both(|counts| &counts.not_sampled);
            return;
        }

        both(|counts| &counts.sampled);
        let detail = self.detail(event);
        match sink.sender.try_send(detail) {
            Ok(()) => both(|counts| &counts.enqueued),
            Err(TrySendError::Full(_)) => both(|counts| &counts.dropped_full),
            Err(TrySendError::Disconnected(_)) => both(|counts| &counts.dropped_disconnected),
        }
    }

    fn detail(&self, event: Event<'_>) -> TelemetryDetail {
        let sink = &self.sink.0;
        let key = self.tenant.as_ref().map(|_| sink.key.load());
        let key = key.as_ref().and_then(|key| key.as_deref());
        let cohort = self.cohort_with_key(key);
        let identity = self.tenant.as_deref().zip(key);
        let source = identity.and_then(|(tenant, key)| {
            event.source.map(|source| match source.to_canonical() {
                IpAddr::V4(ip) => key.pseudonym(self.listener, tenant, 1, &ip.octets()),
                IpAddr::V6(ip) => key.pseudonym(self.listener, tenant, 2, &ip.octets()),
            })
        });
        let destination = identity.and_then(|(tenant, key)| {
            event
                .destination
                .filter(|destination| valid_identity(destination))
                .map(|destination| key.pseudonym(self.listener, tenant, 3, destination.as_bytes()))
        });
        let decision = event.decision;
        let sampled_at = sink
            .clock
            .now()
            .saturating_duration_since(sink.monotonic_start);
        TelemetryDetail {
            schema_version: TELEMETRY_SCHEMA_VERSION,
            unix_time_ms: sink.unix_start_ms.saturating_add(millis(sampled_at)),
            listener: cohort.listener,
            stage: event.stage,
            outcome: event.outcome,
            method: event.method.map(TelemetryMethod::from),
            transport: event.transport,
            transaction: event.transaction,
            route_access: event.route_access,
            route_operation: event.route_operation,
            reason: decision.map(|decision| decision.reason),
            mode: decision.map(|decision| decision.mode),
            would_action: decision.and_then(|decision| decision.would_action),
            rule_id: decision
                .and_then(|decision| decision.rule_id.as_deref())
                .and_then(TelemetryRuleId::from_configured_label),
            revision: decision.and_then(|decision| decision.revision),
            concurrency_in_flight: event.concurrency_in_flight,
            sampling_numerator: sink.sampling.numerator(),
            sampling_denominator: sink.sampling.denominator(),
            key_epoch: cohort.key_epoch,
            tenant: cohort.tenant,
            source,
            destination,
        }
    }
}

struct Event<'a> {
    stage: TelemetryStage,
    outcome: TelemetryOutcome,
    method: Option<&'a Method>,
    transport: TelemetryTransport,
    source: Option<IpAddr>,
    decision: Option<&'a Decision>,
    transaction: Option<TransactionMatch>,
    route_access: Option<RouteAccess>,
    route_operation: Option<RouteOperation>,
    destination: Option<&'a str>,
    concurrency_in_flight: Option<u32>,
}

impl Event<'_> {
    fn new(stage: TelemetryStage, outcome: TelemetryOutcome) -> Self {
        Self {
            stage,
            outcome,
            method: None,
            transport: TelemetryTransport::Unknown,
            source: None,
            decision: None,
            transaction: None,
            route_access: None,
            route_operation: None,
            destination: None,
            concurrency_in_flight: None,
        }
    }
}
