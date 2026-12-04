//! Independent labeled holdout and approval tests with deterministic time.

use super::*;
use rvoip_sip_policy::discovery::governance::{
    ApprovalReceipt, ApprovalRequest, BaselinePin, CandidateRollout, CandidateSignal,
    CohortImpactBudget, RolloutAudit, RolloutError, RolloutState,
};
use rvoip_sip_policy::discovery::replay::{
    validate_candidate, HoldoutLabel, LabeledHoldoutWindow, ReplayContext, ReplayError,
    ValidatedCandidate,
};
use rvoip_sip_policy::discovery::DiscoveryReport;
use rvoip_sip_policy::telemetry::TelemetryStage;
use sha2::{Digest, Sha256};

const HOLDOUT_START: u64 = START_MS + 4 * WIDTH_MS;
const REPLAY_TIME: u64 = START_MS + 7 * WIDTH_MS;
const SHADOW_TIME: u64 = REPLAY_TIME + WIDTH_MS;
const SIGNAL_TIME: u64 = SHADOW_TIME + WIDTH_MS;
const EXPIRY: u64 = SIGNAL_TIME + WIDTH_MS;

fn training() -> DiscoveryReport {
    let mut observed = Vec::new();
    for fixture in [A, B] {
        let mut capture = Capture::full(fixture);
        for (slot, profile) in [HEALTHY, PATTERN, PATTERN, RECOVERY]
            .into_iter()
            .enumerate()
        {
            observed.push(capture.collect_window(slot as u64, profile, Mode::Enforce));
        }
    }
    let scopes = [observed[0].cohort, observed[4].cohort];
    let report = DiscoveryPlan::new(START_MS, WIDTH_MS, 4, 1, &scopes)
        .unwrap()
        .analyze(
            &observed
                .iter()
                .map(SyntheticWindow::input)
                .collect::<Vec<_>>(),
            &predicate().compile().unwrap(),
            2,
        )
        .unwrap();
    assert_eq!(report.candidate.as_ref().unwrap().affected_windows.len(), 4);
    report
}

fn holdout() -> Vec<(SyntheticWindow, HoldoutLabel)> {
    let mut observed = Vec::new();
    for (fixture, first) in [(A, RECOVERY), (B, PATTERN)] {
        let mut capture = Capture::full(fixture);
        // Labels are fixed by the fixture independently of pattern matching.
        for (slot, profile, label) in [
            (4, first, HoldoutLabel::KnownGood),
            (5, PATTERN, HoldoutLabel::ConfirmedAbuse),
            (6, HEALTHY, HoldoutLabel::KnownGood),
        ] {
            observed.push((capture.collect_window(slot, profile, Mode::Enforce), label));
        }
    }
    observed
}

fn labeled(captures: &[(SyntheticWindow, HoldoutLabel)]) -> Vec<LabeledHoldoutWindow<'_>> {
    captures
        .iter()
        .map(|(window, label)| LabeledHoldoutWindow {
            input: window.input(),
            label: *label,
        })
        .collect()
}

fn context() -> ReplayContext {
    ReplayContext {
        baseline_revision: POLICY_REVISION,
        baseline_policy_sha256: Sha256::digest(b"fixture route permission v31 enforce").into(),
        label_dataset_sha256: Sha256::digest(b"A/B: good,confirmed abuse,good; fixture v1").into(),
        replay_as_of_ms: REPLAY_TIME,
        holdout_start_ms: HOLDOUT_START,
        holdout_window_count: 3,
    }
}

fn pin() -> BaselinePin {
    BaselinePin {
        revision: POLICY_REVISION,
        policy_sha256: context().baseline_policy_sha256,
    }
}

fn validate() -> ValidatedCandidate {
    validate_candidate(&training(), &labeled(&holdout()), context()).unwrap()
}

fn budget(cohort: TelemetryCohort) -> CohortImpactBudget {
    CohortImpactBudget {
        cohort,
        max_known_good_window_match_ppm: 0,
        max_known_good_transaction_match_ppm: 0,
    }
}

fn request(digest: [u8; 32], enrollment: Vec<CohortImpactBudget>) -> ApprovalRequest {
    ApprovalRequest {
        replay_sha256: digest,
        owner: "fixture-control-owner".to_owned(),
        approval_id: "fixture-approval-01".to_owned(),
        expires_at_ms: EXPIRY,
        enrollment,
    }
}

#[test]
fn disjoint_holdout_replays_twice_with_exact_independent_impact() {
    let training = training();
    let captures = holdout();
    let results = validate_candidate(&training, &labeled(&captures), context()).unwrap();
    let mut shuffled = captures.clone();
    shuffled.reverse();
    for (capture, _) in &mut shuffled {
        capture.details.reverse();
    }
    let repeated = validate_candidate(&training, &labeled(&shuffled), context()).unwrap();
    assert_eq!(repeated.digest(), results.digest());
    assert_eq!(
        serde_json::to_vec(&repeated).unwrap(),
        serde_json::to_vec(&results).unwrap()
    );

    let report = results.report();
    assert_eq!(report.training_end_ms, HOLDOUT_START);
    assert_eq!(report.holdout_end_ms, REPLAY_TIME);
    assert_eq!(report.context, context());
    assert_eq!(report.windows.len(), 6);
    assert_eq!(report.cohorts.len(), 2);
    let a = report
        .cohorts
        .iter()
        .find(|impact| impact.cohort == captures[0].0.cohort)
        .unwrap();
    let b = report
        .cohorts
        .iter()
        .find(|impact| impact.cohort == captures[3].0.cohort)
        .unwrap();
    assert!(a.complete && b.complete);
    assert_eq!(
        (a.known_good_windows, a.would_match_known_good_windows),
        (2, 0)
    );
    assert_eq!(
        (
            a.known_good_new_transactions,
            a.would_match_known_good_new_transactions
        ),
        (128, 0)
    );
    assert_eq!(
        (b.known_good_windows, b.would_match_known_good_windows),
        (2, 1)
    );
    assert_eq!(
        (
            b.known_good_new_transactions,
            b.would_match_known_good_new_transactions
        ),
        (112, 80)
    );
    assert_eq!(
        (a.confirmed_abuse_matches, b.confirmed_abuse_matches),
        (1, 1)
    );

    // The late training recovery interval cannot be reused in holdout.
    assert_eq!(
        validate_candidate(
            &training,
            &[],
            ReplayContext {
                holdout_start_ms: HOLDOUT_START - WIDTH_MS,
                ..context()
            }
        )
        .unwrap_err(),
        ReplayError::HoldoutOverlap,
    );
    assert_eq!(
        validate_candidate(
            &training,
            &[],
            ReplayContext {
                replay_as_of_ms: REPLAY_TIME - 1,
                ..context()
            }
        )
        .unwrap_err(),
        ReplayError::HoldoutAfterReplay,
    );
}

#[test]
fn approval_is_explicit_and_uses_each_enrolled_cohorts_exact_budget() {
    let captures = holdout();
    let (a, b) = (captures[0].0.cohort, captures[3].0.cohort);
    let validated = validate_candidate(&training(), &labeled(&captures), context()).unwrap();
    let mut rollout = CandidateRollout::new(validated.clone());
    let approval = request(validated.digest(), vec![budget(a), budget(b)]);

    // One bad cohort is enough to reject the entire approval request.
    assert_eq!(
        rollout.approve(approval, pin(), REPLAY_TIME).unwrap_err(),
        RolloutError::ImpactGate(b)
    );
    assert_eq!(
        rollout.audit(REPLAY_TIME).unwrap().state,
        RolloutState::Shadow
    );
    for (stale, expected) in [
        (
            BaselinePin {
                revision: POLICY_REVISION + 1,
                ..pin()
            },
            RolloutError::BaselineMismatch,
        ),
        (
            BaselinePin {
                policy_sha256: [2; 32],
                ..pin()
            },
            RolloutError::BaselineMismatch,
        ),
    ] {
        assert_eq!(
            rollout
                .approve(
                    request(validated.digest(), vec![budget(a)]),
                    stale,
                    REPLAY_TIME
                )
                .unwrap_err(),
            expected,
        );
    }
    assert_eq!(
        rollout
            .approve(request([0; 32], vec![budget(a)]), pin(), REPLAY_TIME)
            .unwrap_err(),
        RolloutError::ReplayMismatch,
    );

    // An exact integer boundary keeps 80/112 from slipping in at 714285 ppm.
    let mut b_budget = CohortImpactBudget {
        max_known_good_window_match_ppm: 500_000,
        max_known_good_transaction_match_ppm: 714_285,
        ..budget(b)
    };
    assert_eq!(
        rollout
            .approve(
                request(validated.digest(), vec![b_budget]),
                pin(),
                REPLAY_TIME
            )
            .unwrap_err(),
        RolloutError::ImpactGate(b),
    );
    b_budget.max_known_good_transaction_match_ppm = 714_286;
    let b_shadow = full_window(7, B, PATTERN, Mode::Enforce);
    assert_eq!(
        rollout
            .evaluate(b_shadow.input(), pin(), SHADOW_TIME)
            .unwrap(),
        CandidateSignal::ShadowMatch
    );
    let receipt = rollout
        .approve(
            request(validated.digest(), vec![b_budget]),
            pin(),
            SHADOW_TIME,
        )
        .unwrap();
    assert_eq!(receipt.enrollment, [b_budget]);
}

#[test]
fn incomplete_or_unpinned_holdout_cannot_get_an_approval() {
    let training = training();
    let source = holdout();
    let a = source[0].0.cohort;
    for change in 0..4 {
        let mut captures = source.clone();
        match change {
            0 => {
                captures[0].1 = HoldoutLabel::Unlabeled;
            }
            1 => {
                captures[0].0.details.pop();
            }
            2 => {
                captures.remove(0);
            }
            3 => {
                let authorization = captures[0]
                    .0
                    .details
                    .iter_mut()
                    .find(|event| event.stage == TelemetryStage::Authorization)
                    .unwrap();
                authorization.revision = None;
                authorization.rule_id = None;
            }
            _ => unreachable!(),
        }
        let valid = validate_candidate(&training, &labeled(&captures), context()).unwrap();
        let affected = valid
            .report()
            .cohorts
            .iter()
            .find(|cohort| cohort.cohort == a)
            .unwrap();
        assert!(!affected.complete);
        assert_eq!(affected.incomplete_windows, 1);
        let digest = valid.digest();
        let mut rollout = CandidateRollout::new(valid);
        assert_eq!(
            rollout
                .approve(request(digest, vec![budget(a)]), pin(), REPLAY_TIME)
                .unwrap_err(),
            RolloutError::ImpactGate(a),
        );
    }

    let mut mismatched = source;
    let authorization = mismatched[0]
        .0
        .details
        .iter_mut()
        .find(|event| event.stage == TelemetryStage::Authorization)
        .unwrap();
    authorization.revision = Some(POLICY_REVISION + 1);
    assert_eq!(
        validate_candidate(&training, &labeled(&mismatched), context()).unwrap_err(),
        ReplayError::BaselineRevisionMismatch {
            cohort: a,
            start_ms: HOLDOUT_START
        },
    );
}

#[test]
fn shadow_promotion_expiry_and_rollback_preserve_exact_scope_and_receipt() {
    let valid = validate();
    let digest = valid.digest();
    let mut expiry_rollout = CandidateRollout::new(valid.clone());
    let past = full_window(5, A, PATTERN, Mode::Enforce);
    assert_eq!(
        expiry_rollout
            .evaluate(past.input(), pin(), REPLAY_TIME)
            .unwrap(),
        CandidateSignal::Baseline,
    );
    let start_a = full_window(7, A, PATTERN, Mode::Enforce);
    let active_a = full_window(8, A, PATTERN, Mode::Enforce);
    let active_b = full_window(8, B, PATTERN, Mode::Enforce);
    let a = start_a.cohort;
    assert_eq!(
        expiry_rollout
            .approve(request(digest, vec![budget(a)]), pin(), REPLAY_TIME)
            .unwrap_err(),
        RolloutError::MissingShadow(a),
    );
    assert_eq!(
        expiry_rollout.audit(REPLAY_TIME).unwrap().state,
        RolloutState::Shadow
    );
    assert_eq!(
        expiry_rollout
            .evaluate(start_a.input(), pin(), SHADOW_TIME)
            .unwrap(),
        CandidateSignal::ShadowMatch
    );
    let approved = expiry_rollout
        .approve(request(digest, vec![budget(a)]), pin(), SHADOW_TIME)
        .unwrap();
    assert_eq!(approved.owner, "fixture-control-owner");
    assert_eq!(approved.rollback_target, pin());
    assert_eq!(approved.expires_at_ms, EXPIRY);

    // Historical matches before approval and distinct tenant B stay on baseline.
    assert_eq!(
        expiry_rollout
            .evaluate(start_a.input(), pin(), SHADOW_TIME)
            .unwrap(),
        CandidateSignal::Baseline
    );
    assert_eq!(
        expiry_rollout
            .evaluate(active_b.input(), pin(), SIGNAL_TIME)
            .unwrap(),
        CandidateSignal::Baseline
    );
    assert_eq!(
        expiry_rollout
            .evaluate(
                active_a.input(),
                BaselinePin {
                    policy_sha256: [7; 32],
                    ..pin()
                },
                SIGNAL_TIME
            )
            .unwrap(),
        CandidateSignal::Baseline
    );
    assert_eq!(
        expiry_rollout
            .evaluate(active_a.input(), pin(), SIGNAL_TIME)
            .unwrap(),
        CandidateSignal::ApprovedMatch {
            expires_at_ms: EXPIRY
        }
    );
    assert_eq!(
        expiry_rollout
            .evaluate(active_a.input(), pin(), EXPIRY)
            .unwrap(),
        CandidateSignal::Baseline
    );
    assert_eq!(
        expiry_rollout.audit(EXPIRY).unwrap().state,
        RolloutState::Expired
    );
    assert!(matches!(
        expiry_rollout.audit(EXPIRY - 1),
        Err(RolloutError::ClockRegression)
    ));

    let mut rolled_back = CandidateRollout::new(valid);
    assert_eq!(
        rolled_back
            .evaluate(start_a.input(), pin(), SHADOW_TIME)
            .unwrap(),
        CandidateSignal::ShadowMatch
    );
    rolled_back
        .approve(request(digest, vec![budget(a)]), pin(), SHADOW_TIME)
        .unwrap();
    assert_eq!(
        rolled_back
            .evaluate(active_a.input(), pin(), SIGNAL_TIME)
            .unwrap(),
        CandidateSignal::ApprovedMatch {
            expires_at_ms: EXPIRY
        }
    );
    assert_eq!(
        rolled_back
            .rollback("fixture-rollback-owner".to_owned(), SIGNAL_TIME)
            .unwrap()
            .target,
        pin()
    );
    assert_eq!(
        rolled_back
            .evaluate(active_a.input(), pin(), SIGNAL_TIME)
            .unwrap(),
        CandidateSignal::Baseline
    );
    let receipt = rolled_back.audit(SIGNAL_TIME).unwrap();
    let mut encoded = Vec::new();
    serde_json::to_writer(&mut encoded, &receipt).unwrap();
    let loaded: RolloutAudit = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(loaded, receipt);
    assert_eq!(loaded.state, RolloutState::RolledBack);
    assert_eq!(loaded.shadow[0].start_ms, start_a.start_ms);
    assert!(loaded.shadow[0].would_match);
    assert_eq!(loaded.replay_sha256, digest);
    let approval: ApprovalReceipt = loaded.approval.unwrap();
    assert_eq!(approval.approval_id, "fixture-approval-01");
    assert_eq!(loaded.rollback.unwrap().owner, "fixture-rollback-owner");
    assert_eq!(loaded.replay.windows.len(), 6);
}

#[test]
fn shifted_or_partial_shadow_windows_do_not_establish_approval_coverage() {
    let valid = validate();
    let digest = valid.digest();
    let mut rollout = CandidateRollout::new(valid);
    let mut window = full_window(7, A, PATTERN, Mode::Enforce);
    let a = window.cohort;
    let mut shifted = window.input();
    shifted.start_ms += 1;
    shifted.end_ms += 1;
    assert_eq!(
        rollout
            .evaluate(shifted, pin(), SHADOW_TIME + 1)
            .unwrap_err(),
        RolloutError::InvalidEvaluationWindow,
    );
    window.details.pop();
    assert_eq!(
        rollout
            .evaluate(window.input(), pin(), SHADOW_TIME + 1)
            .unwrap(),
        CandidateSignal::Baseline,
    );
    assert_eq!(
        rollout
            .approve(request(digest, vec![budget(a)]), pin(), SHADOW_TIME + 1)
            .unwrap_err(),
        RolloutError::MissingShadow(a),
    );
}
