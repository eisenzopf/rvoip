//! Seeded offline discovery evidence collected with the public telemetry API.

#[path = "discovery/governance.rs"]
mod governance;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use rvoip_sip_core::Method;
use rvoip_sip_policy::baseline;
use rvoip_sip_policy::discovery::{
    CandidateLimitation, CandidatePredicate, CandidateSuppression, DiscoveryError, DiscoveryPlan,
    WindowAnalysis, WindowInput, DISCOVERY_SCHEMA_VERSION, MAX_DISCOVERY_WINDOW_DETAILS,
};
use rvoip_sip_policy::telemetry::{
    SamplingRate, TelemetryAuthOutcome, TelemetryCohort, TelemetryConcurrencyOutcome,
    TelemetryConfig, TelemetryDetail, TelemetryReceiver, TelemetryScope, TelemetrySink,
    TelemetryStats, TelemetryTransport,
};
use rvoip_sip_policy::{
    Action, AuthorizationContext, Mode, ResolvedRoute, RouteAccess, RouteFacts, RouteOperation,
    RoutePermission, TransactionMatch, VerifiedPrincipal,
};

const START_MS: u64 = 1_760_000_000_000;
const WIDTH_MS: u64 = 60_000;
const SEED: u64 = 0x285c_5d24_9777_4ad9;

// Separately constructed training and holdout captures use the same cohort key.
static CAPTURE_KEY: OnceLock<[u8; 32]> = OnceLock::new();
const POLICY_REVISION: u64 = 31;
const TENANT_A: &str = "synthetic-tenant-a";
const TENANT_B: &str = "synthetic-tenant-b";

#[derive(Clone, Copy)]
struct FixtureCohort {
    listener: u16,
    tenant: &'static str,
    epoch: u64,
}

const A: FixtureCohort = FixtureCohort {
    listener: 7,
    tenant: TENANT_A,
    epoch: 4,
};
const B: FixtureCohort = FixtureCohort {
    tenant: TENANT_B,
    ..A
};
const SIBLING_LISTENER: FixtureCohort = FixtureCohort { listener: 9, ..A };

#[derive(Clone, Copy)]
struct Profile {
    healthy_proofs: u32,
    failed_proofs: u32,
    challenges: u32,
    granted_routes: u32,
    denied_routes: u32,
    granted_targets: u32,
    denied_targets: u32,
    new_transactions: u32,
    retransmissions: u32,
    peak: u32,
}

const HEALTHY: Profile = Profile {
    healthy_proofs: 28,
    failed_proofs: 0,
    challenges: 4,
    granted_routes: 32,
    denied_routes: 0,
    granted_targets: 4,
    denied_targets: 0,
    new_transactions: 32,
    retransmissions: 4,
    peak: 12,
};
const PATTERN: Profile = Profile {
    healthy_proofs: 8,
    failed_proofs: 48,
    challenges: 8,
    granted_routes: 32,
    denied_routes: 64,
    granted_targets: 4,
    denied_targets: 32,
    new_transactions: 80,
    retransmissions: 16,
    peak: 24,
};
const RECOVERY: Profile = Profile {
    healthy_proofs: 96,
    failed_proofs: 0,
    challenges: 0,
    granted_routes: 96,
    denied_routes: 0,
    granted_targets: 64,
    denied_targets: 0,
    new_transactions: 96,
    retransmissions: 16,
    peak: 48,
};

#[derive(Clone, Copy)]
enum Exporter {
    Open,
    Full,
    Disconnected,
}

#[derive(Clone)]
struct SyntheticWindow {
    cohort: TelemetryCohort,
    start_ms: u64,
    before: TelemetryStats,
    after: TelemetryStats,
    details: Vec<TelemetryDetail>,
}

impl SyntheticWindow {
    fn input(&self) -> WindowInput<'_> {
        WindowInput {
            cohort: self.cohort,
            start_ms: self.start_ms,
            end_ms: self.start_ms + WIDTH_MS,
            before: self.before,
            after: self.after,
            details: &self.details,
        }
    }
}

fn source(ordinal: u32) -> IpAddr {
    Ipv4Addr::new(192, 0, 2, u8::try_from(ordinal % 4 + 1).unwrap()).into()
}

struct Capture {
    elapsed: Arc<AtomicU64>,
    sink: TelemetrySink,
    scope: TelemetryScope,
    tenant: &'static str,
    receiver: Option<TelemetryReceiver>,
}

impl Capture {
    fn new(fixture: FixtureCohort, sampling: (u32, u32), capacity: usize, seed: u64) -> Self {
        let anchor = Instant::now();
        let elapsed = Arc::new(AtomicU64::new(0));
        let clock = elapsed.clone();
        let config =
            TelemetryConfig::new(capacity, SamplingRate::new(sampling.0, sampling.1).unwrap())
                .unwrap()
                .with_key(fixture.epoch, *CAPTURE_KEY.get_or_init(rand::random))
                .with_sampling_seed(seed);
        let (sink, receiver) = TelemetrySink::channel_with_clock(
            config,
            UNIX_EPOCH + Duration::from_millis(START_MS - 1),
            move || anchor + Duration::from_millis(clock.load(Ordering::Relaxed)),
        );
        let scope = sink.tenant_scope(fixture.listener, fixture.tenant).unwrap();
        scope.record_authentication(
            &Method::Register,
            TelemetryTransport::Udp,
            source(0),
            TelemetryAuthOutcome::Authenticated,
        );
        scope.record_transaction(
            &Method::Invite,
            TelemetryTransport::Udp,
            Some(source(0)),
            TransactionMatch::New,
            Action::Continue,
        );
        while receiver.try_recv().is_ok() {}
        assert_eq!(
            scope.stats().offered,
            2,
            "control records precede the evidence interval"
        );
        Self {
            elapsed,
            sink,
            scope,
            tenant: fixture.tenant,
            receiver: Some(receiver),
        }
    }

    fn full(fixture: FixtureCohort) -> Self {
        Self::new(fixture, (1, 1), 512, SEED)
    }

    fn collect_window(&mut self, slot: u64, profile: Profile, mode: Mode) -> SyntheticWindow {
        self.observe(slot, profile, |_| mode, Exporter::Open)
    }

    fn observe(
        &mut self,
        slot: u64,
        profile: Profile,
        mode_at: impl Fn(u32) -> Mode,
        exporter: Exporter,
    ) -> SyntheticWindow {
        let base = slot * WIDTH_MS;
        let scope = &self.scope;
        let transport = TelemetryTransport::Udp;
        let before = scope.stats();
        if matches!(exporter, Exporter::Disconnected) {
            drop(self.receiver.take());
        }
        let mut details = Vec::new();
        let mut collect = || {
            if matches!(exporter, Exporter::Open) {
                if let Some(receiver) = &self.receiver {
                    details.extend(receiver.try_iter());
                }
            }
        };
        // Some otherwise-identical records legitimately share one clock sample.
        self.elapsed.store(base + 1, Ordering::Relaxed);
        for (count, outcome) in [
            (profile.healthy_proofs, TelemetryAuthOutcome::Authenticated),
            (profile.failed_proofs, TelemetryAuthOutcome::VerifiedFailure),
            (profile.challenges, TelemetryAuthOutcome::InitialChallenge),
        ] {
            for ordinal in 0..count {
                scope.record_authentication(&Method::Register, transport, source(ordinal), outcome);
                collect();
            }
        }
        self.elapsed.store(base + 20_001, Ordering::Relaxed);
        let authorization = baseline::route_permissions(POLICY_REVISION).unwrap();
        let principal = VerifiedPrincipal::new("synthetic-issuer", self.tenant, "synthetic-trunk");
        let context = AuthorizationContext::new(Some(principal));
        for (allowed, count, targets) in [
            (true, profile.granted_routes, profile.granted_targets),
            (false, profile.denied_routes, profile.denied_targets),
        ] {
            for ordinal in 0..count {
                let label = format!("synthetic-route-{allowed}-{}", ordinal % targets);
                let route = ResolvedRoute::new(
                    self.tenant,
                    &label,
                    RouteOperation::Relay,
                    RouteAccess::Protected,
                );
                let grant = allowed.then(|| RoutePermission::new(principal, route));
                let facts = RouteFacts::new(Some(route), grant);
                let mode = mode_at(ordinal);
                authorization.set_mode(mode).unwrap();
                let decision = authorization.authorize(&context, &facts);
                let expected = if allowed {
                    Action::Continue
                } else {
                    Action::Deny
                };
                match mode {
                    Mode::Enforce => assert_eq!(decision.action, expected),
                    Mode::Observe => {
                        assert_eq!(decision.action, Action::Continue);
                        assert_eq!(decision.would_action, Some(expected));
                    }
                    _ => panic!("fixture needs an active route policy"),
                }
                scope.record_authorization(
                    &Method::Invite,
                    transport,
                    Some(source(ordinal)),
                    &facts,
                    &decision,
                );
                collect();
            }
        }
        self.elapsed.store(base + 45_001, Ordering::Relaxed);
        for (count, transaction) in [
            (profile.new_transactions, TransactionMatch::New),
            (profile.retransmissions, TransactionMatch::Retransmission),
        ] {
            for ordinal in 0..count {
                scope.record_transaction(
                    &Method::Invite,
                    transport,
                    Some(source(ordinal)),
                    transaction,
                    Action::Continue,
                );
                collect();
            }
        }
        self.elapsed.store(base + WIDTH_MS, Ordering::Relaxed);
        for in_flight in 1..=profile.peak {
            scope.record_concurrency(TelemetryConcurrencyOutcome::Acquired, in_flight);
            collect();
        }
        for in_flight in (0..profile.peak).rev() {
            scope.record_concurrency(TelemetryConcurrencyOutcome::Released, in_flight);
            collect();
        }
        if let Some(receiver) = &self.receiver {
            details.extend(receiver.try_iter());
        }
        SyntheticWindow {
            cohort: scope.cohort(),
            start_ms: START_MS + base,
            before,
            after: scope.stats(),
            details,
        }
    }
}

fn full_window(slot: u64, fixture: FixtureCohort, profile: Profile, mode: Mode) -> SyntheticWindow {
    Capture::full(fixture).collect_window(slot, profile, mode)
}

fn predicate() -> CandidatePredicate {
    CandidatePredicate {
        schema_version: DISCOVERY_SCHEMA_VERSION,
        min_verified_attempts: 40,
        min_verified_failure_ppm: 750_000,
        min_new_transactions: 64,
        min_denied_destinations: 24,
    }
}

fn assert_pattern(analysis: &WindowAnalysis, mode: Mode) {
    assert_eq!(analysis.verified_auth_successes, 8);
    assert_eq!(analysis.verified_attempts, 56);
    assert_eq!(analysis.verified_failures, 48);
    assert_eq!(analysis.new_transactions, 80);
    assert_eq!(analysis.authorization_attempts, 96);
    assert_eq!(
        analysis.authorization_denies,
        if mode == Mode::Enforce { 64 } else { 0 }
    );
    assert_eq!(
        analysis.authorization_would_denies,
        if mode == Mode::Observe { 64 } else { 0 }
    );
    assert_eq!(analysis.observed_peak_concurrency, Some(24));
    assert_eq!(analysis.denied_destinations_observed, 32);
    assert_eq!(analysis.denied_destination_details, 64);
    assert_eq!(analysis.unidentified_denial_details, 0);
    assert_eq!(analysis.coverage.offered, 304);
    assert_eq!(analysis.coverage.sampled, 304);
    assert_eq!(analysis.coverage.enqueued, 304);
    assert_eq!(analysis.coverage.observed, 304);
    assert_eq!(analysis.coverage.not_sampled, 0);
    assert_eq!(analysis.coverage.dropped_full, 0);
    assert_eq!(analysis.coverage.dropped_disconnected, 0);
    assert_eq!(analysis.coverage.missing_after_enqueue, 0);
    assert!(analysis.complete_for_detection());
}

#[test]
fn repeated_pattern_has_exact_evidence_and_keeps_recovery_in_the_report() {
    let mut capture = Capture::full(A);
    let healthy = capture.collect_window(0, HEALTHY, Mode::Enforce);
    let first = capture.collect_window(1, PATTERN, Mode::Enforce);
    let second = capture.collect_window(2, PATTERN, Mode::Observe);
    let recovery = capture.collect_window(3, RECOVERY, Mode::Enforce);
    let other_tenant = full_window(0, B, HEALTHY, Mode::Enforce);
    let other_listener = full_window(0, SIBLING_LISTENER, HEALTHY, Mode::Enforce);
    let tenant_identity = healthy.cohort;
    assert_ne!(tenant_identity.tenant, other_tenant.cohort.tenant);
    assert_ne!(tenant_identity.tenant, other_listener.cohort.tenant);
    assert_eq!(tenant_identity, first.cohort);
    assert_eq!(tenant_identity, second.cohort);
    assert_eq!(tenant_identity, recovery.cohort);
    let plan = DiscoveryPlan::new(
        START_MS,
        WIDTH_MS,
        4,
        1,
        &[tenant_identity, other_tenant.cohort, other_listener.cohort],
    )
    .unwrap();
    let predicate = predicate();
    let compiled = predicate.compile().unwrap();
    let inputs = [
        healthy.input(),
        first.input(),
        second.input(),
        recovery.input(),
        other_tenant.input(),
        other_listener.input(),
    ];
    let report = plan.analyze(&inputs, &compiled, 2).unwrap();
    assert_eq!(report.windows.len(), 12);
    let shuffled = [
        inputs[5], inputs[2], inputs[4], inputs[0], inputs[3], inputs[1],
    ];
    let shuffled_report = plan.analyze(&shuffled, &compiled, 2).unwrap();
    let rendered = serde_json::to_string(&report).unwrap();
    assert_eq!(rendered, serde_json::to_string(&shuffled_report).unwrap());
    assert!(!rendered.contains(TENANT_A));
    assert!(!rendered.contains(TENANT_B));
    assert!(!rendered.contains("synthetic-route"));
    let candidate = report.candidate.as_ref().unwrap();
    assert!(candidate
        .limitations
        .contains(&CandidateLimitation::ProvisionedDestinationsOnly));
    assert!(candidate
        .limitations
        .contains(&CandidateLimitation::RequiresIndependentValidation));
    assert_eq!(candidate.affected_windows.len(), 2);
    assert_eq!(candidate.min_consecutive_windows, 2);
    let encoded = serde_json::to_string(&candidate.predicate).unwrap();
    let decoded: CandidatePredicate = serde_json::from_str(&encoded).unwrap();
    let recompiled = decoded.compile().unwrap();
    for (index, (affected, mode)) in candidate
        .affected_windows
        .iter()
        .zip([Mode::Enforce, Mode::Observe])
        .enumerate()
    {
        assert_eq!(affected.cohort, tenant_identity);
        assert_eq!(affected.start_ms, START_MS + (index as u64 + 1) * WIDTH_MS);
        assert_eq!(affected.end_ms, affected.start_ms + WIDTH_MS);
        assert!(!affected.reference);
        assert!(affected.matched);
        let analysis = affected.analysis.as_ref().unwrap();
        assert!(recompiled.matches(analysis));
        assert_pattern(analysis, mode);
    }

    for cohort in [other_tenant.cohort, other_listener.cohort] {
        let rows: Vec<_> = report
            .windows
            .iter()
            .filter(|row| row.cohort == cohort)
            .collect();
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|row| !row.matched));
        let reference = rows.iter().find(|row| row.reference).unwrap();
        let counts = reference.analysis.as_ref().unwrap();
        assert_eq!(counts.verified_attempts, 28);
        assert_eq!(counts.verified_failures, 0);
    }
    let impact = report
        .impact
        .iter()
        .find(|impact| impact.cohort == tenant_identity)
        .unwrap();
    assert_eq!(impact.complete_reference_windows, 1);
    assert_eq!(impact.matching_reference_windows, 0);
    assert_eq!(impact.matching_discovery_windows, 2);
    assert_eq!(impact.longest_matching_run, 2);
    assert_eq!(impact.suppression, None);
    let recovery_row = report
        .windows
        .iter()
        .find(|row| row.cohort == tenant_identity && row.start_ms == recovery.start_ms)
        .unwrap();
    assert!(!recovery_row.matched);
    let counts = recovery_row.analysis.as_ref().unwrap();
    assert_eq!(counts.verified_attempts, 96);
    assert_eq!(counts.verified_auth_successes, 96);
    assert_eq!(counts.verified_failures, 0);
    assert_eq!(counts.new_transactions, 96);
    assert_eq!(counts.authorization_attempts, 96);
    assert_eq!(counts.authorization_denies, 0);
    assert_eq!(counts.authorization_would_denies, 0);
    assert_eq!(counts.denied_destinations_observed, 0);
    assert_eq!(counts.coverage.offered, 400);
    assert_eq!(counts.coverage.observed, recovery.details.len() as u64);
    assert_eq!(counts.coverage.not_sampled, 0);
    assert_eq!(counts.coverage.observed, 400);
    assert_eq!(counts.coverage.missing_after_enqueue, 0);
    assert_eq!(
        counts.observed_peak_concurrency,
        recovery
            .details
            .iter()
            .filter_map(|detail| detail.concurrency_in_flight)
            .max(),
    );
    assert_eq!(counts.observed_peak_concurrency, Some(48));
    assert!(counts.complete_for_detection());
    assert!(!compiled.matches(counts));

    let sampled = Capture::new(A, (1, 2), 512, SEED ^ 3).collect_window(3, RECOVERY, Mode::Enforce);
    let partial = WindowAnalysis::analyze(sampled.input()).unwrap();
    assert_eq!(partial.verified_attempts, 96);
    assert_eq!(partial.new_transactions, 96);
    assert_eq!(partial.authorization_attempts, 96);
    assert_eq!(partial.coverage.observed, 202);
    assert_eq!(partial.coverage.not_sampled, 198);
    assert_eq!(partial.observed_peak_concurrency, Some(46));
    assert!(!partial.complete_for_detection());
    assert!(!compiled.matches(&partial));
}

fn affected_series(capacity: usize, exporter: Exporter) -> [SyntheticWindow; 4] {
    let mut capture = Capture::new(A, (1, 1), capacity, SEED);
    [
        capture.collect_window(0, HEALTHY, Mode::Enforce),
        capture.collect_window(1, PATTERN, Mode::Enforce),
        capture.observe(2, PATTERN, |_| Mode::Enforce, exporter),
        capture.collect_window(3, PATTERN, Mode::Enforce),
    ]
}

#[test]
fn missing_or_incomplete_windows_never_join_a_candidate_streak() {
    let mut lost_after_enqueue = affected_series(512, Exporter::Open);
    let [healthy, left, _, right] = &lost_after_enqueue;
    let plan = DiscoveryPlan::new(START_MS, WIDTH_MS, 4, 1, &[healthy.cohort]).unwrap();
    let predicate = predicate().compile().unwrap();
    let missed = plan
        .analyze(
            &[healthy.input(), left.input(), right.input()],
            &predicate,
            2,
        )
        .unwrap();
    assert!(missed.candidate.is_none());
    let missing = missed
        .windows
        .iter()
        .find(|row| row.start_ms == START_MS + 2 * WIDTH_MS)
        .unwrap();
    assert!(missing.analysis.is_none());
    assert!(!missing.matched);

    lost_after_enqueue[2].details.pop().unwrap();
    let full = affected_series(3, Exporter::Full);
    let disconnected = affected_series(512, Exporter::Disconnected);
    for series in [&lost_after_enqueue, &full, &disconnected] {
        let inputs = series.each_ref().map(SyntheticWindow::input);
        let report = plan.analyze(&inputs, &predicate, 2).unwrap();
        assert!(report.candidate.is_none());
        let damaged = &series[2];
        let row = report
            .windows
            .iter()
            .find(|row| row.start_ms == damaged.start_ms)
            .unwrap();
        assert!(!row.matched);
        let analysis = row.analysis.as_ref().unwrap();
        assert_eq!(analysis.verified_failures, 48);
        assert_eq!(analysis.verified_attempts, 56);
        assert_eq!(analysis.authorization_denies, 64);
        assert_eq!(analysis.new_transactions, 80);
        assert_eq!(analysis.coverage.offered, 304);
        assert_eq!(analysis.coverage.observed, damaged.details.len() as u64);
        assert!(!analysis.complete_for_detection());
    }
    let lost = WindowAnalysis::analyze(lost_after_enqueue[2].input()).unwrap();
    assert_eq!(lost.coverage.missing_after_enqueue, 1);
    assert_eq!(lost.coverage.enqueued, 304);
    let full = WindowAnalysis::analyze(full[2].input()).unwrap();
    assert_eq!(full.coverage.observed, 3);
    assert_eq!(full.coverage.dropped_full, 301);
    assert_eq!(full.observed_peak_concurrency, None);
    let disconnected = WindowAnalysis::analyze(disconnected[2].input()).unwrap();
    assert_eq!(disconnected.coverage.observed, 0);
    assert_eq!(disconnected.coverage.dropped_disconnected, 304);
    assert_eq!(disconnected.observed_peak_concurrency, None);

    let sparse = Capture::new(A, (1, 32), 512, SEED ^ 2).collect_window(2, PATTERN, Mode::Enforce);
    let sparse = WindowAnalysis::analyze(sparse.input()).unwrap();
    assert_eq!(sparse.verified_failures, 48);
    assert_eq!(sparse.coverage.observed, 7);
    assert_eq!(sparse.coverage.not_sampled, 297);
    assert_eq!(sparse.coverage.missing_after_enqueue, 0);
    assert!(!sparse.complete_for_detection());
    assert!(!predicate.matches(&sparse));
}

#[test]
fn rotation_and_absent_reference_do_not_create_comparable_pattern_windows() {
    let mut capture = Capture::full(A);
    let reference = capture.collect_window(0, HEALTHY, Mode::Enforce);
    let first = capture.collect_window(1, PATTERN, Mode::Enforce);
    capture
        .sink
        .rotate_key(A.epoch + 1, rand::random())
        .unwrap();
    let second = capture.collect_window(2, PATTERN, Mode::Enforce);
    let third = capture.collect_window(3, PATTERN, Mode::Enforce);
    let plan =
        DiscoveryPlan::new(START_MS, WIDTH_MS, 4, 1, &[reference.cohort, second.cohort]).unwrap();
    assert_ne!(second.cohort.tenant, reference.cohort.tenant);
    assert_ne!(second.cohort.key_epoch, reference.cohort.key_epoch);
    let report = plan
        .analyze(
            &[
                reference.input(),
                first.input(),
                second.input(),
                third.input(),
            ],
            &predicate().compile().unwrap(),
            2,
        )
        .unwrap();
    assert!(report.candidate.is_none());
    let rotated_impact = report
        .impact
        .iter()
        .find(|impact| impact.cohort == second.cohort)
        .unwrap();
    assert_eq!(rotated_impact.longest_matching_run, 2);
    assert_eq!(
        rotated_impact.suppression,
        Some(CandidateSuppression::IncompleteReference)
    );
    assert_eq!(report.windows.len(), 8);
    for row in report.windows {
        if row.cohort == second.cohort && row.start_ms >= second.start_ms {
            let analysis = row.analysis.as_ref().unwrap();
            assert_pattern(analysis, Mode::Enforce);
        }
    }
}

#[test]
fn interval_edges_and_cohort_mismatch_fail_before_candidate_evaluation() {
    let mut exact = full_window(1, A, PATTERN, Mode::Enforce);
    assert_eq!(exact.details.first().unwrap().unix_time_ms, exact.start_ms);
    assert_eq!(
        exact.details.last().unwrap().unix_time_ms,
        exact.start_ms + WIDTH_MS - 1
    );
    assert_pattern(
        &WindowAnalysis::analyze(exact.input()).unwrap(),
        Mode::Enforce,
    );

    exact.details.last_mut().unwrap().unix_time_ms += 1;
    assert!(WindowAnalysis::analyze(exact.input()).is_err());

    let mut mixed = full_window(1, A, PATTERN, Mode::Enforce);
    let foreign = full_window(1, B, PATTERN, Mode::Enforce);
    mixed.details[0] = foreign.details[0];
    assert!(WindowAnalysis::analyze(mixed.input()).is_err());
}

#[test]
fn mixed_enforce_and_observe_details_count_the_same_destination_once() {
    let mixed = Capture::full(A).observe(
        1,
        PATTERN,
        |ordinal| {
            if ordinal < 32 {
                Mode::Enforce
            } else {
                Mode::Observe
            }
        },
        Exporter::Open,
    );
    let analysis = WindowAnalysis::analyze(mixed.input()).unwrap();
    assert_eq!(analysis.authorization_denies, 32);
    assert_eq!(analysis.authorization_would_denies, 32);
    assert_eq!(analysis.denied_destination_details, 64);
    assert_eq!(analysis.denied_destinations_observed, 32);
    assert!(predicate().compile().unwrap().matches(&analysis));
}

#[test]
fn matching_reference_suppresses_only_its_own_cohort() {
    let mut a = Capture::full(A);
    let mut b = Capture::full(B);
    let reference_a = a.collect_window(0, HEALTHY, Mode::Enforce);
    let reference_b = b.collect_window(0, PATTERN, Mode::Enforce);
    let first_a = a.collect_window(1, PATTERN, Mode::Enforce);
    let first_b = b.collect_window(1, PATTERN, Mode::Enforce);
    let second_a = a.collect_window(2, PATTERN, Mode::Enforce);
    let second_b = b.collect_window(2, PATTERN, Mode::Enforce);
    let plan = DiscoveryPlan::new(
        START_MS,
        WIDTH_MS,
        3,
        1,
        &[reference_a.cohort, reference_b.cohort],
    )
    .unwrap();
    let rows = [
        reference_a.input(),
        reference_b.input(),
        first_a.input(),
        first_b.input(),
        second_a.input(),
        second_b.input(),
    ];
    let report = plan
        .analyze(&rows, &predicate().compile().unwrap(), 2)
        .unwrap();
    let cohort_b = report
        .impact
        .iter()
        .find(|item| item.cohort == reference_b.cohort)
        .unwrap();
    assert_eq!(cohort_b.matching_reference_windows, 1);
    assert_eq!(cohort_b.matching_discovery_windows, 2);
    assert_eq!(
        cohort_b.suppression,
        Some(CandidateSuppression::ReferenceMatch)
    );
    let affected = report.candidate.unwrap().affected_windows;
    assert_eq!(affected.len(), 2);
    assert!(affected.iter().all(|row| row.cohort == reference_a.cohort));
}

#[test]
fn candidate_compile_rejects_unsupported_schemas_and_invalid_thresholds() {
    let valid = predicate();
    assert_eq!(valid.compile().unwrap().predicate(), valid);
    assert_eq!(
        CandidatePredicate {
            schema_version: DISCOVERY_SCHEMA_VERSION + 1,
            ..valid
        }
        .compile(),
        Err(DiscoveryError::UnsupportedPredicateSchema(
            DISCOVERY_SCHEMA_VERSION + 1
        ))
    );
    for invalid in [
        CandidatePredicate {
            min_verified_attempts: 0,
            ..valid
        },
        CandidatePredicate {
            min_verified_failure_ppm: 0,
            ..valid
        },
        CandidatePredicate {
            min_verified_failure_ppm: 1_000_001,
            ..valid
        },
        CandidatePredicate {
            min_new_transactions: 0,
            ..valid
        },
        CandidatePredicate {
            min_denied_destinations: 0,
            ..valid
        },
        CandidatePredicate {
            min_denied_destinations: MAX_DISCOVERY_WINDOW_DETAILS + 1,
            ..valid
        },
    ] {
        assert_eq!(invalid.compile(), Err(DiscoveryError::InvalidThreshold));
    }
}

#[test]
fn adjacent_windows_cannot_be_joined_across_a_counter_reset() {
    let mut capture = Capture::full(A);
    let reference = capture.collect_window(0, HEALTHY, Mode::Enforce);
    let first = capture.collect_window(1, PATTERN, Mode::Enforce);
    let reset = full_window(2, A, PATTERN, Mode::Enforce);
    assert_eq!(first.cohort, reset.cohort);
    assert_ne!(first.after, reset.before);
    assert_pattern(
        &WindowAnalysis::analyze(first.input()).unwrap(),
        Mode::Enforce,
    );
    assert_pattern(
        &WindowAnalysis::analyze(reset.input()).unwrap(),
        Mode::Enforce,
    );

    let plan = DiscoveryPlan::new(START_MS, WIDTH_MS, 3, 1, &[reference.cohort]).unwrap();
    let error = plan
        .analyze(
            &[reference.input(), first.input(), reset.input()],
            &predicate().compile().unwrap(),
            2,
        )
        .unwrap_err();
    assert!(matches!(error, DiscoveryError::InconsistentBoundary { .. }));
}
