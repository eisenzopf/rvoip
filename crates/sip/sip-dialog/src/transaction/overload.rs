//! Early, stateless admission for new dialog-forming INVITEs.
//!
//! An overloaded server must refuse excess new calls far more cheaply than it
//! admits them, or shedding itself becomes the overload. [`NewCallAdmission`]
//! classifies requests cheaply, lets in-dialog requests, retransmissions, ACK
//! and CANCEL through, and answers excess *new* INVITEs with a stateless
//! `503 Service Unavailable` (RFC 3261 §8.2.6) before any transaction,
//! dialog, session or media state exists.
//!
//! Each [`TransactionManager`](crate::transaction::TransactionManager) owns
//! one gate. The transaction layer only reads it; the application, which can
//! see sessions, memory and executor health, sets the [`AdmissionMode`] and
//! [`AdmissionLevel`] at run time. Fractional shedding is deterministic per
//! Call-ID while the level is unchanged, so a retransmitted INVITE gets an
//! identical 503 (same To tag), and the ACK for that 503 is absorbed without
//! reaching the transaction user.
//!
//! Over UDP, TCP and WebSocket the gate runs on the transaction manager's
//! dispatch path, before the request can create a server transaction. Over
//! TLS it can run earlier still, on the connection reader before the request
//! enters the bounded transport event queue. That path consults the managed
//! transaction registry and remembers recent decisions so retransmissions
//! do not consume additional new-call capacity.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use rvoip_sip_core::prelude::*;
use rvoip_sip_core::types::retry_after::RetryAfter;
use rvoip_sip_transport::transport::TransportType;
use rvoip_sip_transport::{
    IngressAdmissionHook, IngressAdmissionId, IngressVerdict, Transport, TransportRoute,
};
use sha2::{Digest, Sha256};

use super::authorization::SipRequestIngressContext;
use super::manager::{ServerTransactionMatchKey, ServerTransactionMatchRegistry};

/// To-tag prefix of every stateless overload 503 sent by this crate. An ACK
/// carrying it acknowledges such a 503 and is absorbed.
pub const OVERLOAD_TO_TAG_PREFIX: &str = "rvoip-ovl-";
const OVERLOAD_TO_TAG_DOMAIN: &[u8] = b"rvoip-overload-503-v1";
/// A rejection must never stall the dispatcher behind a busy shared writer.
/// Past this budget the 503 is dropped and counted; the peer's own
/// retransmission gets another chance.
const OVERLOAD_REJECT_SEND_BUDGET: Duration = Duration::from_millis(25);
/// Default 64 * T1 transaction window. Expiry never extends on replay.
const TLS_ADMISSION_REPLAY_TTL: Duration = Duration::from_secs(32);
const MAX_TLS_ADMISSION_REPLAYS: usize = 4096;

/// How a [`NewCallAdmission`] gate applies its decisions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AdmissionMode {
    /// Every new INVITE proceeds. This is the default.
    #[default]
    Off,
    /// Decisions are computed and counted as
    /// [`would_reject`](NewCallAdmissionStats::would_reject), never applied.
    Observe,
    /// Rejections are answered with a stateless 503.
    Enforce,
}

impl AdmissionMode {
    fn as_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Observe => 1,
            Self::Enforce => 2,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Observe,
            2 => Self::Enforce,
            _ => Self::Off,
        }
    }
}

/// Ceiling on admitted new calls per second, with a burst allowance.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct NewCallRateLimit {
    /// Sustained admitted new calls per second. Must be finite and positive
    /// for the limit to apply.
    pub max_cps: f64,
    /// New calls admitted back to back before the sustained rate applies.
    /// Values below 1 are treated as 1.
    pub burst: f64,
    /// `Retry-After` seconds on the 503s this limit causes; `None` (the
    /// default) omits the header. `Some(0)` also omits it.
    pub retry_after_secs: Option<u32>,
}

impl NewCallRateLimit {
    /// A limit of `max_cps` sustained new calls per second with a burst of
    /// `burst` calls. Its rejections carry no `Retry-After`.
    pub fn new(max_cps: f64, burst: f64) -> Self {
        Self {
            max_cps,
            burst,
            retry_after_secs: None,
        }
    }

    /// Answer the rejections this limit causes with `Retry-After: seconds`
    /// (RFC 3261 §21.5.4), so a caller backs off instead of retrying at once.
    pub fn with_retry_after_secs(mut self, seconds: u32) -> Self {
        self.retry_after_secs = Some(seconds);
        self
    }
}

/// Initial configuration of a [`NewCallAdmission`] gate.
///
/// The default is [`AdmissionMode::Off`] with no rate limit: every new INVITE
/// reaches the transaction user, as before this gate existed.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct NewCallAdmissionConfig {
    /// Initial mode. Default: [`AdmissionMode::Off`].
    pub mode: AdmissionMode,
    /// Initial rate limit. Default: `None`.
    pub rate_limit: Option<NewCallRateLimit>,
}

impl NewCallAdmissionConfig {
    /// A configuration with `mode` and no rate limit.
    pub fn new(mode: AdmissionMode) -> Self {
        Self {
            mode,
            rate_limit: None,
        }
    }

    /// Cap admitted new calls with `limit`.
    pub fn with_rate_limit(mut self, limit: NewCallRateLimit) -> Self {
        self.rate_limit = Some(limit);
        self
    }

    /// True unless the mode is [`AdmissionMode::Off`].
    pub fn is_enabled(&self) -> bool {
        self.mode != AdmissionMode::Off
    }
}

/// The level an application controller publishes to a gate.
///
/// A closed gate rejects every new INVITE. An open gate rejects
/// `shed_per_million` of Call-IDs, chosen by a stable hash so retransmissions
/// get the same answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AdmissionLevel {
    /// Reject every new INVITE.
    pub closed: bool,
    /// Fraction of new Call-IDs to reject, in parts per million (capped at
    /// 1,000,000). Ignored while closed.
    pub shed_per_million: u32,
    /// `Retry-After` seconds on rejections made at this level; `None` omits
    /// the header.
    pub retry_after_secs: Option<u32>,
}

impl AdmissionLevel {
    /// Admit every new INVITE (subject to the rate limit).
    pub fn open() -> Self {
        Self::default()
    }

    /// Reject every new INVITE.
    pub fn closed(retry_after_secs: Option<u32>) -> Self {
        Self {
            closed: true,
            shed_per_million: 0,
            retry_after_secs,
        }
    }

    /// Reject `shed_per_million` of new Call-IDs.
    pub fn shedding(shed_per_million: u32, retry_after_secs: Option<u32>) -> Self {
        Self {
            closed: false,
            shed_per_million: shed_per_million.min(1_000_000),
            retry_after_secs,
        }
    }
}

/// Outcome of [`NewCallAdmission::decide`] for one new INVITE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AdmissionDecision {
    /// Let the INVITE create its transaction.
    Admit,
    /// Answer with a stateless 503; `retry_after_secs` of `None` omits the
    /// `Retry-After` header.
    Reject {
        /// `Retry-After` seconds for the 503.
        retry_after_secs: Option<u32>,
    },
}

/// Snapshot of a gate's configuration and counters.
///
/// The counters are read one at a time, not as one atomic snapshot, so
/// consumers should work with deltas and tolerate a few calls of skew.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct NewCallAdmissionStats {
    /// Current mode.
    pub mode: AdmissionMode,
    /// Current level.
    pub level: AdmissionLevel,
    /// Current rate limit.
    pub rate_limit: Option<NewCallRateLimit>,
    /// Answerable, dialog-forming INVITE packets reaching this gate layer,
    /// including retransmissions, even while the gate is off.
    pub invite_packets: u64,
    /// Successfully allocated server transactions for dialog-forming INVITEs.
    /// Includes transactions used to send validation or authorization failures.
    pub invite_transactions: u64,
    /// New INVITEs decided while the mode was not [`AdmissionMode::Off`].
    pub decisions: u64,
    /// New INVITEs rejected under [`AdmissionMode::Enforce`].
    pub rejected: u64,
    /// New INVITEs that would have been rejected under
    /// [`AdmissionMode::Observe`].
    pub would_reject: u64,
    /// Rejections, or would-be rejections, caused by the rate limit.
    pub rate_limited: u64,
    /// New INVITEs rejected directly by a TLS connection reader (a subset
    /// of `rejected`). Replaying a 503 for the same INVITE adds only a packet.
    pub tls_ingress_rejected: u64,
    /// ACKs for stateless overload 503s absorbed before the transaction user.
    pub acks_absorbed: u64,
    /// Stateless 503s that could not be sent within their budget.
    pub reject_sends_dropped: u64,
    /// True once [`NewCallAdmission::tls_ingress_hook`] was requested.
    /// This reports configuration and does not prove a message used the hook.
    pub tls_ingress_attached: bool,
}

impl NewCallAdmissionStats {
    /// New INVITEs let through (`decisions - rejected`). Under
    /// [`AdmissionMode::Observe`] this includes would-be rejections.
    pub fn admitted(&self) -> u64 {
        self.decisions.saturating_sub(self.rejected)
    }
}

/// A transaction manager's new-call admission gate.
///
/// The new-call limiter and its control settings are atomic. The TLS hook
/// shares a short, bounded replay cache across its readers.
#[derive(Debug)]
pub struct NewCallAdmission {
    mode: AtomicU8,
    closed: AtomicBool,
    shed_per_million: AtomicU32,
    /// `Retry-After` for rejections at the current level (0 omits it).
    retry_after_secs: AtomicU32,
    /// GCRA emission interval in nanoseconds (0 disables the rate limit).
    rate_interval_ns: AtomicU64,
    /// GCRA burst tolerance in nanoseconds.
    rate_tolerance_ns: AtomicU64,
    /// GCRA theoretical arrival time in nanoseconds since `epoch`.
    rate_tat_ns: AtomicU64,
    rate_max_cps_bits: AtomicU64,
    rate_burst_bits: AtomicU64,
    /// `Retry-After` for rate-limit rejections (0 omits it).
    rate_retry_after_secs: AtomicU32,
    epoch: Instant,
    invite_packets: AtomicU64,
    invite_transactions: AtomicU64,
    decisions: AtomicU64,
    rejected: AtomicU64,
    would_reject: AtomicU64,
    rate_limited: AtomicU64,
    tls_ingress_rejected: AtomicU64,
    acks_absorbed: AtomicU64,
    reject_sends_dropped: AtomicU64,
    tls_ingress_attached: AtomicBool,
    tls_admission_id: IngressAdmissionId,
    tls_replay: Mutex<TlsAdmissionReplay>,
    tls_match_registry: OnceLock<Weak<ServerTransactionMatchRegistry>>,
}

type ReplayKey = [u8; 32];

#[derive(Default)]
struct TlsAdmissionReplay {
    entries: HashMap<ReplayKey, AdmissionDecision>,
    expiries: VecDeque<(Instant, ReplayKey)>,
}

impl std::fmt::Debug for TlsAdmissionReplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsAdmissionReplay")
            .field("entries", &self.entries.len())
            .finish()
    }
}

impl TlsAdmissionReplay {
    fn discard_expired(&mut self, now: Instant) {
        while let Some(&(inserted, key)) = self.expiries.front() {
            if now.saturating_duration_since(inserted) < TLS_ADMISSION_REPLAY_TTL {
                break;
            }
            self.expiries.pop_front();
            self.entries.remove(&key);
        }
    }

    fn get_or_decide(
        &mut self,
        key: ReplayKey,
        now: Instant,
        decide: impl FnOnce() -> AdmissionDecision,
    ) -> Option<(AdmissionDecision, bool)> {
        self.discard_expired(now);
        if let Some(&decision) = self.entries.get(&key) {
            return Some((decision, false));
        }
        if self.entries.len() >= MAX_TLS_ADMISSION_REPLAYS {
            return None;
        }
        let decision = decide();
        self.entries.insert(key, decision);
        self.expiries.push_back((now, key));
        Some((decision, true))
    }
}

fn replay_key(match_key: &ServerTransactionMatchKey) -> ReplayKey {
    struct Fingerprint(Sha256);

    impl Hasher for Fingerprint {
        fn finish(&self) -> u64 {
            let digest = self.0.clone().finalize();
            let mut prefix = [0; 8];
            prefix.copy_from_slice(&digest[..8]);
            u64::from_ne_bytes(prefix)
        }

        fn write(&mut self, bytes: &[u8]) {
            self.0.update(bytes);
        }
    }

    let mut fingerprint = Fingerprint(Sha256::new());
    match_key.hash(&mut fingerprint);
    fingerprint.0.finalize().into()
}

impl Default for NewCallAdmission {
    fn default() -> Self {
        Self::new(NewCallAdmissionConfig::default())
    }
}

impl NewCallAdmission {
    /// A gate with `config`'s mode and rate limit and an open level.
    pub fn new(config: NewCallAdmissionConfig) -> Self {
        let gate = Self {
            mode: AtomicU8::new(config.mode.as_u8()),
            closed: AtomicBool::new(false),
            shed_per_million: AtomicU32::new(0),
            retry_after_secs: AtomicU32::new(0),
            rate_interval_ns: AtomicU64::new(0),
            rate_tolerance_ns: AtomicU64::new(0),
            rate_tat_ns: AtomicU64::new(0),
            rate_max_cps_bits: AtomicU64::new(0),
            rate_burst_bits: AtomicU64::new(0),
            rate_retry_after_secs: AtomicU32::new(0),
            epoch: Instant::now(),
            invite_packets: AtomicU64::new(0),
            invite_transactions: AtomicU64::new(0),
            decisions: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            would_reject: AtomicU64::new(0),
            rate_limited: AtomicU64::new(0),
            tls_ingress_rejected: AtomicU64::new(0),
            acks_absorbed: AtomicU64::new(0),
            reject_sends_dropped: AtomicU64::new(0),
            tls_ingress_attached: AtomicBool::new(false),
            tls_admission_id: IngressAdmissionId::allocate(),
            tls_replay: Mutex::default(),
            tls_match_registry: OnceLock::new(),
        };
        gate.set_rate_limit(config.rate_limit);
        gate
    }

    /// Current mode.
    pub fn mode(&self) -> AdmissionMode {
        AdmissionMode::from_u8(self.mode.load(Ordering::Relaxed))
    }

    /// Change the mode.
    pub fn set_mode(&self, mode: AdmissionMode) {
        self.mode.store(mode.as_u8(), Ordering::Relaxed);
    }

    /// Current level.
    pub fn level(&self) -> AdmissionLevel {
        AdmissionLevel {
            closed: self.closed.load(Ordering::Acquire),
            shed_per_million: self.shed_per_million.load(Ordering::Relaxed),
            retry_after_secs: nonzero(self.retry_after_secs.load(Ordering::Relaxed)),
        }
    }

    /// Publish a new level.
    pub fn set_level(&self, level: AdmissionLevel) {
        self.shed_per_million
            .store(level.shed_per_million.min(1_000_000), Ordering::Relaxed);
        self.retry_after_secs
            .store(level.retry_after_secs.unwrap_or(0), Ordering::Relaxed);
        self.closed.store(level.closed, Ordering::Release);
    }

    /// Cap admitted new calls, or remove the cap with `None`. A limit whose
    /// `max_cps` is not finite and positive also removes the cap.
    pub fn set_rate_limit(&self, limit: Option<NewCallRateLimit>) {
        let Some(limit) = limit.filter(|limit| limit.max_cps.is_finite() && limit.max_cps > 0.0)
        else {
            self.rate_interval_ns.store(0, Ordering::Relaxed);
            return;
        };
        let burst = if limit.burst.is_finite() {
            limit.burst.max(1.0)
        } else {
            1.0
        };
        let interval = (1e9 / limit.max_cps).max(1.0) as u64;
        let tolerance = (interval as f64 * burst) as u64;
        self.rate_max_cps_bits
            .store(limit.max_cps.to_bits(), Ordering::Relaxed);
        self.rate_burst_bits
            .store(burst.to_bits(), Ordering::Relaxed);
        self.rate_retry_after_secs
            .store(limit.retry_after_secs.unwrap_or(0), Ordering::Relaxed);
        self.rate_tolerance_ns.store(tolerance, Ordering::Relaxed);
        self.rate_interval_ns.store(interval, Ordering::Release);
    }

    fn rate_limit(&self) -> Option<NewCallRateLimit> {
        (self.rate_interval_ns.load(Ordering::Acquire) != 0).then(|| NewCallRateLimit {
            retry_after_secs: nonzero(self.rate_retry_after_secs.load(Ordering::Relaxed)),
            ..NewCallRateLimit::new(
                f64::from_bits(self.rate_max_cps_bits.load(Ordering::Relaxed)),
                f64::from_bits(self.rate_burst_bits.load(Ordering::Relaxed)),
            )
        })
    }

    fn clock_ns(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    /// Lock-free GCRA: true when one more call fits under the rate limit.
    fn rate_allows(&self) -> bool {
        let interval = self.rate_interval_ns.load(Ordering::Acquire);
        if interval == 0 {
            return true;
        }
        let tolerance = self.rate_tolerance_ns.load(Ordering::Relaxed);
        let now = self.clock_ns();
        let mut tat = self.rate_tat_ns.load(Ordering::Relaxed);
        loop {
            let next = tat.max(now).saturating_add(interval);
            if next.saturating_sub(now) > tolerance.saturating_add(interval) {
                return false;
            }
            match self.rate_tat_ns.compare_exchange_weak(
                tat,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(current) => tat = current,
            }
        }
    }

    /// Decide for one new dialog-forming INVITE identified by `call_id`.
    ///
    /// Under [`AdmissionMode::Observe`] a rejection is counted and
    /// [`AdmissionDecision::Admit`] is returned.
    pub fn decide(&self, call_id: &str) -> AdmissionDecision {
        let mode = self.mode();
        if mode == AdmissionMode::Off {
            return AdmissionDecision::Admit;
        }
        self.decisions.fetch_add(1, Ordering::Relaxed);
        let decision = if self.closed.load(Ordering::Acquire) {
            AdmissionDecision::Reject {
                retry_after_secs: nonzero(self.retry_after_secs.load(Ordering::Relaxed)),
            }
        } else {
            let shed = self.shed_per_million.load(Ordering::Relaxed);
            if shed > 0 && call_id_bucket(call_id) < shed {
                AdmissionDecision::Reject {
                    retry_after_secs: nonzero(self.retry_after_secs.load(Ordering::Relaxed)),
                }
            } else if !self.rate_allows() {
                self.rate_limited.fetch_add(1, Ordering::Relaxed);
                AdmissionDecision::Reject {
                    retry_after_secs: nonzero(self.rate_retry_after_secs.load(Ordering::Relaxed)),
                }
            } else {
                AdmissionDecision::Admit
            }
        };
        match (mode, decision) {
            (_, AdmissionDecision::Admit) => AdmissionDecision::Admit,
            (AdmissionMode::Observe, AdmissionDecision::Reject { .. }) => {
                self.would_reject.fetch_add(1, Ordering::Relaxed);
                AdmissionDecision::Admit
            }
            (_, reject) => {
                self.rejected.fetch_add(1, Ordering::Relaxed);
                reject
            }
        }
    }

    /// Snapshot of the configuration and counters.
    pub fn stats(&self) -> NewCallAdmissionStats {
        NewCallAdmissionStats {
            mode: self.mode(),
            level: self.level(),
            rate_limit: self.rate_limit(),
            invite_packets: self.invite_packets.load(Ordering::Relaxed),
            invite_transactions: self.invite_transactions.load(Ordering::Relaxed),
            decisions: self.decisions.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
            would_reject: self.would_reject.load(Ordering::Relaxed),
            rate_limited: self.rate_limited.load(Ordering::Relaxed),
            tls_ingress_rejected: self.tls_ingress_rejected.load(Ordering::Relaxed),
            acks_absorbed: self.acks_absorbed.load(Ordering::Relaxed),
            reject_sends_dropped: self.reject_sends_dropped.load(Ordering::Relaxed),
            tls_ingress_attached: self.tls_ingress_attached(),
        }
    }

    /// A TLS ingress hook that applies this gate on the connection reader.
    ///
    /// Install it with
    /// [`TlsFlowConfig::with_ingress_admission`](rvoip_sip_transport::TlsFlowConfig::with_ingress_admission).
    /// New INVITEs are then decided, and rejected statelessly, before they
    /// enter the bounded transport event queue, and ACKs for those 503s are
    /// absorbed there. A passed request carries a receipt for the exact
    /// gate that decided it. If replay tracking is full, an unmarked pass
    /// delegates admission to the transaction layer.
    ///
    /// [`TransportManager`](crate::transaction::transport::TransportManager)
    /// attaches this hook itself when its
    /// [`new_call_admission`](crate::transaction::transport::TransportManagerConfig::new_call_admission)
    /// mode is not [`AdmissionMode::Off`] and the application did not supply
    /// its own hook.
    pub fn tls_ingress_hook(self: &Arc<Self>) -> IngressAdmissionHook {
        self.tls_ingress_attached.store(true, Ordering::Release);
        let gate = Arc::clone(self);
        IngressAdmissionHook::with_context(move |message, context| {
            let Message::Request(request) = message else {
                return IngressVerdict::Pass;
            };
            if !context.fully_decoded || !matches!(request.method(), Method::Invite | Method::Ack) {
                return IngressVerdict::Pass;
            }
            let ingress = SipRequestIngressContext {
                source: context.source,
                destination: context.destination,
                transport_type: TransportType::Tls,
                flow_id: Some(context.flow_id),
                connection_metadata: context.connection_metadata.cloned(),
            };
            gate.tls_ingress_verdict(request, &ingress)
        })
    }

    fn tls_ingress_attached(&self) -> bool {
        self.tls_ingress_attached.load(Ordering::Acquire)
    }

    pub(super) fn bind_tls_match_registry(&self, registry: Weak<ServerTransactionMatchRegistry>) {
        let _ = self.tls_match_registry.set(registry);
    }

    pub(super) fn already_charged_at_tls_ingress(
        &self,
        context: &SipRequestIngressContext,
    ) -> bool {
        context.transport_type == TransportType::Tls
            && context
                .flow_id
                .and_then(|flow_id| flow_id.ingress_admission_id())
                == Some(self.tls_admission_id)
    }

    fn tls_ingress_verdict(
        &self,
        request: &Request,
        ingress: &SipRequestIngressContext,
    ) -> IngressVerdict {
        let new_dialog_invite = is_new_dialog_invite(request);
        let overload_ack = matches_stateless_reject_ack(request);
        if !(new_dialog_invite || overload_ack)
            || !rvoip_sip_core::validation::is_answerable(request)
        {
            return IngressVerdict::Pass;
        }
        let Some(mut match_key) = ServerTransactionMatchKey::from_request(request, ingress) else {
            return IngressVerdict::Pass;
        };
        if overload_ack {
            match_key = match_key.for_invite_ack(request);
        }
        if self
            .tls_match_registry
            .get()
            .and_then(Weak::upgrade)
            .is_some_and(|registry| registry.contains_exact(&match_key))
        {
            // Preserve the transaction manager's handling of existing
            // requests, including an ACK racing publication.
            return IngressVerdict::Pass;
        }

        let key = replay_key(&match_key);
        let mut replay = match self.tls_replay.lock() {
            Ok(replay) => replay,
            Err(poisoned) => poisoned.into_inner(),
        };
        let now = Instant::now();
        if overload_ack {
            replay.discard_expired(now);
            if matches!(
                replay.entries.get(&key),
                Some(AdmissionDecision::Reject { .. })
            ) {
                self.record_ack_absorbed();
                return IngressVerdict::Absorb;
            }
            return IngressVerdict::Pass;
        }
        let Some((decision, first)) =
            replay.get_or_decide(key, now, || self.decide(call_id_of(request)))
        else {
            // With no receipt the transaction manager owns accounting and
            // evaluation. A saturated cache cannot grant permission.
            return IngressVerdict::Pass;
        };
        drop(replay);

        self.record_invite_packet();
        match decision {
            AdmissionDecision::Admit => IngressVerdict::PassWithAdmission(self.tls_admission_id),
            AdmissionDecision::Reject { retry_after_secs } => {
                if first {
                    self.tls_ingress_rejected.fetch_add(1, Ordering::Relaxed);
                }
                let response = build_overload_response(request, retry_after_secs);
                IngressVerdict::Respond(Bytes::from(Message::Response(response).to_bytes()))
            }
        }
    }

    pub(super) fn record_invite_packet(&self) {
        self.invite_packets.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_invite_transaction(&self) {
        self.invite_transactions.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_ack_absorbed(&self) {
        self.acks_absorbed.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_reject_send_dropped(&self) {
        self.reject_sends_dropped.fetch_add(1, Ordering::Relaxed);
    }
}

fn nonzero(value: u32) -> Option<u32> {
    (value > 0).then_some(value)
}

pub(crate) fn call_id_of(request: &Request) -> &str {
    request.call_id().map(|id| id.as_str()).unwrap_or("")
}

/// Stable 0..1,000,000 bucket for a Call-ID (FNV-1a; not security relevant).
fn call_id_bucket(call_id: &str) -> u32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in call_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash % 1_000_000) as u32
}

/// True when `request` is a new dialog-forming INVITE (no To tag).
pub fn is_new_dialog_invite(request: &Request) -> bool {
    request.method() == Method::Invite && request.to().is_some_and(|to| to.tag().is_none())
}

/// Check whether the request is an ACK whose To tag has the overload prefix.
pub fn is_overload_reject_ack(request: &Request) -> bool {
    request.method() == Method::Ack
        && request
            .to()
            .and_then(|to| to.tag())
            .is_some_and(|tag| tag.starts_with(OVERLOAD_TO_TAG_PREFIX))
}

pub(super) fn matches_stateless_reject_ack(request: &Request) -> bool {
    is_overload_reject_ack(request)
        && request.to().and_then(|to| to.tag()) == Some(overload_to_tag(request).as_str())
}

/// Deterministic local To tag for a rejection of `request`, so every
/// retransmission of one INVITE is answered identically.
fn overload_to_tag(request: &Request) -> String {
    let mut hasher = Sha256::new();
    let mut component = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    };
    component(OVERLOAD_TO_TAG_DOMAIN);
    let branch = request
        .first_via()
        .and_then(|via| via.branch().map(str::to_owned));
    component(branch.as_deref().unwrap_or("").as_bytes());
    component(call_id_of(request).as_bytes());
    component(
        request
            .from()
            .and_then(|from| from.tag())
            .unwrap_or("")
            .as_bytes(),
    );
    component(
        &request
            .cseq()
            .map(|cseq| cseq.sequence())
            .unwrap_or(0)
            .to_be_bytes()[..],
    );
    let digest = hasher.finalize();
    let mut tag = String::with_capacity(OVERLOAD_TO_TAG_PREFIX.len() + 32);
    tag.push_str(OVERLOAD_TO_TAG_PREFIX);
    for byte in &digest[..16] {
        tag.push_str(&format!("{byte:02x}"));
    }
    tag
}

/// Build the RFC 3261 §8.2.6 stateless 503 for `request`: every Via in order,
/// From, To with a deterministic local tag, Call-ID, CSeq, optional
/// `Retry-After` and `Content-Length: 0`. No Record-Route or Contact: the
/// response does not form a dialog.
pub fn build_overload_response(request: &Request, retry_after_secs: Option<u32>) -> Response {
    let mut builder = ResponseBuilder::new(StatusCode::ServiceUnavailable, None);
    for header in request
        .headers
        .iter()
        .filter(|header| matches!(header, TypedHeader::Via(_)))
    {
        builder = builder.header(header.clone());
    }
    if let Some(header) = request.header(&HeaderName::From) {
        builder = builder.header(header.clone());
    }
    if let Some(to) = request.to() {
        let to = if to.tag().is_none() {
            to.clone().with_tag(overload_to_tag(request))
        } else {
            to.clone()
        };
        builder = builder.header(TypedHeader::To(to));
    }
    if let Some(header) = request.header(&HeaderName::CallId) {
        builder = builder.header(header.clone());
    }
    if let Some(header) = request.header(&HeaderName::CSeq) {
        builder = builder.header(header.clone());
    }
    if let Some(seconds) = retry_after_secs {
        builder = builder.header(TypedHeader::RetryAfter(RetryAfter::new(seconds)));
    }
    builder = builder.header(TypedHeader::ContentLength(ContentLength::new(0)));
    builder.build()
}

/// Send a stateless overload 503 within a fixed budget. Never fails the
/// caller; returns `false` when the 503 could not be sent, so the caller can
/// count it. The peer will retransmit.
pub(crate) async fn send_overload_reject(
    request: &Request,
    route: TransportRoute,
    transport: &Arc<dyn Transport>,
    retry_after_secs: Option<u32>,
) -> bool {
    let response = build_overload_response(request, retry_after_secs);
    let send = transport.send_message_via(Message::Response(response), route);
    matches!(
        tokio::time::timeout(OVERLOAD_REJECT_SEND_BUDGET, send).await,
        Ok(Ok(()))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_request(raw: &str) -> Request {
        match rvoip_sip_core::parse_message(raw.as_bytes()).expect("parse request") {
            Message::Request(request) => request,
            Message::Response(_) => panic!("expected a request"),
        }
    }

    fn invite(to_tag: Option<&str>) -> Request {
        let to = match to_tag {
            Some(tag) => format!("To: <sip:bob@example.com>;tag={tag}\r\n"),
            None => "To: <sip:bob@example.com>\r\n".to_string(),
        };
        parse_request(&format!(
            "INVITE sip:bob@example.com SIP/2.0\r\n\
             Via: SIP/2.0/TLS proxy.example.com:5061;branch=z9hG4bKproxy1\r\n\
             Via: SIP/2.0/TLS 10.0.0.1:5061;branch=z9hG4bKorigin1\r\n\
             Max-Forwards: 69\r\n\
             From: <sip:alice@example.com>;tag=fromtag1\r\n\
             {to}\
             Call-ID: call-1@example.com\r\n\
             CSeq: 1 INVITE\r\n\
             Content-Length: 0\r\n\r\n"
        ))
    }

    fn ack_for(response: &Response) -> Request {
        let tag = response.to().and_then(|to| to.tag()).unwrap().to_owned();
        parse_request(&format!(
            "ACK sip:bob@example.com SIP/2.0\r\n\
             Via: SIP/2.0/TLS proxy.example.com:5061;branch=z9hG4bKproxy1\r\n\
             Max-Forwards: 70\r\n\
             From: <sip:alice@example.com>;tag=fromtag1\r\n\
             To: <sip:bob@example.com>;tag={tag}\r\n\
             Call-ID: call-1@example.com\r\n\
             CSeq: 1 ACK\r\n\
             Content-Length: 0\r\n\r\n"
        ))
    }

    fn gate(mode: AdmissionMode) -> NewCallAdmission {
        NewCallAdmission::new(NewCallAdmissionConfig::new(mode))
    }

    #[test]
    fn overload_response_copies_every_via_in_order_and_tags_to() {
        let request = invite(None);
        let response = build_overload_response(&request, Some(12));
        assert_eq!(response.status(), StatusCode::ServiceUnavailable);
        let vias: Vec<_> = response
            .headers
            .iter()
            .filter_map(|header| match header {
                TypedHeader::Via(via) => via.branch().map(str::to_owned),
                _ => None,
            })
            .collect();
        assert_eq!(vias, ["z9hG4bKproxy1", "z9hG4bKorigin1"]);
        let tag = response.to().and_then(|to| to.tag()).expect("To tag");
        assert!(tag.starts_with(OVERLOAD_TO_TAG_PREFIX));
        assert_eq!(response.call_id().unwrap().as_str(), "call-1@example.com");
        assert_eq!(
            response.from().and_then(|from| from.tag()),
            Some("fromtag1")
        );
        let retry_after = response
            .header(&HeaderName::RetryAfter)
            .expect("Retry-After")
            .to_string();
        assert!(retry_after.contains("12"), "{retry_after}");
        assert!(response.header(&HeaderName::ContentLength).is_some());
        assert!(response.header(&HeaderName::RecordRoute).is_none());
        assert!(response.header(&HeaderName::Contact).is_none());
    }

    #[test]
    fn retransmission_gets_identical_tag_and_retry_after_can_be_omitted() {
        let first = build_overload_response(&invite(None), None);
        let second = build_overload_response(&invite(None), None);
        assert_eq!(
            first.to().and_then(|to| to.tag()),
            second.to().and_then(|to| to.tag())
        );
        assert!(first.header(&HeaderName::RetryAfter).is_none());
    }

    #[test]
    fn classification_only_targets_new_invites_and_our_acks() {
        assert!(is_new_dialog_invite(&invite(None)));
        assert!(!is_new_dialog_invite(&invite(Some("remote"))));
        let reject = build_overload_response(&invite(None), None);
        assert!(is_overload_reject_ack(&ack_for(&reject)));
        let foreign = build_overload_response(&invite(Some("remote")), None);
        assert!(!is_overload_reject_ack(&ack_for(&foreign)));
    }

    #[test]
    fn rate_limit_admits_burst_then_rejects_until_tokens_return() {
        let gate = NewCallAdmission::new(
            NewCallAdmissionConfig::new(AdmissionMode::Enforce)
                .with_rate_limit(NewCallRateLimit::new(1000.0, 5.0)),
        );
        let admitted = (0..50)
            .filter(|i| gate.decide(&format!("c{i}")) == AdmissionDecision::Admit)
            .count();
        assert!((5..=8).contains(&admitted), "burst admitted {admitted}");
        let stats = gate.stats();
        assert!(stats.rate_limited > 0);
        assert_eq!(stats.admitted(), admitted as u64);
        assert_eq!(stats.rate_limit, Some(NewCallRateLimit::new(1000.0, 5.0)));
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(gate.decide("later"), AdmissionDecision::Admit);
        gate.set_rate_limit(None);
        assert_eq!(gate.stats().rate_limit, None);
        assert!((0..100).all(|i| gate.decide(&format!("d{i}")) == AdmissionDecision::Admit));
        gate.set_rate_limit(Some(NewCallRateLimit::new(f64::NAN, 1.0)));
        assert_eq!(gate.stats().rate_limit, None);
    }

    #[test]
    fn rate_limit_rejections_carry_its_retry_after() {
        let limit = NewCallRateLimit::new(10.0, 10.0).with_retry_after_secs(2);
        let gate = NewCallAdmission::new(
            NewCallAdmissionConfig::new(AdmissionMode::Enforce).with_rate_limit(limit),
        );
        // A one-second burst: about `max_cps` calls pass back to back, then
        // every rejection names the limit's Retry-After.
        let decisions: Vec<_> = (0..40).map(|i| gate.decide(&format!("r{i}"))).collect();
        let admitted = decisions
            .iter()
            .filter(|decision| **decision == AdmissionDecision::Admit)
            .count();
        assert!((10..=12).contains(&admitted), "burst admitted {admitted}");
        assert!(decisions
            .iter()
            .filter(|decision| **decision != AdmissionDecision::Admit)
            .all(|decision| *decision
                == AdmissionDecision::Reject {
                    retry_after_secs: Some(2)
                }));
        assert_eq!(gate.stats().rate_limit, Some(limit));
        assert_eq!(gate.stats().rate_limited, 40 - admitted as u64);

        // The level's own Retry-After still governs closed-gate rejections,
        // and a limit without one keeps omitting the header.
        gate.set_level(AdmissionLevel::closed(Some(7)));
        assert_eq!(
            gate.decide("closed"),
            AdmissionDecision::Reject {
                retry_after_secs: Some(7)
            }
        );
        gate.set_level(AdmissionLevel::open());
        gate.set_rate_limit(Some(NewCallRateLimit::new(1.0, 1.0)));
        let rejections: Vec<_> = (0..5)
            .map(|i| gate.decide(&format!("n{i}")))
            .filter(|decision| *decision != AdmissionDecision::Admit)
            .collect();
        assert!(!rejections.is_empty());
        assert!(rejections.iter().all(|decision| *decision
            == AdmissionDecision::Reject {
                retry_after_secs: None
            }));
    }

    #[test]
    fn gate_modes_and_deterministic_shedding() {
        let gate = gate(AdmissionMode::Off);
        gate.set_level(AdmissionLevel::closed(Some(20)));
        assert_eq!(gate.decide("a"), AdmissionDecision::Admit);
        assert_eq!(gate.stats().decisions, 0, "Off must not count decisions");

        gate.set_mode(AdmissionMode::Observe);
        assert_eq!(gate.decide("a"), AdmissionDecision::Admit);
        assert_eq!(gate.stats().would_reject, 1);

        gate.set_mode(AdmissionMode::Enforce);
        assert_eq!(
            gate.decide("a"),
            AdmissionDecision::Reject {
                retry_after_secs: Some(20)
            }
        );

        gate.set_level(AdmissionLevel::shedding(500_000, None));
        let first: Vec<_> = (0..200)
            .map(|i| gate.decide(&format!("call-{i}")))
            .collect();
        let second: Vec<_> = (0..200)
            .map(|i| gate.decide(&format!("call-{i}")))
            .collect();
        assert_eq!(first, second);
        let rejected = first
            .iter()
            .filter(|decision| {
                matches!(
                    decision,
                    AdmissionDecision::Reject {
                        retry_after_secs: None
                    }
                )
            })
            .count();
        assert!(
            (60..=140).contains(&rejected),
            "shed fraction far from 50%: {rejected}"
        );

        gate.set_level(AdmissionLevel::open());
        assert_eq!(gate.decide("call-1"), AdmissionDecision::Admit);
        assert_eq!(gate.level(), AdmissionLevel::open());
    }

    #[test]
    fn independent_gates_do_not_share_state() {
        let closed = gate(AdmissionMode::Enforce);
        closed.set_level(AdmissionLevel::closed(None));
        let open = gate(AdmissionMode::Enforce);
        assert!(matches!(
            closed.decide("x"),
            AdmissionDecision::Reject { .. }
        ));
        assert_eq!(open.decide("x"), AdmissionDecision::Admit);
        assert_eq!(open.stats().rejected, 0);
    }

    #[test]
    fn tls_ingress_verdict_answers_new_invites_absorbs_our_acks_and_passes_the_rest() {
        let gate = Arc::new(gate(AdmissionMode::Enforce));
        assert!(!gate.stats().tls_ingress_attached);
        let _hook = gate.tls_ingress_hook();
        assert!(gate.stats().tls_ingress_attached);

        let context = SipRequestIngressContext::new(
            "127.0.0.1:5060".parse().unwrap(),
            "127.0.0.1:5061".parse().unwrap(),
            TransportType::Tls,
        )
        .with_flow_id(rvoip_sip_transport::TransportFlowId::from_process_local_value(42).unwrap());
        let second_context = context.clone().with_flow_id(
            rvoip_sip_transport::TransportFlowId::from_process_local_value(43).unwrap(),
        );

        let first_invite = invite(None);
        for level in [AdmissionLevel::open(), AdmissionLevel::closed(Some(9))] {
            gate.set_level(level);
            assert!(matches!(
                gate.tls_ingress_verdict(&first_invite, &context),
                IngressVerdict::PassWithAdmission(_)
            ));
        }
        assert!(matches!(
            gate.tls_ingress_verdict(&invite(Some("remote")), &second_context),
            IngressVerdict::Pass
        ));

        let IngressVerdict::Respond(bytes) =
            gate.tls_ingress_verdict(&first_invite, &second_context)
        else {
            panic!("a closed gate must answer a new INVITE");
        };
        let Message::Response(response) = rvoip_sip_core::parse_message(&bytes).expect("parse 503")
        else {
            panic!("expected a response");
        };
        assert_eq!(response.status(), StatusCode::ServiceUnavailable);
        assert!(response
            .header(&HeaderName::RetryAfter)
            .is_some_and(|header| header.to_string().contains('9')));

        gate.set_level(AdmissionLevel::open());
        assert_eq!(
            gate.tls_ingress_verdict(&first_invite, &second_context),
            IngressVerdict::Respond(bytes)
        );

        let ack = ack_for(&response);
        assert!(matches!(
            gate.tls_ingress_verdict(&ack, &context),
            IngressVerdict::Pass
        ));
        assert!(matches!(
            gate.tls_ingress_verdict(&ack, &second_context),
            IngressVerdict::Absorb
        ));
        let stats = gate.stats();
        assert_eq!(stats.invite_packets, 4);
        assert_eq!(stats.decisions, 2);
        assert_eq!(stats.tls_ingress_rejected, 1);
        assert_eq!(stats.rejected, 1);
        assert_eq!(stats.acks_absorbed, 1);
    }

    #[test]
    fn tls_replay_cache_keeps_recent_entries_at_capacity_and_reuses_expired_capacity() {
        let gate = gate(AdmissionMode::Enforce);
        gate.set_level(AdmissionLevel::closed(Some(6)));
        let mut replay = gate.tls_replay.lock().unwrap();
        let now = Instant::now();
        let key = |index: usize| {
            let mut key = [0u8; 32];
            key[..8].copy_from_slice(&(index as u64).to_ne_bytes());
            key
        };
        for index in 0..MAX_TLS_ADMISSION_REPLAYS {
            assert_eq!(
                replay.get_or_decide(key(index), now, || AdmissionDecision::Admit),
                Some((AdmissionDecision::Admit, true))
            );
        }
        drop(replay);
        let context = SipRequestIngressContext::new(
            "127.0.0.1:5060".parse().unwrap(),
            "127.0.0.1:5061".parse().unwrap(),
            TransportType::Tls,
        )
        .with_flow_id(rvoip_sip_transport::TransportFlowId::from_process_local_value(42).unwrap());
        assert_eq!(
            gate.tls_ingress_verdict(&invite(None), &context),
            IngressVerdict::Pass,
            "the unmarked request belongs to transaction dispatch at capacity"
        );
        assert_eq!(gate.stats().invite_packets, 0);
        assert_eq!(gate.stats().decisions, 0);

        let mut replay = gate.tls_replay.lock().unwrap();
        let extra = key(MAX_TLS_ADMISSION_REPLAYS);
        let before_expiry = now + TLS_ADMISSION_REPLAY_TTL - Duration::from_millis(1);
        assert_eq!(
            replay.get_or_decide(extra, before_expiry, || panic!(
                "full cache defers new keys"
            )),
            None
        );
        assert_eq!(
            replay.get_or_decide(key(0), before_expiry, || panic!(
                "replay must reuse its decision"
            )),
            Some((AdmissionDecision::Admit, false))
        );
        assert_eq!(
            replay.get_or_decide(extra, now + TLS_ADMISSION_REPLAY_TTL, || {
                AdmissionDecision::Admit
            }),
            Some((AdmissionDecision::Admit, true))
        );
        assert_eq!(replay.entries.len(), 1);
        assert_eq!(replay.expiries.len(), 1);
    }
}
