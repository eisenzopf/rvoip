//! Application-owned approval, expiry and rollback for aggregate candidate signals.
//!
//! The application authenticates control-plane operators and supplies the
//! active baseline identity and trusted clock. It can persist evidence
//! receipts independently of the in-process rollout authority.

use super::replay::{authorization_revision_coverage, ReplayReport, ValidatedCandidate};
use super::{
    cohort_key, CohortKey, CompiledCandidatePredicate, WindowAnalysis, WindowError, WindowInput,
};
use crate::telemetry::TelemetryCohort;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Version of the serialized candidate rollout audit.
pub const ROLLOUT_SCHEMA_VERSION: u16 = 1;

const PPM: u32 = 1_000_000;
const MAX_AUDIT_LABEL_BYTES: usize = 256;

/// Exact identity of the authorization baseline selected by the service.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct BaselinePin {
    /// Baseline authorization policy revision.
    pub revision: u64,
    /// Digest of the policy pack and its decision-affecting configuration.
    pub policy_sha256: [u8; 32],
}

/// Upper bounds on candidate impact for one explicitly enrolled cohort.
///
/// Both rates use independent known-good holdout populations. The new
/// transaction bound conservatively counts every New in a matching window.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct CohortImpactBudget {
    /// Listener, tenant and key epoch approved for this rollout.
    pub cohort: TelemetryCohort,
    /// Maximum fraction of matching known-good windows in parts per million.
    pub max_known_good_window_match_ppm: u32,
    /// Maximum fraction of exposed known-good new transactions in parts per million.
    pub max_known_good_transaction_match_ppm: u32,
}

/// Explicit release decision supplied by an application-authorized operator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRequest {
    /// Digest of the immutable holdout receipt reviewed by the operator.
    pub replay_sha256: [u8; 32],
    /// Operator identity assigned by the application's control plane.
    pub owner: String,
    /// Approval record identifier assigned by the control plane.
    pub approval_id: String,
    /// Exclusive activation expiry in Unix milliseconds.
    pub expires_at_ms: u64,
    /// Exact subset of candidate cohorts approved for activation.
    pub enrollment: Vec<CohortImpactBudget>,
}

/// Auditable details of a promotion that met the holdout impact gates.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ApprovalReceipt {
    /// Receipt for the immutable validation replay.
    pub replay_sha256: [u8; 32],
    /// Named approval owner.
    pub owner: String,
    /// Operator's recorded approval identifier.
    pub approval_id: String,
    /// Trusted time at which the approval was applied.
    pub approved_at_ms: u64,
    /// Exclusive activation expiry.
    pub expires_at_ms: u64,
    /// Exact baseline identity to which the experiment is bound.
    pub baseline: BaselinePin,
    /// Approved baseline to which the application falls back.
    pub rollback_target: BaselinePin,
    /// Limits and scopes approved for this experiment.
    pub enrollment: Vec<CohortImpactBudget>,
}

/// Audit record of a deliberate operator rollback.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RollbackReceipt {
    /// Control-plane operator that applied the rollback.
    pub owner: String,
    /// Trusted time at which the approved signal was removed.
    pub at_ms: u64,
    /// Baseline restored by removing the candidate signal.
    pub target: BaselinePin,
}

/// Current state of an application-owned candidate rollout.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RolloutState {
    /// Validation is available for preview.
    Shadow,
    /// Explicit approval is in force for specific cohorts.
    Active,
    /// The approval's exclusive expiry has passed.
    Expired,
    /// An operator has revoked the approval.
    RolledBack,
}

/// Effect of evaluating a complete evidence window during a rollout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CandidateSignal {
    /// Keep baseline behavior.
    Baseline,
    /// The candidate would emit a signal while in shadow.
    ShadowMatch,
    /// An enrolled window matches within the approved scope and time.
    ApprovedMatch {
        /// The application must expire this signal at this time.
        expires_at_ms: u64,
    },
}

/// Latest qualifying shadow observation of a candidate cohort.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct ShadowObservation {
    /// Scope of the window used for shadow evaluation.
    pub cohort: TelemetryCohort,
    /// Inclusive start of the completed observation.
    pub start_ms: u64,
    /// Exclusive end of the completed observation.
    pub end_ms: u64,
    /// Whether the candidate would have emitted a signal.
    pub would_match: bool,
}

/// Serializable evidence for application-owned storage.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RolloutAudit {
    /// Version of the audit receipt.
    pub schema_version: u16,
    /// Complete pinned replay with independent labels and impact.
    pub replay: ReplayReport,
    /// SHA-256 identifier of the replay report.
    pub replay_sha256: [u8; 32],
    /// Resulting rollout state at the time of this receipt.
    pub state: RolloutState,
    /// Last observed logical time in milliseconds.
    pub observed_at_ms: u64,
    /// Qualifying observations collected during shadow.
    pub shadow: Vec<ShadowObservation>,
    /// Approval evidence if this rollout was approved.
    pub approval: Option<ApprovalReceipt>,
    /// Rollback evidence if an operator rolled this rollout back.
    pub rollback: Option<RollbackReceipt>,
}

/// One bounded rollout protected by independent replay and explicit approval.
pub struct CandidateRollout {
    validated: ValidatedCandidate,
    predicate: CompiledCandidatePredicate,
    baseline: BaselinePin,
    state: RolloutState,
    time_ms: u64,
    shadow: BTreeMap<CohortKey, ShadowObservation>,
    approval: Option<ApprovalReceipt>,
    rollback: Option<RollbackReceipt>,
}

impl CandidateRollout {
    /// Start a shadow rollout from an immutable validated replay.
    pub fn new(validated: ValidatedCandidate) -> Self {
        let replay = validated.report();
        let baseline = BaselinePin {
            revision: replay.context.baseline_revision,
            policy_sha256: replay.context.baseline_policy_sha256,
        };
        Self {
            predicate: validated.compiled_predicate(),
            time_ms: replay.context.replay_as_of_ms,
            validated,
            baseline,
            state: RolloutState::Shadow,
            shadow: BTreeMap::new(),
            approval: None,
            rollback: None,
        }
    }

    /// Approve a finite cohort rollout after evaluating its declared budgets.
    pub fn approve(
        &mut self,
        mut request: ApprovalRequest,
        current_baseline: BaselinePin,
        now_ms: u64,
    ) -> Result<&ApprovalReceipt, RolloutError> {
        self.advance(now_ms)?;
        if self.state != RolloutState::Shadow {
            return Err(RolloutError::NotShadow);
        }
        if request.replay_sha256 != self.validated.digest() {
            return Err(RolloutError::ReplayMismatch);
        }
        if current_baseline != self.baseline {
            return Err(RolloutError::BaselineMismatch);
        }
        if !valid_label(&request.owner)
            || !valid_label(&request.approval_id)
            || request.expires_at_ms <= now_ms
        {
            return Err(RolloutError::InvalidApproval);
        }
        let impacts = &self.validated.report().cohorts;
        if request.enrollment.is_empty() || request.enrollment.len() > impacts.len() {
            return Err(RolloutError::InvalidEnrollment);
        }
        request
            .enrollment
            .sort_unstable_by_key(|entry| cohort_key(&entry.cohort));
        if request
            .enrollment
            .windows(2)
            .any(|pair| pair[0].cohort == pair[1].cohort)
        {
            return Err(RolloutError::InvalidEnrollment);
        }
        for budget in &request.enrollment {
            let impact = impacts
                .iter()
                .find(|impact| impact.cohort == budget.cohort)
                .ok_or(RolloutError::InvalidEnrollment)?;
            if !impact.complete
                || impact.confirmed_abuse_matches == 0
                || !within_budget(
                    impact.would_match_known_good_windows as u64,
                    impact.known_good_windows as u64,
                    budget.max_known_good_window_match_ppm,
                )
                || !within_budget(
                    impact.would_match_known_good_new_transactions,
                    impact.known_good_new_transactions,
                    budget.max_known_good_transaction_match_ppm,
                )
            {
                return Err(RolloutError::ImpactGate(budget.cohort));
            }
        }
        for budget in &request.enrollment {
            if !self.shadow.contains_key(&cohort_key(&budget.cohort)) {
                return Err(RolloutError::MissingShadow(budget.cohort));
            }
        }
        self.state = RolloutState::Active;
        Ok(self.approval.insert(ApprovalReceipt {
            replay_sha256: request.replay_sha256,
            owner: request.owner,
            approval_id: request.approval_id,
            approved_at_ms: now_ms,
            expires_at_ms: request.expires_at_ms,
            baseline: self.baseline,
            rollback_target: self.baseline,
            enrollment: request.enrollment,
        }))
    }

    /// Evaluate a closed observation window representative of the holdout.
    pub fn evaluate(
        &mut self,
        input: WindowInput<'_>,
        current_baseline: BaselinePin,
        now_ms: u64,
    ) -> Result<CandidateSignal, RolloutError> {
        self.advance(now_ms)?;
        if current_baseline != self.baseline {
            return Ok(CandidateSignal::Baseline);
        }
        let replay = self.validated.report();
        let signal = match self.state {
            RolloutState::Shadow
                if input.start_ms >= replay.context.replay_as_of_ms
                    && replay
                        .cohorts
                        .iter()
                        .any(|item| item.cohort == input.cohort) =>
            {
                CandidateSignal::ShadowMatch
            }
            RolloutState::Active => {
                let Some(approval) = self.approval.as_ref() else {
                    return Ok(CandidateSignal::Baseline);
                };
                if input.start_ms < approval.approved_at_ms
                    || !approval
                        .enrollment
                        .iter()
                        .any(|item| item.cohort == input.cohort)
                {
                    return Ok(CandidateSignal::Baseline);
                }
                CandidateSignal::ApprovedMatch {
                    expires_at_ms: approval.expires_at_ms,
                }
            }
            _ => return Ok(CandidateSignal::Baseline),
        };
        let aligned = input
            .start_ms
            .checked_sub(replay.context.holdout_start_ms)
            .is_some_and(|offset| offset.is_multiple_of(replay.window_width_ms));
        if !aligned
            || input.end_ms > now_ms
            || input.end_ms.checked_sub(input.start_ms) != Some(replay.window_width_ms)
        {
            return Err(RolloutError::InvalidEvaluationWindow);
        }
        let analyzed = WindowAnalysis::analyze(input).map_err(RolloutError::InvalidCapture)?;
        if authorization_revision_coverage(&input, self.baseline.revision)
            != Some(analyzed.authorization_attempts)
        {
            return Ok(CandidateSignal::Baseline);
        }
        let matched = self.predicate.matches(&analyzed);
        if self.state == RolloutState::Shadow
            && analyzed.complete_for_detection()
            && analyzed.authorization_attempts > 0
            && analyzed.verified_attempts > 0
            && analyzed.new_transactions > 0
        {
            let key = cohort_key(&input.cohort);
            if self
                .shadow
                .get(&key)
                .is_none_or(|observed| observed.end_ms <= input.end_ms)
            {
                self.shadow.insert(
                    key,
                    ShadowObservation {
                        cohort: input.cohort,
                        start_ms: input.start_ms,
                        end_ms: input.end_ms,
                        would_match: matched,
                    },
                );
            }
        }
        if matched {
            Ok(signal)
        } else {
            Ok(CandidateSignal::Baseline)
        }
    }

    /// Revoke an active rollout and record its application-owned baseline.
    pub fn rollback(
        &mut self,
        owner: String,
        now_ms: u64,
    ) -> Result<&RollbackReceipt, RolloutError> {
        self.advance(now_ms)?;
        if self.state != RolloutState::Active {
            return Err(RolloutError::NotActive);
        }
        if !valid_label(&owner) {
            return Err(RolloutError::InvalidApproval);
        }
        self.state = RolloutState::RolledBack;
        Ok(self.rollback.insert(RollbackReceipt {
            owner,
            at_ms: now_ms,
            target: self.baseline,
        }))
    }

    /// Observe scheduled expiry and prepare an immutable audit receipt.
    pub fn audit(&mut self, now_ms: u64) -> Result<RolloutAudit, RolloutError> {
        self.advance(now_ms)?;
        Ok(RolloutAudit {
            schema_version: ROLLOUT_SCHEMA_VERSION,
            replay: self.validated.report().clone(),
            replay_sha256: self.validated.digest(),
            state: self.state,
            observed_at_ms: self.time_ms,
            shadow: self.shadow.values().copied().collect(),
            approval: self.approval.clone(),
            rollback: self.rollback.clone(),
        })
    }

    fn advance(&mut self, now_ms: u64) -> Result<(), RolloutError> {
        if now_ms < self.time_ms {
            return Err(RolloutError::ClockRegression);
        }
        self.time_ms = now_ms;
        if self.state == RolloutState::Active
            && self
                .approval
                .as_ref()
                .is_some_and(|approval| now_ms >= approval.expires_at_ms)
        {
            self.state = RolloutState::Expired;
        }
        Ok(())
    }
}

fn valid_label(label: &str) -> bool {
    !label.trim().is_empty()
        && label.len() <= MAX_AUDIT_LABEL_BYTES
        && !label.chars().any(char::is_control)
}

fn within_budget(affected: u64, total: u64, max_ppm: u32) -> bool {
    total != 0
        && max_ppm <= PPM
        && u128::from(affected) * u128::from(PPM) <= u128::from(total) * u128::from(max_ppm)
}

/// Why a proposed rollout transition or evaluation could not be performed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RolloutError {
    /// Approval requires a shadow rollout.
    NotShadow,
    /// Manual rollback requires a currently active rollout.
    NotActive,
    /// The supplied receipt does not identify the reviewed replay.
    ReplayMismatch,
    /// The application baseline no longer matches the validated identity.
    BaselineMismatch,
    /// The actor, approval identifier or future expiry is invalid.
    InvalidApproval,
    /// The requested cohorts are empty, duplicated or outside the replay.
    InvalidEnrollment,
    /// A particular cohort lacks complete positive evidence or exceeds its budget.
    ImpactGate(TelemetryCohort),
    /// An enrolled cohort has not completed a comparable shadow observation.
    MissingShadow(TelemetryCohort),
    /// An application clock moved backwards relative to an observed time.
    ClockRegression,
    /// The evaluation window does not have the validated width or has yet to close.
    InvalidEvaluationWindow,
    /// The proposed evidence window failed validation.
    InvalidCapture(WindowError),
}

impl fmt::Display for RolloutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotShadow => "candidate rollout is outside shadow",
            Self::NotActive => "candidate rollout is inactive",
            Self::ReplayMismatch => "approval replay digest differs from the validated report",
            Self::BaselineMismatch => "approval baseline differs from the validated baseline",
            Self::InvalidApproval => "invalid rollout approval",
            Self::InvalidEnrollment => "invalid rollout cohort enrollment",
            Self::ImpactGate(_) => "cohort did not qualify for this rollout impact budget",
            Self::MissingShadow(_) => "cohort requires a complete shadow observation",
            Self::ClockRegression => "rollout clock regressed",
            Self::InvalidEvaluationWindow => "invalid rollout evaluation window",
            Self::InvalidCapture(error) => return fmt::Display::fmt(error, f),
        })
    }
}

impl std::error::Error for RolloutError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidCapture(error) => Some(error),
            _ => None,
        }
    }
}
