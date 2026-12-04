//! Independent, offline holdout replay of an inferred observation predicate.
//!
//! Capture boundaries, baseline configuration and labels come from trusted
//! caller-controlled records. Receipts hash the supplied redacted evidence
//! without authenticating the collector, its labels or its configuration.
//! The evaluator has no handle to SIP admission or live policy publication.

use super::{
    cohort_key, matched_runs, CandidatePredicate, CohortImpact, CompiledCandidatePredicate,
    DiscoveryCandidate, DiscoveryReport, WindowAnalysis, WindowError, WindowEvidence, WindowInput,
    DISCOVERY_SCHEMA_VERSION, MAX_DISCOVERY_DETAILS, MAX_DISCOVERY_WINDOWS,
};
use crate::telemetry::{TelemetryCohort, TelemetryStage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;

/// Format version for offline replay receipts and their SHA-256 digests.
pub const REPLAY_SCHEMA_VERSION: u16 = 1;

/// Independent label for one scheduled cohort interval.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HoldoutLabel {
    /// All new transactions in this period count as legitimate for evaluation.
    KnownGood,
    /// The independent label source confirmed abuse in the period.
    ConfirmedAbuse,
    /// The source provided no independent classification for the period.
    Unlabeled,
}

/// Capture and independent label for the same cohort and time range.
#[derive(Clone, Copy, Debug)]
pub struct LabeledHoldoutWindow<'a> {
    /// Redacted observation window from the holdout capture.
    pub input: WindowInput<'a>,
    /// Classification supplied separately from candidate evaluation.
    pub label: HoldoutLabel,
}

/// Fixed replay parameters and externally pinned evidence identities.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ReplayContext {
    /// Revision of the baseline authorization policy in the holdout capture.
    pub baseline_revision: u64,
    /// SHA-256 of the caller's exact baseline pack and decision configuration.
    pub baseline_policy_sha256: [u8; 32],
    /// SHA-256 of the caller's independent label dataset or signed manifest.
    pub label_dataset_sha256: [u8; 32],
    /// Fixed replay time in Unix milliseconds, at or after the holdout end.
    pub replay_as_of_ms: u64,
    /// Inclusive start for the disjoint holdout schedule, in Unix milliseconds.
    pub holdout_start_ms: u64,
    /// Consecutive equal-width holdout periods expected for each affected cohort.
    pub holdout_window_count: usize,
}

/// Evidence and hypothetical difference for one planned holdout row.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ReplayWindow {
    /// Exact listener, tenant pseudonym and epoch of this interval.
    pub cohort: TelemetryCohort,
    /// Inclusive start in Unix milliseconds.
    pub start_ms: u64,
    /// Exclusive end in Unix milliseconds.
    pub end_ms: u64,
    /// Independent classification, or Unlabeled when the capture is absent.
    pub label: HoldoutLabel,
    /// Observed baseline counts and evidence coverage, if supplied.
    pub analysis: Option<WindowAnalysis>,
    /// Number of supplied authorization details carrying the pinned revision.
    pub baseline_authorization_decisions: u64,
    /// Whether the candidate would add a window-level signal to the baseline.
    /// None means coverage was insufficient to evaluate the difference.
    pub candidate_would_match: Option<bool>,
}

/// Evaluation of the exact approved population within one replay cohort.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct CohortReplayImpact {
    /// Exact cohort covered by the counts.
    pub cohort: TelemetryCohort,
    /// Each planned window was present, independently labeled and fully observed
    /// with all its authorization decisions stamped with the pinned revision.
    pub complete: bool,
    /// Planned windows with no usable classification or evaluation.
    pub incomplete_windows: usize,
    /// Holdout rows independently labeled KnownGood.
    pub known_good_windows: usize,
    /// Known-good windows where the candidate would add a signal.
    pub would_match_known_good_windows: usize,
    /// Exact observed new transactions in supplied known-good windows.
    pub known_good_new_transactions: u64,
    /// Conservative impact bound, counting every new transaction within each
    /// known-good matching window. The predicate makes a window-level decision.
    pub would_match_known_good_new_transactions: u64,
    /// Holdout rows independently labeled ConfirmedAbuse.
    pub confirmed_abuse_windows: usize,
    /// Confirmed-abuse windows where the candidate would add a signal.
    pub confirmed_abuse_matches: usize,
}

impl CohortReplayImpact {
    fn summarize(windows: &[ReplayWindow]) -> Result<Self, ReplayError> {
        let mut impact = Self {
            cohort: windows[0].cohort,
            complete: false,
            incomplete_windows: 0,
            known_good_windows: 0,
            would_match_known_good_windows: 0,
            known_good_new_transactions: 0,
            would_match_known_good_new_transactions: 0,
            confirmed_abuse_windows: 0,
            confirmed_abuse_matches: 0,
        };
        for row in windows {
            if row.label == HoldoutLabel::Unlabeled || row.candidate_would_match.is_none() {
                impact.incomplete_windows += 1;
            }
            match row.label {
                HoldoutLabel::KnownGood => {
                    let new_transactions = row
                        .analysis
                        .as_ref()
                        .map_or(0, |analysis| analysis.new_transactions);
                    impact.known_good_windows += 1;
                    impact.known_good_new_transactions = impact
                        .known_good_new_transactions
                        .checked_add(new_transactions)
                        .ok_or(ReplayError::CounterOverflow)?;
                    if row.candidate_would_match == Some(true) {
                        impact.would_match_known_good_windows += 1;
                        impact.would_match_known_good_new_transactions += new_transactions;
                    }
                }
                HoldoutLabel::ConfirmedAbuse => {
                    impact.confirmed_abuse_windows += 1;
                    impact.confirmed_abuse_matches +=
                        usize::from(row.candidate_would_match == Some(true));
                }
                HoldoutLabel::Unlabeled => {}
            }
        }
        impact.complete = impact.incomplete_windows == 0;
        Ok(impact)
    }
}

/// Deterministic receipt for an independently labeled holdout run.
///
/// Deserialization reads stored evidence. Run [`validate_candidate`] with
/// the original inputs to construct an authoritative [`ValidatedCandidate`].
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ReplayReport {
    /// Version of this receipt and its digest encoding.
    pub schema_version: u16,
    /// Pins and logical clock applied to the replay.
    pub context: ReplayContext,
    /// Inclusive start of the complete training schedule.
    pub training_start_ms: u64,
    /// Exclusive end of the complete training schedule.
    pub training_end_ms: u64,
    /// Common duration in milliseconds of training and holdout windows.
    pub window_width_ms: u64,
    /// Exclusive end of the disjoint holdout schedule.
    pub holdout_end_ms: u64,
    /// Exact versioned predicate evaluated in holdout.
    pub predicate: CandidatePredicate,
    /// Digest of the discovery report, including its training observations.
    pub training_sha256: [u8; 32],
    /// Digest of the redacted labeled holdout capture, including missing rows.
    pub holdout_sha256: [u8; 32],
    /// Outcomes in canonical cohort and ascending time order.
    pub windows: Vec<ReplayWindow>,
    /// Exact independently labeled denominators and impact by affected cohort.
    pub cohorts: Vec<CohortReplayImpact>,
}

/// Sealed validation result, with no live publisher or approval capability.
///
/// Use the receipt for storage and the typed result for offline governance.
/// Serialized receipts have no constructor for authoritative in-memory results.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ValidatedCandidate {
    report: ReplayReport,
    digest: [u8; 32],
    #[serde(skip)]
    compiled: CompiledCandidatePredicate,
}

impl ValidatedCandidate {
    /// View the immutable replay receipt.
    pub fn report(&self) -> &ReplayReport {
        &self.report
    }

    /// SHA-256 of the versioned canonical replay receipt.
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    pub(super) fn compiled_predicate(&self) -> CompiledCandidatePredicate {
        self.compiled
    }
}

/// Validate a discovered candidate against a separate, later holdout grid.
///
/// Windows must preserve the training cohort and epoch, width and compatible
/// instrumentation. Caller attests that training and holdout captures and
/// independent labels are authentic. Reordering the same input windows or
/// detail values does not change the receipt. Equal detail values are hashed
/// with their original multiplicity.
///
/// The measured difference is the candidate's hypothetical extra signal on a
/// whole observation window. Existing baseline SIP outcomes remain evidence.
/// Missing, under-sampled, unlabeled or revision-unverified windows are visible
/// and make their cohort ineligible for confident promotion.
pub fn validate_candidate(
    training: &DiscoveryReport,
    holdout: &[LabeledHoldoutWindow<'_>],
    context: ReplayContext,
) -> Result<ValidatedCandidate, ReplayError> {
    if training.schema_version != DISCOVERY_SCHEMA_VERSION {
        return Err(ReplayError::UnsupportedTrainingSchema(
            training.schema_version,
        ));
    }
    let candidate = training
        .candidate
        .as_ref()
        .ok_or(ReplayError::NoCandidate)?;
    let compiled = candidate
        .predicate
        .compile()
        .map_err(|_| ReplayError::InvalidTraining)?;
    let shape = TrainingShape::validate(training, candidate, &compiled)?;
    let (end_ms, inputs) = shape.holdout_grid(holdout, context)?;
    let mut holdout_hash = Sha256::new();
    holdout_hash.update(b"rvoip-sip-policy/holdout/v1\0");
    let mut windows = Vec::with_capacity(inputs.len());
    let mut cohorts = Vec::with_capacity(shape.affected_cohorts.len());
    for (&cohort, cohort_inputs) in shape
        .affected_cohorts
        .iter()
        .zip(inputs.chunks_exact(context.holdout_window_count))
    {
        let cohort_offset = windows.len();
        for (position, input) in cohort_inputs.iter().enumerate() {
            let start_ms = context.holdout_start_ms + shape.width_ms * position as u64;
            let end_ms = start_ms + shape.width_ms;
            let row = evaluate_row(cohort, start_ms, end_ms, *input, context, &compiled)?;
            hash_capture_row(&mut holdout_hash, &row, *input)?;
            windows.push(row);
        }
        cohorts.push(CohortReplayImpact::summarize(&windows[cohort_offset..])?);
    }
    let report = ReplayReport {
        schema_version: REPLAY_SCHEMA_VERSION,
        context,
        training_start_ms: shape.start_ms,
        training_end_ms: shape.end_ms,
        window_width_ms: shape.width_ms,
        holdout_end_ms: end_ms,
        predicate: candidate.predicate,
        training_sha256: hash_value(b"rvoip-sip-policy/training/v1\0", training)?,
        holdout_sha256: holdout_hash.finalize().into(),
        windows,
        cohorts,
    };
    let digest = hash_value(b"rvoip-sip-policy/replay/v1\0", &report)?;
    Ok(ValidatedCandidate {
        report,
        digest,
        compiled,
    })
}

struct TrainingShape {
    start_ms: u64,
    end_ms: u64,
    width_ms: u64,
    affected_cohorts: Vec<TelemetryCohort>,
}

impl TrainingShape {
    fn validate(
        training: &DiscoveryReport,
        candidate: &DiscoveryCandidate,
        compiled: &CompiledCandidatePredicate,
    ) -> Result<Self, ReplayError> {
        let invalid = ReplayError::InvalidTraining;
        if training.windows.len() > MAX_DISCOVERY_WINDOWS
            || training.impact.len() > training.windows.len()
            || candidate.affected_windows.len() > training.windows.len()
            || candidate.predicate != training.evaluated_predicate
            || candidate.min_consecutive_windows != training.min_consecutive_windows
        {
            return Err(invalid);
        }
        let groups = training.windows.chunk_by(|a, b| a.cohort == b.cohort);
        let first_group = groups.clone().next().ok_or(ReplayError::InvalidTraining)?;
        let first = &first_group[0];
        let width_ms = first
            .end_ms
            .checked_sub(first.start_ms)
            .filter(|width| *width > 0)
            .ok_or(ReplayError::InvalidTraining)?;
        let count = first_group.len();
        let end_ms = width_ms
            .checked_mul(count as u64)
            .and_then(|span| first.start_ms.checked_add(span))
            .ok_or(ReplayError::InvalidTraining)?;
        let reference_count = first_group.iter().take_while(|row| row.reference).count();
        if reference_count == 0
            || !(2..=count - reference_count).contains(&training.min_consecutive_windows)
        {
            return Err(invalid);
        }
        let mut shape = Self {
            start_ms: first.start_ms,
            end_ms,
            width_ms,
            affected_cohorts: Vec::new(),
        };
        let mut previous_cohort = None;
        let mut expected_affected = Vec::new();
        let mut summaries = training.impact.iter();
        for rows in groups {
            let key = cohort_key(&rows[0].cohort);
            if previous_cohort.is_some_and(|previous| previous >= key)
                || key.1.is_some() != key.2.is_some()
                || rows.len() != count
                || !rows.iter().enumerate().all(|(position, row)| {
                    shape.valid_training_row(row, position, reference_count, compiled)
                })
            {
                return Err(invalid);
            }
            previous_cohort = Some(key);
            let (reference, discovery) = rows.split_at(reference_count);
            let summary =
                CohortImpact::summarize(reference, discovery, training.min_consecutive_windows);
            if summaries.next() != Some(&summary) {
                return Err(invalid);
            }
            if summary.suppression.is_none() {
                shape.affected_cohorts.push(summary.cohort);
                expected_affected.extend(
                    matched_runs(discovery)
                        .filter(|run| run.len() >= training.min_consecutive_windows)
                        .flatten(),
                );
            }
        }
        if summaries.next().is_some()
            || shape.affected_cohorts.is_empty()
            || !expected_affected
                .into_iter()
                .eq(&candidate.affected_windows)
        {
            return Err(invalid);
        }
        Ok(shape)
    }

    fn valid_training_row(
        &self,
        row: &WindowEvidence,
        position: usize,
        reference_count: usize,
        compiled: &CompiledCandidatePredicate,
    ) -> bool {
        let start_ms = self.start_ms + self.width_ms * position as u64;
        row.start_ms == start_ms
            && row.end_ms == start_ms + self.width_ms
            && row.reference == (position < reference_count)
            && row.analysis.as_ref().is_none_or(|window| {
                window.start_ms == row.start_ms
                    && window.end_ms == row.end_ms
                    && window.cohort == row.cohort
            })
            && row.matched
                == row
                    .analysis
                    .as_ref()
                    .is_some_and(|window| compiled.matches(window))
    }

    fn holdout_grid<'a>(
        &self,
        holdout: &[LabeledHoldoutWindow<'a>],
        context: ReplayContext,
    ) -> Result<(u64, Vec<Option<LabeledHoldoutWindow<'a>>>), ReplayError> {
        if context.holdout_window_count == 0
            || context.baseline_policy_sha256 == [0; 32]
            || context.label_dataset_sha256 == [0; 32]
        {
            return Err(ReplayError::InvalidContext);
        }
        if context.holdout_start_ms < self.end_ms {
            return Err(ReplayError::HoldoutOverlap);
        }
        let count = context.holdout_window_count;
        if count > MAX_DISCOVERY_WINDOWS / self.affected_cohorts.len() {
            return Err(ReplayError::TooManyWindows);
        }
        let total = count * self.affected_cohorts.len();
        if holdout.len() > total {
            return Err(ReplayError::TooManyWindows);
        }
        let end_ms = self
            .width_ms
            .checked_mul(count as u64)
            .and_then(|span| context.holdout_start_ms.checked_add(span))
            .ok_or(ReplayError::InvalidContext)?;
        if end_ms > context.replay_as_of_ms {
            return Err(ReplayError::HoldoutAfterReplay);
        }
        let mut inputs = vec![None; total];
        let mut detail_budget = MAX_DISCOVERY_DETAILS;
        for &entry in holdout {
            let input = entry.input;
            detail_budget = detail_budget
                .checked_sub(input.details.len())
                .ok_or(ReplayError::TooManyDetails)?;
            let cohort = self
                .affected_cohorts
                .binary_search_by_key(&cohort_key(&input.cohort), cohort_key)
                .map_err(|_| ReplayError::UnexpectedWindow)?;
            let elapsed = input
                .start_ms
                .checked_sub(context.holdout_start_ms)
                .ok_or(ReplayError::UnexpectedWindow)?;
            let position = elapsed / self.width_ms;
            if !elapsed.is_multiple_of(self.width_ms)
                || position >= count as u64
                || input.start_ms.checked_add(self.width_ms) != Some(input.end_ms)
            {
                return Err(ReplayError::UnexpectedWindow);
            }
            if inputs[cohort * count + position as usize]
                .replace(entry)
                .is_some()
            {
                return Err(ReplayError::DuplicateWindow);
            }
        }
        for cohort_inputs in inputs.chunks_exact(count) {
            for pair in cohort_inputs.windows(2) {
                if let [Some(earlier), Some(later)] = pair {
                    if earlier.input.after != later.input.before {
                        return Err(ReplayError::InconsistentBoundary {
                            cohort: later.input.cohort,
                            time_ms: later.input.start_ms,
                        });
                    }
                }
            }
        }
        Ok((end_ms, inputs))
    }
}

pub(super) fn authorization_revision_coverage(
    input: &WindowInput<'_>,
    revision: u64,
) -> Option<u64> {
    input
        .details
        .iter()
        .filter(|detail| detail.stage == TelemetryStage::Authorization)
        .filter_map(|detail| detail.revision)
        .try_fold(0, |count, reported| {
            (reported == revision).then_some(count + 1)
        })
}

fn evaluate_row(
    cohort: TelemetryCohort,
    start_ms: u64,
    end_ms: u64,
    entry: Option<LabeledHoldoutWindow<'_>>,
    context: ReplayContext,
    compiled: &CompiledCandidatePredicate,
) -> Result<ReplayWindow, ReplayError> {
    let mut row = ReplayWindow {
        cohort,
        start_ms,
        end_ms,
        label: HoldoutLabel::Unlabeled,
        analysis: None,
        baseline_authorization_decisions: 0,
        candidate_would_match: None,
    };
    if let Some(entry) = entry {
        let analysis =
            WindowAnalysis::analyze(entry.input).map_err(|error| ReplayError::InvalidWindow {
                cohort,
                start_ms,
                error,
            })?;
        let pinned = authorization_revision_coverage(&entry.input, context.baseline_revision)
            .ok_or(ReplayError::BaselineRevisionMismatch { cohort, start_ms })?;
        row.label = entry.label;
        row.baseline_authorization_decisions = pinned;
        if analysis.complete_for_detection() && pinned == analysis.authorization_attempts {
            row.candidate_would_match = Some(compiled.matches(&analysis));
        }
        row.analysis = Some(analysis);
    }
    Ok(row)
}

fn hash_capture_row(
    hash: &mut Sha256,
    row: &ReplayWindow,
    entry: Option<LabeledHoldoutWindow<'_>>,
) -> Result<(), ReplayError> {
    let capture = entry
        .map(|entry| {
            let mut details = entry
                .input
                .details
                .iter()
                .map(|detail| hash_value(b"rvoip-sip-policy/detail/v1\0", detail))
                .collect::<Result<Vec<_>, _>>()?;
            details.sort_unstable();
            Ok((entry.input.before, entry.input.after, details))
        })
        .transpose()?;
    hash.update(hash_value(
        b"rvoip-sip-policy/holdout-row/v1\0",
        &(row.cohort, row.start_ms, row.end_ms, row.label, capture),
    )?);
    Ok(())
}

fn hash_value(domain: &[u8], value: &impl Serialize) -> Result<[u8; 32], ReplayError> {
    let mut hash = Sha256::new();
    hash.update(domain);
    hash.update(serde_json::to_vec(value).map_err(|_| ReplayError::DigestEncoding)?);
    Ok(hash.finalize().into())
}

/// Invalid replay inputs or bounds. Incomplete valid evidence stays in the report.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReplayError {
    /// Discovery report used an unsupported schema version.
    UnsupportedTrainingSchema(u16),
    /// Discovery report contains no candidate to evaluate.
    NoCandidate,
    /// Training evidence and the reported candidate disagree.
    InvalidTraining,
    /// Missing pins, absent holdout schedule or unrepresentable time range.
    InvalidContext,
    /// The holdout starts before the end of the whole training schedule.
    HoldoutOverlap,
    /// The holdout ends after the fixed replay time.
    HoldoutAfterReplay,
    /// The capture exceeds the bounded number of windows.
    TooManyWindows,
    /// The capture exceeds the bounded number of observations.
    TooManyDetails,
    /// A capture row is outside the exact scheduled grid or cohort set.
    UnexpectedWindow,
    /// More than one row was supplied for a cohort and interval.
    DuplicateWindow,
    /// Cumulative snapshots for adjacent windows do not share a boundary.
    InconsistentBoundary {
        /// Cohort at the contested boundary.
        cohort: TelemetryCohort,
        /// Shared boundary in Unix milliseconds.
        time_ms: u64,
    },
    /// One window contains invalid observation evidence.
    InvalidWindow {
        /// Cohort containing invalid evidence.
        cohort: TelemetryCohort,
        /// Inclusive window start in Unix milliseconds.
        start_ms: u64,
        /// Underlying validation failure.
        error: WindowError,
    },
    /// An observed authorization decision used a different policy revision.
    BaselineRevisionMismatch {
        /// Cohort with a contradictory decision.
        cohort: TelemetryCohort,
        /// Start of the affected window in Unix milliseconds.
        start_ms: u64,
    },
    /// Labeled counts exceed the representable total.
    CounterOverflow,
    /// The versioned typed evidence could not be encoded for hashing.
    DigestEncoding,
}

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnsupportedTrainingSchema(_) => "unsupported discovery report schema",
            Self::NoCandidate => "discovery produced no candidate",
            Self::InvalidTraining => "discovery evidence is inconsistent",
            Self::InvalidContext => "invalid replay pins or scheduled time range",
            Self::HoldoutOverlap => "holdout overlaps the training schedule",
            Self::HoldoutAfterReplay => "holdout ends after the fixed replay time",
            Self::TooManyWindows => "offline replay window limit exceeded",
            Self::TooManyDetails => "offline replay detail limit exceeded",
            Self::UnexpectedWindow => "offline replay window outside its schedule",
            Self::DuplicateWindow => "duplicate offline replay window",
            Self::InconsistentBoundary { .. } => "inconsistent adjacent replay snapshots",
            Self::InvalidWindow { error, .. } => return fmt::Display::fmt(error, f),
            Self::BaselineRevisionMismatch { .. } => {
                "holdout authorization revision differs from the replay pin"
            }
            Self::CounterOverflow => "holdout impact exceeds the counter range",
            Self::DigestEncoding => "could not encode the offline replay evidence",
        })
    }
}

impl std::error::Error for ReplayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidWindow { error, .. } => Some(error),
            _ => None,
        }
    }
}
