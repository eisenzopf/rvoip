//! Qualification of the bounded SIP adapter against the pinned CrowdSec timeline.

use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvoip_sip_policy::auth_failure::{
    AuthFailureDisposition, AuthFailureObservation, AuthFailureObserver, AuthFailureObserverConfig,
    AuthFailureScope, AuthFailureTarget, AuthFailureTransactionId, VerifiedAuthFailure,
    AUTH_FAILURE_ENUMERATION_RULE_ID, AUTH_FAILURE_VOLUME_RULE_ID, MAX_AUTH_FAILURE_GROUPS,
    MAX_AUTH_FAILURE_TARGETS_PER_GROUP, MAX_AUTH_FAILURE_TRANSACTIONS,
};
use rvoip_sip_policy::Clock;
use serde::Deserialize;

const LISTENER: &str = "fixture-listener";
const TENANT: &str = "fixture-tenant";
const SOURCE: &str = "192.0.2.10";

#[derive(Clone)]
struct ManualClock {
    origin: Instant,
    offset_ms: Arc<AtomicU64>,
}

impl ManualClock {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            offset_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    fn set(&self, milliseconds: u64) {
        self.offset_ms.store(milliseconds, Ordering::Relaxed);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.origin + Duration::from_millis(self.offset_ms.load(Ordering::Relaxed))
    }
}

#[derive(Deserialize)]
struct Fixture {
    schema_version: u16,
    cases: Vec<Timeline>,
}

#[derive(Deserialize)]
struct Timeline {
    name: String,
    events: Vec<Input>,
    rvoip_alerts: Vec<ExpectedAlert>,
}

#[derive(Deserialize)]
struct Input {
    at_ms: u64,
    transaction: u64,
    target: String,
    outcome: Option<String>,
    tenant: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct ExpectedAlert {
    rule_id: String,
    at_ms: u64,
}

fn source() -> IpAddr {
    SOURCE.parse().unwrap()
}

fn scope() -> AuthFailureScope {
    AuthFailureScope::new(LISTENER, TENANT).unwrap()
}

fn txn(number: u64) -> AuthFailureTransactionId {
    AuthFailureTransactionId::new(u128::from(number).to_be_bytes())
}

fn target(name: &str) -> AuthFailureTarget<'_> {
    AuthFailureTarget::new("fixture-verifier", name).unwrap()
}

fn observer(
    clock: &ManualClock,
    groups: usize,
    transactions: usize,
    targets: usize,
) -> AuthFailureObserver {
    let config = AuthFailureObserverConfig::new(groups, transactions, targets).unwrap();
    AuthFailureObserver::with_clock(config, rand::random(), clock.clone())
}

fn fail(
    detector: &AuthFailureObserver,
    scope: &AuthFailureScope,
    transaction: u64,
    name: &str,
) -> AuthFailureObservation {
    detector.observe_failure(VerifiedAuthFailure::new(
        scope,
        source(),
        txn(transaction),
        Some(target(name)),
    ))
}

#[test]
fn matches_the_shared_pinned_scenario_timeline_with_documented_adaptations() {
    let fixture: Fixture =
        serde_json::from_str(include_str!("fixtures/crowdsec_behavior_timeline.json")).unwrap();
    assert_eq!(fixture.schema_version, 1);
    for case in fixture.cases {
        let clock = ManualClock::new();
        let detector = observer(&clock, 8, 64, 16);
        let mut observed = Vec::new();
        for input in case.events {
            clock.set(input.at_ms);
            match input.outcome.as_deref() {
                Some("initial_challenge") => continue,
                None | Some("verified_failure") => (),
                Some(other) => panic!("unknown fixture outcome {other:?}"),
            }
            let scope =
                AuthFailureScope::new(LISTENER, input.tenant.as_deref().unwrap_or(TENANT)).unwrap();
            let observation = fail(&detector, &scope, input.transaction, &input.target);
            assert!(matches!(
                observation.disposition,
                AuthFailureDisposition::Recorded | AuthFailureDisposition::Duplicate
            ));
            for alert in [observation.volume, observation.enumeration]
                .into_iter()
                .flatten()
            {
                observed.push(ExpectedAlert {
                    rule_id: alert.rule_id.to_owned(),
                    at_ms: u64::try_from(
                        alert.observed_at.duration_since(clock.origin).as_millis(),
                    )
                    .unwrap(),
                });
            }
        }
        assert_eq!(observed, case.rvoip_alerts, "scenario {}", case.name);
        let stats = detector.stats();
        assert_eq!(stats.dropped_capacity, 0);
        assert_eq!(stats.dropped_targets, 0);
    }
}

#[test]
fn duplicate_does_not_extend_transaction_retention_and_mapped_addresses_share_state() {
    let clock = ManualClock::new();
    let detector = observer(&clock, 2, 8, 8);
    let scope = scope();
    assert_eq!(
        fail(&detector, &scope, 1, "fixture-desk").disposition,
        AuthFailureDisposition::Recorded
    );

    clock.set(59_999);
    let mapped_source = "::ffff:192.0.2.10".parse().unwrap();
    let duplicate = detector.observe_failure(VerifiedAuthFailure::new(
        &scope,
        mapped_source,
        txn(1),
        Some(target("fixture-desk")),
    ));
    assert_eq!(duplicate.disposition, AuthFailureDisposition::Duplicate);
    assert_eq!(duplicate.volume, None);
    assert_eq!(duplicate.enumeration, None);
    assert_eq!(detector.stats().recorded, 1);

    clock.set(60_000);
    assert_eq!(
        fail(&detector, &scope, 1, "fixture-desk").disposition,
        AuthFailureDisposition::Recorded
    );
    let stats = detector.stats();
    assert_eq!((stats.groups, stats.transactions, stats.targets), (1, 1, 1));
    assert_eq!((stats.recorded, stats.duplicates), (2, 1));
}

#[test]
fn the_same_opaque_transaction_id_isolated_by_listener_tenant_and_source() {
    let clock = ManualClock::new();
    let detector = observer(&clock, 4, 16, 8);
    for (listener, tenant_id, peer) in [
        (LISTENER, TENANT, SOURCE),
        ("other-listener", TENANT, SOURCE),
        (LISTENER, "other-tenant", SOURCE),
        (LISTENER, TENANT, "192.0.2.11"),
    ] {
        let scope = AuthFailureScope::new(listener, tenant_id).unwrap();
        let input = || {
            VerifiedAuthFailure::new(
                &scope,
                peer.parse().unwrap(),
                txn(1),
                Some(target("fixture-desk")),
            )
        };
        let recorded = detector.observe_failure(input());
        assert_eq!(recorded.disposition, AuthFailureDisposition::Recorded);
        assert_eq!(recorded.volume, None);
        assert_eq!(recorded.enumeration, None);
        assert_eq!(
            detector.observe_failure(input()).disposition,
            AuthFailureDisposition::Duplicate
        );
    }
    let stats = detector.stats();
    assert_eq!((stats.groups, stats.transactions, stats.targets), (4, 4, 4));
    assert_eq!((stats.recorded, stats.duplicates), (4, 4));
}

#[test]
fn independently_bounds_groups_transactions_and_distinct_targets() {
    let clock = ManualClock::new();
    let scope = scope();
    let one_group = observer(&clock, 1, 8, 8);
    fail(&one_group, &scope, 1, "fixture-desk");
    let other_source = "192.0.2.11".parse().unwrap();
    let next_group = || VerifiedAuthFailure::new(&scope, other_source, txn(2), None);
    assert_eq!(
        one_group.observe_failure(next_group()).disposition,
        AuthFailureDisposition::Capacity
    );
    assert_eq!(
        (one_group.stats().groups, one_group.stats().transactions),
        (1, 1)
    );
    assert_eq!(one_group.stats().dropped_capacity, 1);

    let one_transaction = observer(&clock, 2, 1, 8);
    fail(&one_transaction, &scope, 1, "fixture-desk");
    assert_eq!(
        fail(&one_transaction, &scope, 1, "fixture-desk").disposition,
        AuthFailureDisposition::Duplicate
    );
    assert_eq!(
        fail(&one_transaction, &scope, 2, "another-fixture-desk").disposition,
        AuthFailureDisposition::Capacity
    );
    assert_eq!(one_transaction.stats().targets, 1);

    let two_targets = observer(&clock, 2, 8, 2);
    for step in 1..=6 {
        let observation = fail(&two_targets, &scope, step, &format!("fixture-desk-{step}"));
        assert_eq!(observation.disposition, AuthFailureDisposition::Recorded);
        assert_eq!(observation.enumeration, None);
        assert_eq!(
            observation.volume.map(|alert| alert.rule_id),
            (step == 6).then_some(AUTH_FAILURE_VOLUME_RULE_ID)
        );
    }
    assert_eq!(two_targets.stats().targets, 2);
    assert_eq!(two_targets.stats().dropped_targets, 4);
    assert_eq!(two_targets.stats().volume_alerts, 1);

    clock.set(60_000);
    assert_eq!(
        one_group.observe_failure(next_group()).disposition,
        AuthFailureDisposition::Recorded
    );
    assert_eq!(
        fail(&one_transaction, &scope, 2, "another-fixture-desk").disposition,
        AuthFailureDisposition::Recorded
    );
    assert_eq!(
        (one_group.stats().groups, one_group.stats().transactions),
        (1, 1)
    );
    assert_eq!(one_transaction.stats().transactions, 1);
}

#[test]
fn individual_target_expiry_does_not_refresh_on_a_repeat() {
    let clock = ManualClock::new();
    let detector = observer(&clock, 2, 16, 8);
    let scope = scope();

    fail(&detector, &scope, 1, "fixture-desk-a");
    clock.set(30_000);
    fail(&detector, &scope, 2, "fixture-desk-b");
    clock.set(59_999);
    fail(&detector, &scope, 3, "fixture-desk-a");
    assert_eq!(detector.stats().targets, 2);

    clock.set(60_000);
    fail(&detector, &scope, 4, "fixture-desk-b");
    assert_eq!(detector.stats().targets, 1);
    fail(&detector, &scope, 5, "fixture-desk-a");
    assert_eq!(detector.stats().targets, 2);
}

#[test]
fn rotation_keeps_live_target_identity_and_does_not_change_transaction_tokens() {
    let clock = ManualClock::new();
    let detector = observer(&clock, 2, 16, 16);
    let scope = scope();
    for step in 1..=5 {
        fail(&detector, &scope, step, &format!("fixture-desk-{step}"));
    }
    let matcher_token = detector.transaction_id("local matcher fixture");
    clock.set(5_000);
    detector.rotate_target_key(rand::random()).unwrap();
    let next_key = rand::random();
    assert!(detector.rotate_target_key(next_key).is_err());
    assert_eq!(
        detector.transaction_id("local matcher fixture"),
        matcher_token
    );
    assert_eq!(
        fail(&detector, &scope, 1, "fixture-desk-1").disposition,
        AuthFailureDisposition::Duplicate
    );

    let repeated_target = fail(&detector, &scope, 6, "fixture-desk-1");
    assert_eq!(
        repeated_target.volume.unwrap().rule_id,
        AUTH_FAILURE_VOLUME_RULE_ID
    );
    assert_eq!(repeated_target.enumeration, None);
    assert_eq!(detector.stats().targets, 5);

    let new_target = fail(&detector, &scope, 7, "fixture-desk-6");
    assert_eq!(new_target.volume, None);
    let alert = new_target.enumeration.unwrap();
    assert_eq!(alert.rule_id, AUTH_FAILURE_ENUMERATION_RULE_ID);
    assert_eq!(alert.observed_at, clock.now());
    assert_eq!(detector.stats().targets, 0);

    clock.set(64_999);
    assert!(detector.rotate_target_key(next_key).is_err());
    clock.set(65_000);
    assert!(detector.rotate_target_key(next_key).is_ok());
    assert_eq!(
        detector.transaction_id("local matcher fixture"),
        matcher_token
    );
}

#[test]
fn failures_without_a_provisioned_target_never_enter_enumeration() {
    let clock = ManualClock::new();
    let detector = observer(&clock, 2, 8, 8);
    let scope = scope();
    for step in 1..=6 {
        let observation =
            detector.observe_failure(VerifiedAuthFailure::new(&scope, source(), txn(step), None));
        assert_eq!(observation.disposition, AuthFailureDisposition::Recorded);
        assert_eq!(observation.enumeration, None);
        assert_eq!(
            observation.volume.map(|alert| alert.rule_id),
            (step == 6).then_some(AUTH_FAILURE_VOLUME_RULE_ID)
        );
    }
    assert_eq!(detector.stats().targets, 0);
}

#[test]
fn rejects_invalid_observer_capacity_and_unusable_identity_labels() {
    for (groups, transactions, targets) in [
        (0, 1, 1),
        (1, 0, 1),
        (1, 1, 0),
        (MAX_AUTH_FAILURE_GROUPS + 1, 1, 1),
        (1, MAX_AUTH_FAILURE_TRANSACTIONS + 1, 1),
        (1, 1, MAX_AUTH_FAILURE_TARGETS_PER_GROUP + 1),
    ] {
        assert!(AuthFailureObserverConfig::new(groups, transactions, targets).is_err());
    }
    assert!(AuthFailureObserverConfig::new(
        MAX_AUTH_FAILURE_GROUPS,
        MAX_AUTH_FAILURE_TRANSACTIONS,
        MAX_AUTH_FAILURE_TARGETS_PER_GROUP,
    )
    .is_ok());

    for label in ["", "     ", "fixture\u{7f}", &"x".repeat(513)] {
        assert!(AuthFailureScope::new(label, TENANT).is_err());
        assert!(AuthFailureScope::new(LISTENER, label).is_err());
        assert!(AuthFailureTarget::new("fixture-verifier", label).is_none());
    }
}

#[test]
fn idle_maintenance_releases_all_retained_state_at_expiry() {
    let clock = ManualClock::new();
    let detector = observer(&clock, 2, 8, 8);
    let scope = scope();
    fail(&detector, &scope, 1, "fixture-desk");

    clock.set(59_999);
    detector.prune_expired();
    let before = detector.stats();
    assert_eq!(
        (before.groups, before.transactions, before.targets),
        (1, 1, 1)
    );

    clock.set(60_000);
    detector.prune_expired();
    let after = detector.stats();
    assert_eq!((after.groups, after.transactions, after.targets), (0, 0, 0));
    assert_eq!(after.recorded, 1);
}

#[test]
fn a_late_clock_sample_does_not_rewind_credit_or_alert_time() {
    let clock = ManualClock::new();
    let detector = observer(&clock, 2, 8, 8);
    let scope = scope();
    clock.set(10_000);
    let watermark = clock.now();
    assert_eq!(fail(&detector, &scope, 1, "fixture-desk").volume, None);
    clock.set(0);
    for step in 2..=5 {
        assert_eq!(fail(&detector, &scope, step, "fixture-desk").volume, None);
    }
    clock.set(9_999);
    let alert = fail(&detector, &scope, 6, "fixture-desk").volume.unwrap();
    assert_eq!(alert.rule_id, AUTH_FAILURE_VOLUME_RULE_ID);
    assert_eq!(alert.observed_at, watermark);
}
