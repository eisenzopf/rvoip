//! Offline aggregation of one exporter-local observation window.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::telemetry::{
    TelemetryCohort, TelemetryDetail, TelemetryOutcome, TelemetryStage, TelemetryStats,
    TELEMETRY_SCHEMA_VERSION,
};
use crate::{Action, Mode, RouteAccess, TransactionMatch};

/// Maximum drained detail records accepted for one observation window.
pub const MAX_DISCOVERY_WINDOW_DETAILS: usize = 65_536;

const STAGES: [TelemetryStage; 5] = [
    TelemetryStage::Ingress,
    TelemetryStage::Transaction,
    TelemetryStage::Authentication,
    TelemetryStage::Authorization,
    TelemetryStage::Concurrency,
];
const OUTCOMES: [TelemetryOutcome; 13] = [
    TelemetryOutcome::Continue,
    TelemetryOutcome::Discard,
    TelemetryOutcome::Deny,
    TelemetryOutcome::Authenticated,
    TelemetryOutcome::Anonymous,
    TelemetryOutcome::InitialChallenge,
    TelemetryOutcome::StaleChallenge,
    TelemetryOutcome::VerifiedFailure,
    TelemetryOutcome::Rejected,
    TelemetryOutcome::RateLimited,
    TelemetryOutcome::Unavailable,
    TelemetryOutcome::Acquired,
    TelemetryOutcome::Released,
];
const ACTIONS: [Action; 3] = [Action::Continue, Action::Discard, Action::Deny];
const MATCHES: [TransactionMatch; 4] = [
    TransactionMatch::New,
    TransactionMatch::Existing,
    TransactionMatch::Retransmission,
    TransactionMatch::Unmatched,
];

/// One caller-attested, half-open window from a single exporter cohort.
///
/// Both cumulative snapshots must describe the same recorder and instrumentation
/// at settled boundaries. The interval may not span a reset or identity-key
/// rotation. The caller supplies each drained detail exactly once. Identical
/// detail values can describe different observations and are counted separately.
#[derive(Clone, Copy, Debug)]
pub struct WindowInput<'a> {
    /// Exact listener, tenant and epoch of this window.
    pub cohort: TelemetryCohort,
    /// Inclusive start time in Unix milliseconds.
    pub start_ms: u64,
    /// Exclusive end time in Unix milliseconds.
    pub end_ms: u64,
    /// Cumulative counters at the start boundary.
    pub before: TelemetryStats,
    /// Cumulative counters at the end boundary.
    pub after: TelemetryStats,
    /// Drained observations attributable to this interval.
    pub details: &'a [TelemetryDetail],
}

/// An exact ratio. Zero denominators are represented by an absent ratio.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ObservationRatio {
    /// Count of observations in the subset.
    pub numerator: u64,
    /// Count of observations in the population.
    pub denominator: u64,
}

impl ObservationRatio {
    fn from_counts(numerator: u64, denominator: u64) -> Option<Self> {
        (denominator != 0).then_some(Self {
            numerator,
            denominator,
        })
    }
}

/// Exact counts of the observation path, with separately sampled detail coverage.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WindowCoverage {
    /// All observations offered to the recorder.
    pub offered: u64,
    /// Observations selected for detail.
    pub sampled: u64,
    /// Observations skipped by the sampler.
    pub not_sampled: u64,
    /// Details accepted by the producer's bounded queue.
    pub enqueued: u64,
    /// Detail records actually available to this analysis.
    pub observed: u64,
    /// Selected details lost while the queue was full.
    pub dropped_full: u64,
    /// Selected details lost while the receiver was disconnected.
    pub dropped_disconnected: u64,
    /// Accepted details missing from the supplied interval.
    pub missing_after_enqueue: u64,
    /// Declared sampling probability, available when a detail was observed.
    pub sampling_probability: Option<ObservationRatio>,
}

impl WindowCoverage {
    /// Empirical ratio of sampler-selected to offered observations.
    pub fn sampled_ratio(&self) -> Option<ObservationRatio> {
        ObservationRatio::from_counts(self.sampled, self.offered)
    }

    /// Ratio of queue-accepted details to offered observations.
    pub fn enqueued_ratio(&self) -> Option<ObservationRatio> {
        ObservationRatio::from_counts(self.enqueued, self.offered)
    }

    /// Ratio of supplied details to exact offered observations.
    pub fn observed_ratio(&self) -> Option<ObservationRatio> {
        ObservationRatio::from_counts(self.observed, self.offered)
    }
}

/// Aggregate observations and conservative sample-based evidence for one window.
///
/// This schema carries no raw SIP fingerprint. A redacted or unobserved
/// destination provides no distinct-target evidence.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WindowAnalysis {
    /// Exact listener, tenant and epoch of this window.
    pub cohort: TelemetryCohort,
    /// Inclusive start time in Unix milliseconds.
    pub start_ms: u64,
    /// Exclusive end time in Unix milliseconds.
    pub end_ms: u64,
    /// Verifier-classified successful authentications from exact counters.
    pub verified_auth_successes: u64,
    /// Successful authentications plus verified failures from exact counters.
    pub verified_attempts: u64,
    /// Completed failed proofs from exact counters.
    pub verified_failures: u64,
    /// Stack or application matcher-classified new transactions from exact counters.
    pub new_transactions: u64,
    /// Offers at the authorization stage, whether or not a rule matched.
    pub authorization_attempts: u64,
    /// Effective authorization denials from exact counters.
    pub authorization_denies: u64,
    /// Hypothetical authorization denials from exact counters.
    pub authorization_would_denies: u64,
    /// The largest concurrency gauge observed on a detail event.
    ///
    /// A gauge value between observations is outside this measurement.
    pub observed_peak_concurrency: Option<u32>,
    /// A lower bound on distinct denied provisioned protected destinations.
    pub denied_destinations_observed: usize,
    /// Count of sampled effective or hypothetical authorization denials.
    /// An observation is counted once if both signals are present.
    pub denied_destination_details: u64,
    /// Sampled denials without an exportable protected destination tag.
    pub unidentified_denial_details: u64,
    /// Selection, enqueue and collection completeness of the interval.
    pub coverage: WindowCoverage,
}

/// Position of a cumulative counter snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SnapshotBoundary {
    /// Start of the half-open interval.
    Before,
    /// End of the half-open interval.
    After,
}

/// A structural failure in the supplied interval, counters, or details.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WindowError {
    /// Start must precede end.
    InvalidWindow,
    /// A cohort has only one of epoch or tenant.
    InvalidCohort,
    /// The detail list exceeds the bounded analysis budget.
    TooManyDetails,
    /// A cumulative snapshot uses an unsupported schema.
    StatsSchema {
        /// Which snapshot uses the unsupported schema.
        boundary: SnapshotBoundary,
        /// Version supplied by the exporter.
        found: u16,
    },
    /// A cumulative snapshot does not describe conserved counter totals.
    SnapshotConservation {
        /// Which snapshot has inconsistent totals.
        boundary: SnapshotBoundary,
    },
    /// A counter went backwards across the interval.
    CounterRegression,
    /// Interval deltas do not describe compatible stage outcomes.
    IntervalConservation,
    /// Declared full sampling disagrees with the interval's skipped count.
    IntervalSampling,
    /// More details were supplied than were accepted by the queue.
    DetailCountExceedsEnqueued,
    /// A detail uses an unsupported schema.
    DetailSchema {
        /// Position of the detail in the supplied sequence.
        index: usize,
        /// Version supplied by the exporter.
        found: u16,
    },
    /// A detail timestamp is outside this half-open window.
    DetailTime {
        /// Position of the detail in the supplied sequence.
        index: usize,
    },
    /// A detail belongs to a different cohort or epoch.
    DetailCohort {
        /// Position of the detail in the supplied sequence.
        index: usize,
    },
    /// A detail contains incompatible stage metadata.
    DetailSignals {
        /// Position of the detail in the supplied sequence.
        index: usize,
    },
    /// Sampling probability is either invalid or inconsistent within the window.
    DetailSampling {
        /// Position of the detail in the supplied sequence.
        index: usize,
    },
    /// The observed signals exceed, or at full delivery contradict, exact counters.
    DetailConservation,
}

impl fmt::Display for WindowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWindow => f.write_str("observation window start must precede its end"),
            Self::InvalidCohort => {
                f.write_str("observation cohort requires paired tenant and epoch")
            }
            Self::TooManyDetails => f.write_str("observation window exceeds the detail limit"),
            Self::StatsSchema { boundary, found } => {
                write!(
                    f,
                    "unsupported {boundary:?} observation counter schema {found}"
                )
            }
            Self::SnapshotConservation { boundary } => {
                write!(f, "inconsistent {boundary:?} observation counters")
            }
            Self::CounterRegression => {
                f.write_str("observation counter decreased within the window")
            }
            Self::IntervalConservation => f.write_str("incompatible observation counter deltas"),
            Self::IntervalSampling => {
                f.write_str("full sampling conflicts with skipped observations")
            }
            Self::DetailCountExceedsEnqueued => {
                f.write_str("received more details than were enqueued")
            }
            Self::DetailSchema { index, found } => {
                write!(f, "unsupported detail schema {found} at index {index}")
            }
            Self::DetailTime { index } => {
                write!(f, "detail {index} is outside the observation window")
            }
            Self::DetailCohort { index } => {
                write!(f, "detail {index} is for another cohort or epoch")
            }
            Self::DetailSignals { index } => {
                write!(f, "detail {index} has incompatible stage signals")
            }
            Self::DetailSampling { index } => write!(f, "detail {index} has inconsistent sampling"),
            Self::DetailConservation => {
                f.write_str("observed detail signals disagree with exact counters")
            }
        }
    }
}

impl std::error::Error for WindowError {}

impl WindowAnalysis {
    /// Check the interval and aggregate the available observation evidence.
    pub fn analyze(input: WindowInput<'_>) -> Result<Self, WindowError> {
        if input.start_ms >= input.end_ms {
            return Err(WindowError::InvalidWindow);
        }
        if input.cohort.key_epoch.is_some() != input.cohort.tenant.is_some() {
            return Err(WindowError::InvalidCohort);
        }
        if input.details.len() > MAX_DISCOVERY_WINDOW_DETAILS {
            return Err(WindowError::TooManyDetails);
        }
        validate_snapshot(&input.before, SnapshotBoundary::Before)?;
        validate_snapshot(&input.after, SnapshotBoundary::After)?;

        let exact = StageSignals::delta(&input.before, &input.after)?;
        let mut coverage = window_coverage(&input)?;
        let mut observed = StageSignals::default();
        let mut observed_peak_concurrency = None;
        let mut destinations = HashSet::new();
        let mut denied_destination_details = 0;
        let mut unidentified_denial_details = 0;

        for (index, detail) in input.details.iter().enumerate() {
            let probability = checked_detail(&input, detail, index)?;
            match coverage.sampling_probability {
                Some(expected) if expected != probability => {
                    return Err(WindowError::DetailSampling { index });
                }
                None => coverage.sampling_probability = Some(probability),
                Some(_) => {}
            }
            observed.add(detail);
            if let Some(in_flight) = detail.concurrency_in_flight {
                observed_peak_concurrency = Some(
                    observed_peak_concurrency.map_or(in_flight, |peak: u32| peak.max(in_flight)),
                );
            }
            if detail.stage == TelemetryStage::Authorization
                && (detail.outcome == TelemetryOutcome::Deny
                    || detail.would_action == Some(Action::Deny))
            {
                denied_destination_details += 1;
                if let Some(destination) = detail
                    .destination
                    .filter(|_| detail.route_access == Some(RouteAccess::Protected))
                {
                    destinations.insert(destination);
                } else {
                    unidentified_denial_details += 1;
                }
            }
        }

        if coverage.not_sampled != 0
            && coverage
                .sampling_probability
                .is_some_and(|rate| rate.numerator == rate.denominator)
        {
            return Err(WindowError::IntervalSampling);
        }
        let complete_delivery = coverage.observed == coverage.offered;
        if !observed.is_bounded_by(&exact) || (complete_delivery && observed != exact) {
            return Err(WindowError::DetailConservation);
        }

        let verified_auth_successes = exact.count(
            TelemetryStage::Authentication,
            TelemetryOutcome::Authenticated,
        );
        let verified_failures = exact.count(
            TelemetryStage::Authentication,
            TelemetryOutcome::VerifiedFailure,
        );

        Ok(Self {
            cohort: input.cohort,
            start_ms: input.start_ms,
            end_ms: input.end_ms,
            verified_auth_successes,
            verified_attempts: verified_auth_successes + verified_failures,
            verified_failures,
            new_transactions: exact.transaction(TransactionMatch::New),
            authorization_attempts: exact.stage_total(TelemetryStage::Authorization),
            authorization_denies: exact
                .count(TelemetryStage::Authorization, TelemetryOutcome::Deny),
            authorization_would_denies: exact.would(TelemetryStage::Authorization, Action::Deny),
            observed_peak_concurrency,
            denied_destinations_observed: destinations.len(),
            denied_destination_details,
            unidentified_denial_details,
            coverage,
        })
    }

    /// Whether there is complete full-probability observation coverage.
    ///
    /// Explicit zero-offer intervals have complete empty coverage. This is an
    /// evidence check. Candidate-specific requirements such as a positive
    /// authentication denominator and identified targets are separate.
    pub fn complete_for_detection(&self) -> bool {
        let coverage = &self.coverage;
        coverage.offered == coverage.sampled
            && coverage.offered == coverage.enqueued
            && coverage.offered == coverage.observed
            && coverage.dropped_full == 0
            && coverage.dropped_disconnected == 0
            && (coverage.offered == 0
                || coverage
                    .sampling_probability
                    .is_some_and(|rate| rate.numerator == rate.denominator))
    }
}

fn window_coverage(input: &WindowInput<'_>) -> Result<WindowCoverage, WindowError> {
    let before = input.before;
    let after = input.after;
    let delta = |old: u64, new: u64| new.checked_sub(old).ok_or(WindowError::CounterRegression);
    let offered = delta(before.offered, after.offered)?;
    let sampled = delta(before.sampled, after.sampled)?;
    let not_sampled = delta(before.not_sampled, after.not_sampled)?;
    let enqueued = delta(before.enqueued, after.enqueued)?;
    let dropped_full = delta(before.dropped_full, after.dropped_full)?;
    let dropped_disconnected = delta(before.dropped_disconnected, after.dropped_disconnected)?;
    let observed = input.details.len() as u64;
    let missing_after_enqueue = enqueued
        .checked_sub(observed)
        .ok_or(WindowError::DetailCountExceedsEnqueued)?;
    Ok(WindowCoverage {
        offered,
        sampled,
        not_sampled,
        enqueued,
        observed,
        dropped_full,
        dropped_disconnected,
        missing_after_enqueue,
        sampling_probability: None,
    })
}

fn checked_detail(
    input: &WindowInput<'_>,
    detail: &TelemetryDetail,
    index: usize,
) -> Result<ObservationRatio, WindowError> {
    if detail.schema_version != TELEMETRY_SCHEMA_VERSION {
        return Err(WindowError::DetailSchema {
            index,
            found: detail.schema_version,
        });
    }
    if !(input.start_ms..input.end_ms).contains(&detail.unix_time_ms) {
        return Err(WindowError::DetailTime { index });
    }
    let cohort = input.cohort;
    if detail.listener != cohort.listener
        || detail.tenant != cohort.tenant
        || detail.key_epoch != cohort.key_epoch
        || (cohort.tenant.is_none() && (detail.source.is_some() || detail.destination.is_some()))
    {
        return Err(WindowError::DetailCohort { index });
    }
    if !valid_detail_signals(detail) {
        return Err(WindowError::DetailSignals { index });
    }
    if detail.sampling_numerator == 0 || detail.sampling_numerator > detail.sampling_denominator {
        return Err(WindowError::DetailSampling { index });
    }
    Ok(ObservationRatio {
        numerator: u64::from(detail.sampling_numerator),
        denominator: u64::from(detail.sampling_denominator),
    })
}

fn valid_detail_signals(detail: &TelemetryDetail) -> bool {
    let policy_stage = matches!(
        detail.stage,
        TelemetryStage::Ingress | TelemetryStage::Authorization
    );
    let route_stage = detail.stage == TelemetryStage::Authorization;
    let policy_fields = detail.mode.is_some()
        || detail.reason.is_some()
        || detail.rule_id.is_some()
        || detail.revision.is_some()
        || detail.would_action.is_some();
    let route_fields = detail.route_access.is_some()
        || detail.route_operation.is_some()
        || detail.destination.is_some();
    let correct_mode = if detail.mode == Some(Mode::Observe) {
        detail.outcome == TelemetryOutcome::Continue && detail.would_action.is_some()
    } else {
        detail.would_action.is_none()
    };
    allowed_outcome(detail.stage, detail.outcome)
        && (!policy_fields || (policy_stage && detail.mode.is_some()))
        && (detail.mode.is_some() == detail.reason.is_some())
        && (detail.rule_id.is_none() || (detail.revision.is_some() && detail.mode.is_some()))
        && correct_mode
        && (!route_fields || route_stage)
        && (detail.route_access.is_some() == detail.route_operation.is_some())
        && (detail.destination.is_none() || detail.route_access.is_some())
        && ((detail.stage == TelemetryStage::Transaction) == detail.transaction.is_some())
        && ((detail.stage == TelemetryStage::Concurrency) == detail.concurrency_in_flight.is_some())
        && ((detail.stage != TelemetryStage::Concurrency) == detail.method.is_some())
}

fn allowed_outcome(stage: TelemetryStage, outcome: TelemetryOutcome) -> bool {
    use TelemetryOutcome::*;
    match stage {
        TelemetryStage::Ingress | TelemetryStage::Transaction | TelemetryStage::Authorization => {
            matches!(outcome, Continue | Discard | Deny)
        }
        TelemetryStage::Authentication => matches!(
            outcome,
            Authenticated
                | Anonymous
                | InitialChallenge
                | StaleChallenge
                | VerifiedFailure
                | Rejected
                | RateLimited
                | Unavailable
        ),
        TelemetryStage::Concurrency => matches!(outcome, Acquired | Rejected | Released),
    }
}

fn checked_sum(values: impl IntoIterator<Item = u64>) -> Option<u64> {
    values.into_iter().try_fold(0_u64, u64::checked_add)
}

fn validate_snapshot(
    stats: &TelemetryStats,
    boundary: SnapshotBoundary,
) -> Result<(), WindowError> {
    if stats.schema_version != TELEMETRY_SCHEMA_VERSION {
        return Err(WindowError::StatsSchema {
            boundary,
            found: stats.schema_version,
        });
    }
    let signals = StageSignals::from_stats(stats);
    if checked_sum([stats.sampled, stats.not_sampled]) != Some(stats.offered)
        || checked_sum([
            stats.enqueued,
            stats.dropped_full,
            stats.dropped_disconnected,
        ]) != Some(stats.sampled)
        || checked_sum(signals.actual.iter().flatten().copied()) != Some(stats.offered)
        || !signals.is_consistent()
    {
        return Err(WindowError::SnapshotConservation { boundary });
    }
    Ok(())
}

#[derive(Default, PartialEq, Eq)]
struct StageSignals {
    actual: [[u64; OUTCOMES.len()]; STAGES.len()],
    hypothetical: [[u64; ACTIONS.len()]; STAGES.len()],
    transactions: [u64; MATCHES.len()],
}

impl StageSignals {
    fn from_stats(stats: &TelemetryStats) -> Self {
        Self {
            actual: STAGES.map(|stage| OUTCOMES.map(|outcome| stats.count(stage, outcome))),
            hypothetical: STAGES
                .map(|stage| ACTIONS.map(|action| stats.would_count(stage, action))),
            transactions: MATCHES.map(|classification| stats.transaction_count(classification)),
        }
    }

    fn delta(before: &TelemetryStats, after: &TelemetryStats) -> Result<Self, WindowError> {
        let old = Self::from_stats(before);
        let mut delta = Self::from_stats(after);
        for (old, new) in old.iter().zip(delta.iter_mut()) {
            *new = new.checked_sub(old).ok_or(WindowError::CounterRegression)?;
        }
        if !delta.is_consistent() {
            return Err(WindowError::IntervalConservation);
        }
        Ok(delta)
    }

    fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.actual
            .iter()
            .flatten()
            .chain(self.hypothetical.iter().flatten())
            .chain(&self.transactions)
            .copied()
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = &mut u64> {
        self.actual
            .iter_mut()
            .flatten()
            .chain(self.hypothetical.iter_mut().flatten())
            .chain(&mut self.transactions)
    }

    fn is_consistent(&self) -> bool {
        for stage in STAGES {
            if OUTCOMES
                .into_iter()
                .any(|outcome| !allowed_outcome(stage, outcome) && self.count(stage, outcome) != 0)
            {
                return false;
            }
            let Some(would) = checked_sum(self.hypothetical[stage as usize]) else {
                return false;
            };
            let limit = if matches!(
                stage,
                TelemetryStage::Ingress | TelemetryStage::Authorization
            ) {
                self.count(stage, TelemetryOutcome::Continue)
            } else {
                0
            };
            if would > limit {
                return false;
            }
        }
        checked_sum(self.transactions)
            == checked_sum(self.actual[TelemetryStage::Transaction as usize])
    }

    fn add(&mut self, detail: &TelemetryDetail) {
        self.actual[detail.stage as usize][detail.outcome as usize] += 1;
        if let Some(action) = detail.would_action {
            self.hypothetical[detail.stage as usize][action as usize] += 1;
        }
        if let Some(classification) = detail.transaction {
            self.transactions[classification as usize] += 1;
        }
    }

    fn is_bounded_by(&self, upper: &Self) -> bool {
        self.iter()
            .zip(upper.iter())
            .all(|(value, bound)| value <= bound)
    }

    fn count(&self, stage: TelemetryStage, outcome: TelemetryOutcome) -> u64 {
        self.actual[stage as usize][outcome as usize]
    }

    fn would(&self, stage: TelemetryStage, action: Action) -> u64 {
        self.hypothetical[stage as usize][action as usize]
    }

    fn stage_total(&self, stage: TelemetryStage) -> u64 {
        self.actual[stage as usize].iter().sum()
    }

    fn transaction(&self, classification: TransactionMatch) -> u64 {
        self.transactions[classification as usize]
    }
}
