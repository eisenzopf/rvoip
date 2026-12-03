//! Offline evidence aggregation and candidate detection.
//!
//! Analyze bounded windows from one trusted exporter generation and producer
//! configuration. The collector assigns exactly one cohort to each interval,
//! captures coherent boundary counters, and supplies each dequeued detail
//! once. Preserve that provenance in the deployment's capture manifest.
//! Neither analysis nor candidate evaluation has access to the live policy
//! publisher.

pub mod governance;
pub mod replay;

mod window;

pub use window::{
    ObservationRatio, SnapshotBoundary, WindowAnalysis, WindowCoverage, WindowError, WindowInput,
    MAX_DISCOVERY_WINDOW_DETAILS,
};

use crate::telemetry::{TelemetryCohort, TelemetryPseudonym};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Format version for portable offline predicates and analysis reports.
pub const DISCOVERY_SCHEMA_VERSION: u16 = 1;
/// Maximum cohort/window pairs in one analysis, including missing windows.
pub const MAX_DISCOVERY_WINDOWS: usize = 4_096;
/// Maximum sampled details read by one analysis.
pub const MAX_DISCOVERY_DETAILS: usize = 262_144;

const PARTS_PER_MILLION: u32 = 1_000_000;
type CohortKey = (u16, Option<u64>, Option<TelemetryPseudonym>);

fn cohort_key(cohort: &TelemetryCohort) -> CohortKey {
    (cohort.listener, cohort.key_epoch, cohort.tenant)
}

/// Proposal for recognizing a recurring cohort-level behavior in replay.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CandidatePredicate {
    /// Must equal the supported discovery schema version.
    pub schema_version: u16,
    /// Minimum authoritative successful or failed proof evaluations.
    pub min_verified_attempts: u64,
    /// Required fraction of verified failed proofs, in parts per million.
    pub min_verified_failure_ppm: u32,
    /// Minimum authoritative new transaction observations, across methods.
    pub min_new_transactions: u64,
    /// Minimum distinct provisioned denied or would-deny destinations seen.
    pub min_denied_destinations: usize,
}

impl CandidatePredicate {
    /// Validate a candidate predicate for repeatable offline replay.
    pub fn compile(self) -> Result<CompiledCandidatePredicate, DiscoveryError> {
        if self.schema_version != DISCOVERY_SCHEMA_VERSION {
            return Err(DiscoveryError::UnsupportedPredicateSchema(
                self.schema_version,
            ));
        }
        if self.min_verified_attempts == 0
            || !(1..=PARTS_PER_MILLION).contains(&self.min_verified_failure_ppm)
            || self.min_new_transactions == 0
            || !(1..=MAX_DISCOVERY_WINDOW_DETAILS).contains(&self.min_denied_destinations)
        {
            return Err(DiscoveryError::InvalidThreshold);
        }
        Ok(CompiledCandidatePredicate(self))
    }
}

/// Validated offline predicate. Matches concern a whole observation window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompiledCandidatePredicate(CandidatePredicate);

impl CompiledCandidatePredicate {
    /// Return the portable original predicate for replay or review.
    pub fn predicate(&self) -> CandidatePredicate {
        self.0
    }

    /// Compare complete observations to the configured thresholds.
    pub fn matches(&self, window: &WindowAnalysis) -> bool {
        let p = self.0;
        window.complete_for_detection()
            && window.verified_attempts >= p.min_verified_attempts
            && u128::from(window.verified_failures) * u128::from(PARTS_PER_MILLION)
                >= u128::from(window.verified_attempts) * u128::from(p.min_verified_failure_ppm)
            && window.new_transactions >= p.min_new_transactions
            && window.denied_destinations_observed >= p.min_denied_destinations
    }
}

/// Grid of equal, consecutive observation periods for a set of cohorts.
///
/// A plan covers one comparable exporter capture and a stable cohort epoch.
/// Supply the frozen known-good periods first, followed by discovery periods.
/// The analyzed time range excludes the ending timestamp.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryPlan {
    start_ms: u64,
    width_ms: u64,
    window_count: usize,
    reference_windows: usize,
    cohorts: Vec<TelemetryCohort>,
}

impl DiscoveryPlan {
    /// Create a bounded analysis schedule and normalize cohort ordering.
    pub fn new(
        start_ms: u64,
        width_ms: u64,
        window_count: usize,
        reference_windows: usize,
        cohorts: &[TelemetryCohort],
    ) -> Result<Self, DiscoveryError> {
        if cohorts.is_empty() || width_ms == 0 || reference_windows == 0 {
            return Err(DiscoveryError::InvalidSchedule);
        }
        let Some(discovery_windows) = window_count.checked_sub(reference_windows) else {
            return Err(DiscoveryError::InvalidSchedule);
        };
        if discovery_windows < 2 {
            return Err(DiscoveryError::InvalidSchedule);
        }
        if window_count > MAX_DISCOVERY_WINDOWS / cohorts.len() {
            return Err(DiscoveryError::TooManyWindows);
        }
        width_ms
            .checked_mul(window_count as u64)
            .and_then(|span| start_ms.checked_add(span))
            .ok_or(DiscoveryError::InvalidSchedule)?;
        let mut cohorts = cohorts.to_vec();
        if cohorts
            .iter()
            .any(|cohort| cohort.key_epoch.is_some() != cohort.tenant.is_some())
        {
            return Err(DiscoveryError::InvalidCohort);
        }
        cohorts.sort_unstable_by_key(cohort_key);
        if cohorts.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(DiscoveryError::DuplicateCohort);
        }
        Ok(Self {
            start_ms,
            width_ms,
            window_count,
            reference_windows,
            cohorts,
        })
    }

    /// Apply the predicate to comparable windows and explain qualifying runs.
    ///
    /// Rows absent from the input remain visible. An incomplete discovery
    /// row breaks a match sequence. Any missing or incomplete reference row
    /// makes that cohort ineligible for a candidate. The reference population
    /// must cover authentication, transactions and route authorization.
    pub fn analyze(
        &self,
        windows: &[WindowInput<'_>],
        predicate: &CompiledCandidatePredicate,
        min_consecutive_windows: usize,
    ) -> Result<DiscoveryReport, DiscoveryError> {
        if !(2..=self.window_count - self.reference_windows).contains(&min_consecutive_windows) {
            return Err(DiscoveryError::InvalidRepetition);
        }
        let total_windows = self.window_count * self.cohorts.len();
        if windows.len() > total_windows {
            return Err(DiscoveryError::TooManyWindows);
        }
        let mut rows = Vec::with_capacity(total_windows);
        for &cohort in &self.cohorts {
            for position in 0..self.window_count {
                let start_ms = self.start_ms + self.width_ms * position as u64;
                rows.push(WindowEvidence {
                    cohort,
                    start_ms,
                    end_ms: start_ms + self.width_ms,
                    reference: position < self.reference_windows,
                    analysis: None,
                    matched: false,
                });
            }
        }
        let mut boundaries = vec![None; total_windows];
        let mut detail_budget = MAX_DISCOVERY_DETAILS;
        for input in windows {
            detail_budget = detail_budget
                .checked_sub(input.details.len())
                .ok_or(DiscoveryError::TooManyDetails)?;
            let index = self.window_index(input)?;
            if boundaries[index].replace(input).is_some() {
                return Err(DiscoveryError::DuplicateWindow);
            }
            let row = &mut rows[index];
            let analysis =
                WindowAnalysis::analyze(*input).map_err(|error| DiscoveryError::InvalidWindow {
                    cohort: row.cohort,
                    start_ms: row.start_ms,
                    error,
                })?;
            row.matched = predicate.matches(&analysis);
            row.analysis = Some(analysis);
        }
        for cohort_boundaries in boundaries.chunks_exact(self.window_count) {
            for pair in cohort_boundaries.windows(2) {
                if let [Some(earlier), Some(later)] = pair {
                    if earlier.after != later.before {
                        return Err(DiscoveryError::InconsistentBoundary {
                            cohort: later.cohort,
                            time_ms: later.start_ms,
                        });
                    }
                }
            }
        }
        let mut affected_windows = Vec::new();
        let mut impact = Vec::with_capacity(self.cohorts.len());
        for cohort_rows in rows.chunks_exact(self.window_count) {
            let (reference, discovery) = cohort_rows.split_at(self.reference_windows);
            let summary = CohortImpact::summarize(reference, discovery, min_consecutive_windows);
            if summary.suppression.is_none() {
                affected_windows.extend(
                    matched_runs(discovery)
                        .filter(|run| run.len() >= min_consecutive_windows)
                        .flatten()
                        .cloned(),
                );
            }
            impact.push(summary);
        }
        let candidate = (!affected_windows.is_empty()).then_some(DiscoveryCandidate {
            predicate: predicate.predicate(),
            min_consecutive_windows,
            affected_windows,
            limitations: [
                CandidateLimitation::ProvisionedDestinationsOnly,
                CandidateLimitation::NoTransactionLevelLinkage,
                CandidateLimitation::ObservedConcurrencyOnly,
                CandidateLimitation::RequiresIndependentValidation,
            ],
        });
        Ok(DiscoveryReport {
            schema_version: DISCOVERY_SCHEMA_VERSION,
            evaluated_predicate: predicate.predicate(),
            min_consecutive_windows,
            windows: rows,
            impact,
            candidate,
        })
    }

    fn window_index(&self, input: &WindowInput<'_>) -> Result<usize, DiscoveryError> {
        let cohort = self
            .cohorts
            .binary_search_by_key(&cohort_key(&input.cohort), cohort_key)
            .map_err(|_| DiscoveryError::UnexpectedWindow)?;
        let elapsed = input
            .start_ms
            .checked_sub(self.start_ms)
            .ok_or(DiscoveryError::UnexpectedWindow)?;
        let position = elapsed / self.width_ms;
        if !elapsed.is_multiple_of(self.width_ms)
            || position >= self.window_count as u64
            || input.start_ms.checked_add(self.width_ms) != Some(input.end_ms)
        {
            return Err(DiscoveryError::UnexpectedWindow);
        }
        Ok(cohort * self.window_count + position as usize)
    }
}

/// Evidence for one expected interval and cohort.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct WindowEvidence {
    /// Exporter-local listener and pseudonym scope.
    pub cohort: TelemetryCohort,
    /// Inclusive timestamp of the expected interval.
    pub start_ms: u64,
    /// Exclusive timestamp of the expected interval.
    pub end_ms: u64,
    /// Whether the interval was selected as known-good comparison data.
    pub reference: bool,
    /// Counts and quality information, or None if the collector had no window.
    pub analysis: Option<WindowAnalysis>,
    /// Whether this complete window meets the compiled thresholds.
    pub matched: bool,
}

impl WindowEvidence {
    fn complete(&self) -> bool {
        self.analysis
            .as_ref()
            .is_some_and(WindowAnalysis::complete_for_detection)
    }
}

/// Reason a cohort did not contribute evidence to a proposed candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CandidateSuppression {
    /// At least one planned reference period was missing or incomplete.
    IncompleteReference,
    /// Reference data did not exercise all three candidate signal boundaries.
    InsufficientReferenceTraffic,
    /// A complete reference interval met the proposed thresholds.
    ReferenceMatch,
    /// Too few adjacent, completely observed windows satisfied the predicate.
    InsufficientRepetition,
}

/// Coverage and comparison outcome for a single expected cohort.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct CohortImpact {
    /// Scope used for all observations below.
    pub cohort: TelemetryCohort,
    /// Complete reference windows.
    pub complete_reference_windows: usize,
    /// Reference windows that would satisfy the hypothetical predicate.
    pub matching_reference_windows: usize,
    /// Complete discovery windows.
    pub complete_discovery_windows: usize,
    /// Discovery windows individually satisfying the predicate.
    pub matching_discovery_windows: usize,
    /// Longest sequence of adjacent matching discovery windows.
    pub longest_matching_run: usize,
    /// Why this cohort did not qualify, if applicable.
    pub suppression: Option<CandidateSuppression>,
}

impl CohortImpact {
    fn summarize(
        reference: &[WindowEvidence],
        discovery: &[WindowEvidence],
        min_consecutive_windows: usize,
    ) -> Self {
        let complete_reference_windows = reference.iter().filter(|row| row.complete()).count();
        let matching_reference_windows = reference.iter().filter(|row| row.matched).count();
        let longest_matching_run = matched_runs(discovery)
            .map(|run| run.len())
            .max()
            .unwrap_or(0);
        let (auth, transactions, routes) = reference
            .iter()
            .filter_map(|row| row.analysis.as_ref())
            .fold((false, false, false), |(auth, tx, routes), row| {
                (
                    auth || row.verified_attempts > 0,
                    tx || row.new_transactions > 0,
                    routes || row.authorization_attempts > 0,
                )
            });
        let suppression = if complete_reference_windows != reference.len() {
            Some(CandidateSuppression::IncompleteReference)
        } else if matching_reference_windows > 0 {
            Some(CandidateSuppression::ReferenceMatch)
        } else if !(auth && transactions && routes) {
            Some(CandidateSuppression::InsufficientReferenceTraffic)
        } else if longest_matching_run < min_consecutive_windows {
            Some(CandidateSuppression::InsufficientRepetition)
        } else {
            None
        };
        Self {
            cohort: reference[0].cohort,
            complete_reference_windows,
            matching_reference_windows,
            complete_discovery_windows: discovery.iter().filter(|row| row.complete()).count(),
            matching_discovery_windows: discovery.iter().filter(|row| row.matched).count(),
            longest_matching_run,
            suppression,
        }
    }
}

fn matched_runs(windows: &[WindowEvidence]) -> impl Iterator<Item = &[WindowEvidence]> {
    windows.split(|row| !row.matched)
}

/// Limitations built into a version-one proposal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CandidateLimitation {
    /// Destination diversity covers exportable provisioned identities only.
    ProvisionedDestinationsOnly,
    /// Co-occurring cohort signals do not identify a common call or actor.
    NoTransactionLevelLinkage,
    /// Concurrency counts come from application-reported observations.
    ObservedConcurrencyOnly,
    /// A matched sequence needs independent comparison before adoption.
    RequiresIndependentValidation,
}

/// Repeatable candidate with the observations and coverage that motivated it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct DiscoveryCandidate {
    /// Validated, portable predicate for offline replay.
    pub predicate: CandidatePredicate,
    /// Required length of a complete, consecutive matching sequence.
    pub min_consecutive_windows: usize,
    /// All supported matching sequences, with exact per-window denominators.
    pub affected_windows: Vec<WindowEvidence>,
    /// Limits on the evidence and its interpretation.
    pub limitations: [CandidateLimitation; 4],
}

/// Repeatable result in cohort and ascending time order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct DiscoveryReport {
    /// Format version for the serialized report.
    pub schema_version: u16,
    /// Predicate applied to all evidence, even when no candidate qualified.
    pub evaluated_predicate: CandidatePredicate,
    /// Number of consecutive matches required during discovery.
    pub min_consecutive_windows: usize,
    /// Evidence from the entire schedule, including incomplete intervals.
    pub windows: Vec<WindowEvidence>,
    /// Per-cohort comparison outcomes and eligibility.
    pub impact: Vec<CohortImpact>,
    /// Proposal for independent validation if evidence qualified.
    pub candidate: Option<DiscoveryCandidate>,
}

/// Validation failure in a discovery plan, predicate or capture.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DiscoveryError {
    /// Predicate uses an unknown schema.
    UnsupportedPredicateSchema(u16),
    /// At least one threshold is out of range.
    InvalidThreshold,
    /// Plan has invalid time bounds or lacks reference and discovery periods.
    InvalidSchedule,
    /// Cohort list or capture would exceed the analysis window limit.
    TooManyWindows,
    /// A tenant pseudonym and key epoch must be present together.
    InvalidCohort,
    /// The schedule declared a cohort more than once.
    DuplicateCohort,
    /// Repetition must span at least two scheduled discovery periods.
    InvalidRepetition,
    /// Capture would exceed the analysis detail limit.
    TooManyDetails,
    /// Input cohort or times do not belong to the schedule.
    UnexpectedWindow,
    /// The capture supplied the same scheduled window more than once.
    DuplicateWindow,
    /// Adjacent observations disagree on their shared boundary counters.
    InconsistentBoundary {
        /// Cohort at the shared boundary.
        cohort: TelemetryCohort,
        /// Timestamp where the counters disagree.
        time_ms: u64,
    },
    /// One supplied window failed validation.
    InvalidWindow {
        /// Cohort that supplied invalid evidence.
        cohort: TelemetryCohort,
        /// Start of the invalid interval.
        start_ms: u64,
        /// Underlying validation failure.
        error: WindowError,
    },
}

impl fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnsupportedPredicateSchema(_) => "unsupported offline predicate schema",
            Self::InvalidThreshold => "offline predicate threshold out of range",
            Self::InvalidSchedule => "invalid observation schedule",
            Self::TooManyWindows => "offline window limit exceeded",
            Self::InvalidCohort => "invalid observation cohort",
            Self::DuplicateCohort => "duplicate observation cohort",
            Self::InvalidRepetition => "invalid number of consecutive discovery windows",
            Self::TooManyDetails => "offline observation detail limit exceeded",
            Self::UnexpectedWindow => "observation window outside its schedule",
            Self::DuplicateWindow => "duplicate observation window",
            Self::InconsistentBoundary { .. } => "inconsistent adjacent observation snapshots",
            Self::InvalidWindow { error, .. } => return fmt::Display::fmt(error, f),
        })
    }
}

impl std::error::Error for DiscoveryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidWindow { error, .. } => Some(error),
            _ => None,
        }
    }
}
