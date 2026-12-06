//! Contract checks for the bounded, redacted policy observation queue.

use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvoip_sip_core::{parse_message, Message, Method};
use rvoip_sip_policy::baseline;
use rvoip_sip_policy::telemetry::{
    SamplingRate, TelemetryAuthOutcome, TelemetryConcurrencyOutcome, TelemetryConfig,
    TelemetryMethod, TelemetryOutcome, TelemetryReceiver, TelemetrySink, TelemetryStage,
    TelemetryTransport, MAX_TELEMETRY_IDENTITY_BYTES, MAX_TELEMETRY_QUEUE_CAPACITY,
    MAX_TELEMETRY_SCOPES, TELEMETRY_SCHEMA_VERSION,
};
use rvoip_sip_policy::{
    Action, AuthorizationContext, Clock, Decision, IngressContext, Mode, PolicyEngine, PolicyPack,
    ResolvedRoute, RouteAccess, RouteFacts, RouteOperation, RoutePermission, Rule, RuleCondition,
    Stage, TransactionMatch, VerifiedPrincipal,
};

const SOURCE: &str = "192.0.2.109";
const TENANT: &str = "private-tenant-fixture-domain";
const OTHER_TENANT: &str = "different-private-tenant-domain";
const LISTENER: &str = "private-listener-fixture";
const PRODUCT: &str = "fixture-private-ua";
const RULE: &str = "private-rule-label";
const PHONE: &str = "+12025550131";
const PRINCIPAL: &str = "private-subject-fixture";
const PASSWORD: &str = "private-secret-fixture";
const BODY: &str = "private-sdp-fixture";
const CALL_ID: &str = "private-callid-fixture";
const SEED: u64 = 0x1539_5a21;

#[derive(Clone)]
struct ManualClock {
    origin: Instant,
    offset_ms: Arc<AtomicU64>,
}

impl ManualClock {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            offset_ms: Arc::new(AtomicU64::default()),
        }
    }

    fn set(&self, offset_ms: u64) {
        self.offset_ms.store(offset_ms, Ordering::Relaxed);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.origin + Duration::from_millis(self.offset_ms.load(Ordering::Relaxed))
    }
}

fn source() -> IpAddr {
    SOURCE.parse().unwrap()
}

fn fixture_request() -> Message {
    parse_message(
        format!(
            "OPTIONS sip:{PHONE}@example.invalid SIP/2.0\r\n\
             Via: SIP/2.0/UDP {SOURCE}:5060;branch=z9hG4bK-privacy\r\n\
             From: <sip:{PHONE}@example.invalid>;tag=privacy\r\n\
             To: <sip:callee@example.invalid>\r\n\
             Call-ID: {CALL_ID}@example.invalid\r\n\
             CSeq: 1 OPTIONS\r\n\
             Max-Forwards: 70\r\n\
             User-Agent: {PRODUCT}/1.0\r\n\
             Authorization: Bearer {PASSWORD}\r\n\
             X-Test-Privacy: raw-private-extension\r\n\
             Content-Type: application/sdp\r\n\
             Content-Length: {}\r\n\r\n{BODY}",
            BODY.len(),
        )
        .as_bytes(),
    )
    .unwrap()
}

fn screen(mode: Mode) -> Decision {
    let policy = PolicyEngine::default();
    policy
        .reload(
            PolicyPack::single(
                3,
                Rule::new(
                    RULE,
                    Stage::Ingress,
                    RuleCondition::UserAgentProduct {
                        product: PRODUCT.into(),
                        version: None,
                    },
                ),
            ),
            mode,
        )
        .unwrap();
    policy.screen_message(
        &fixture_request(),
        &IngressContext::new(LISTENER, "192.0.2.109:5060".parse().unwrap()),
    )
}

fn channel(
    clock: &ManualClock,
    capacity: usize,
    sampling: SamplingRate,
    key: Option<(u64, [u8; 32])>,
) -> (TelemetrySink, TelemetryReceiver) {
    let config = TelemetryConfig::new(capacity, sampling)
        .unwrap()
        .with_sampling_seed(SEED);
    let config = match key {
        Some((epoch, key)) => config.with_key(epoch, key),
        None => config,
    };
    let wall_start: SystemTime = UNIX_EPOCH + Duration::from_secs(1_760_000_000);
    TelemetrySink::channel_with_clock(config, wall_start, clock.clone())
}

fn protected_route(tenant: &str) -> ResolvedRoute<'_> {
    ResolvedRoute::new(tenant, PHONE, RouteOperation::Relay, RouteAccess::Protected)
}

fn forbidden(output: &str) {
    for (field, canary) in [
        ("tenant", TENANT),
        ("tenant", OTHER_TENANT),
        ("listener", LISTENER),
        ("rule", RULE),
        ("user agent", PRODUCT),
        ("source", SOURCE),
        ("destination", PHONE),
        ("principal", PRINCIPAL),
        ("authorization", PASSWORD),
        ("body", BODY),
        ("call ID", CALL_ID),
        ("extension header", "raw-private-extension"),
        ("extension method", "X-Private-Method"),
    ] {
        assert!(!output.contains(canary), "{field} leaked from telemetry");
    }
}

#[test]
fn concurrent_producers_reconcile_when_queue_is_full_and_then_disconnected() {
    let clock = ManualClock::new();
    let (sink, receiver) = channel(&clock, 3, SamplingRate::new(1, 1).unwrap(), None);
    let scope = sink.scope(11).unwrap();
    let matched = screen(Mode::Enforce);
    assert_eq!(matched.action, Action::Discard);
    let scope = &scope;
    let matched = &matched;

    std::thread::scope(|threads| {
        for _ in 0..4 {
            threads.spawn(move || {
                for _ in 0..32 {
                    scope.record_ingress(
                        &Method::Options,
                        TelemetryTransport::Udp,
                        source(),
                        matched,
                    );
                }
            });
        }
    });
    let full = sink.stats();
    assert_eq!(full.offered, 128);
    assert_eq!(full.sampled, 128);
    assert_eq!(full.not_sampled, 0);
    assert_eq!(full.enqueued, 3);
    assert_eq!(full.dropped_full, 125);
    assert_eq!(full.dropped_disconnected, 0);
    for _ in 0..3 {
        assert!(receiver.try_recv().is_ok());
    }
    assert!(receiver.try_recv().is_err());

    scope.record_ingress(&Method::Options, TelemetryTransport::Udp, source(), matched);
    assert!(
        receiver.try_recv().is_ok(),
        "collector resumed after pressure"
    );
    drop(receiver);
    let allow = screen(Mode::Disabled);
    assert_eq!(allow.action, Action::Continue);
    scope.record_ingress(&Method::Options, TelemetryTransport::Udp, source(), &allow);
    let final_stats = sink.stats();
    assert_eq!(final_stats.offered, 130);
    assert_eq!(final_stats.sampled, 130);
    assert_eq!(final_stats.enqueued, 4);
    assert_eq!(final_stats.dropped_full, 125);
    assert_eq!(final_stats.dropped_disconnected, 1);
    assert_eq!(
        final_stats.offered,
        final_stats.sampled + final_stats.not_sampled
    );
    assert_eq!(
        final_stats.sampled,
        final_stats.enqueued + final_stats.dropped_full + final_stats.dropped_disconnected,
    );
    assert_eq!(
        final_stats.count(TelemetryStage::Ingress, TelemetryOutcome::Discard),
        129
    );
    assert_eq!(
        final_stats.count(TelemetryStage::Ingress, TelemetryOutcome::Continue),
        1
    );
    let local = scope.stats();
    assert_eq!(local.offered, final_stats.offered);
    assert_eq!(local.dropped_full, final_stats.dropped_full);
    assert_eq!(local.dropped_disconnected, final_stats.dropped_disconnected);
}

#[test]
fn injected_clock_and_seed_replay_samples_and_zero_rate_still_counts_every_verdict() {
    let run = |sampling| {
        let clock = ManualClock::new();
        let (sink, receiver) = channel(&clock, 128, sampling, None);
        let scope = sink.scope(23).unwrap();
        let matched = screen(Mode::Observe);
        assert_eq!(matched.action, Action::Continue);
        assert_eq!(matched.would_action, Some(Action::Discard));
        for ordinal in 0..128 {
            clock.set(ordinal * 60_000);
            scope.record_ingress(
                &Method::Options,
                TelemetryTransport::Tcp,
                source(),
                &matched,
            );
        }
        let mut retained = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            retained.push(serde_json::to_value(&event).unwrap());
        }
        let totals = sink.stats();
        assert_eq!(totals.schema_version, TELEMETRY_SCHEMA_VERSION);
        assert_eq!(totals.offered, 128);
        assert_eq!(
            totals.would_count(TelemetryStage::Ingress, Action::Discard),
            128
        );
        assert_eq!(totals.enqueued, retained.len() as u64);
        assert_eq!(totals.enqueued, totals.sampled);
        assert_eq!(totals.offered, totals.sampled + totals.not_sampled);
        assert_eq!(totals.dropped_full, 0);
        assert_eq!(totals.dropped_disconnected, 0);
        retained
    };
    let sampling = SamplingRate::new(1, 4).unwrap();
    let first = run(sampling);
    let second = run(sampling);
    assert!((1..128).contains(&first.len()));
    assert_eq!(first, second);
    let timestamps: Vec<_> = first
        .iter()
        .map(|event| event["unix_time_ms"].as_u64().unwrap())
        .collect();
    assert!(timestamps.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(timestamps.iter().all(|sampled| {
        let elapsed = sampled.checked_sub(1_760_000_000_000).unwrap();
        elapsed <= 127 * 60_000 && elapsed % 60_000 == 0
    }));
    assert!(run(SamplingRate::new(0, 1).unwrap()).is_empty());
}

#[test]
fn exported_details_drop_all_untrusted_fields_and_keep_route_outcomes() {
    let clock = ManualClock::new();
    let (sink, receiver) = channel(
        &clock,
        16,
        SamplingRate::new(1, 1).unwrap(),
        Some((3, rand::random())),
    );
    let scope = sink.tenant_scope(19, TENANT).unwrap();
    let screened = screen(Mode::Observe);
    assert_eq!(screened.action, Action::Continue);
    assert_eq!(screened.would_action, Some(Action::Discard));
    assert_eq!(screened.rule_id.as_deref(), Some(RULE));
    scope.record_ingress(
        &Method::Extension("X-Private-Method".repeat(512)),
        TelemetryTransport::Udp,
        source(),
        &screened,
    );
    let authorization = baseline::route_permissions(9).unwrap();
    let principal = VerifiedPrincipal::new("fixture-issuer", TENANT, PRINCIPAL);
    let context = AuthorizationContext::new(Some(principal));
    let route = protected_route(TENANT);
    let allowed = RouteFacts::new(Some(route), Some(RoutePermission::new(principal, route)));
    let denied = RouteFacts::new(Some(route), None);
    for (facts, expected) in [(allowed, Action::Continue), (denied, Action::Deny)] {
        let decision = authorization.authorize(&context, &facts);
        assert_eq!(decision.action, expected);
        scope.record_authorization(
            &Method::Invite,
            TelemetryTransport::Udp,
            Some(source()),
            &facts,
            &decision,
        );
        assert_eq!(authorization.authorize(&context, &facts).action, expected);
    }
    for outcome in [
        TelemetryAuthOutcome::InitialChallenge,
        TelemetryAuthOutcome::VerifiedFailure,
        TelemetryAuthOutcome::Authenticated,
    ] {
        scope.record_authentication(
            &Method::Register,
            TelemetryTransport::Tls,
            source(),
            outcome,
        );
    }

    let mut details = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.len() <= 1_024, "exported detail should remain bounded");
        forbidden(&json);
        forbidden(&format!("{event:?}"));
        details.push(event);
    }
    assert_eq!(details.len(), 6);
    let ingress = &details[0];
    assert_eq!(ingress.schema_version, TELEMETRY_SCHEMA_VERSION);
    assert_eq!(ingress.listener, 19);
    assert_eq!(ingress.method, Some(TelemetryMethod::Other));
    assert_eq!(ingress.stage, TelemetryStage::Ingress);
    assert_eq!(ingress.outcome, TelemetryOutcome::Continue);
    assert_eq!(ingress.mode, Some(Mode::Observe));
    assert_eq!(ingress.would_action, Some(Action::Discard));
    assert_eq!(ingress.rule_id, None);
    assert_eq!(ingress.revision, Some(3));
    assert_eq!(details[1].outcome, TelemetryOutcome::Continue);
    assert_eq!(details[2].outcome, TelemetryOutcome::Deny);
    assert_eq!(details[3].outcome, TelemetryOutcome::InitialChallenge);
    assert_eq!(details[4].outcome, TelemetryOutcome::VerifiedFailure);
    assert_eq!(details[5].outcome, TelemetryOutcome::Authenticated);
    forbidden(&format!("{sink:?}{scope:?}"));
    let stats = scope.stats();
    assert_eq!((stats.offered, stats.enqueued), (6, 6));
    for (stage, outcome) in [
        (TelemetryStage::Ingress, TelemetryOutcome::Continue),
        (TelemetryStage::Authorization, TelemetryOutcome::Continue),
        (TelemetryStage::Authorization, TelemetryOutcome::Deny),
        (
            TelemetryStage::Authentication,
            TelemetryOutcome::InitialChallenge,
        ),
        (
            TelemetryStage::Authentication,
            TelemetryOutcome::VerifiedFailure,
        ),
        (
            TelemetryStage::Authentication,
            TelemetryOutcome::Authenticated,
        ),
    ] {
        assert_eq!(stats.count(stage, outcome), 1);
    }
}

#[test]
fn rotating_keys_cannot_join_tenants_or_unscoped_or_previous_events() {
    let clock = ManualClock::new();
    let key = rand::random();
    let (sink, receiver) = channel(&clock, 16, SamplingRate::new(1, 1).unwrap(), Some((3, key)));
    let a = sink.tenant_scope(41, TENANT).unwrap();
    let same_scope = sink.tenant_scope(41, TENANT).unwrap();
    let b = sink.tenant_scope(41, OTHER_TENANT).unwrap();
    let anonymous = sink.scope(41).unwrap();
    let screened = screen(Mode::Enforce);
    let mut records = Vec::new();
    for scope in [&a, &same_scope, &b, &anonymous] {
        scope.record_ingress(
            &Method::Options,
            TelemetryTransport::Udp,
            source(),
            &screened,
        );
        records.push(receiver.try_recv().unwrap());
    }
    assert_eq!(records[0].tenant, records[1].tenant);
    assert_eq!(records[0].source, records[1].source);
    assert!(records[0].tenant.is_some());
    assert!(records[0].source.is_some());
    assert_ne!(records[0].tenant, records[2].tenant);
    assert_ne!(records[0].source, records[2].source);
    assert_eq!(records[3].tenant, None);
    assert_eq!(records[3].source, None);
    assert_eq!(records[3].key_epoch, None);
    assert_eq!(
        a.stats().offered,
        2,
        "identical scope registrations share counters"
    );
    assert_eq!(same_scope.stats().offered, 2);
    assert_eq!(b.stats().offered, 1);
    assert_eq!(sink.stats().offered, 4);
    a.record_ingress(
        &Method::Options,
        TelemetryTransport::Udp,
        "::ffff:192.0.2.109".parse().unwrap(),
        &screened,
    );
    assert_eq!(receiver.try_recv().unwrap().source, records[0].source);

    let same_target = |tenant| {
        let authorization = baseline::route_permissions(9).unwrap();
        let facts = RouteFacts::new(Some(protected_route(tenant)), None);
        let decision = authorization.authorize(&AuthorizationContext::new(None), &facts);
        assert_eq!(decision.action, Action::Deny);
        (facts, decision)
    };
    let (tenant_a_route, decision_a) = same_target(TENANT);
    let (tenant_b_route, decision_b) = same_target(OTHER_TENANT);
    for (scope, facts, decision) in [
        (&a, &tenant_a_route, &decision_a),
        (&b, &tenant_b_route, &decision_b),
        (&a, &tenant_b_route, &decision_b),
    ] {
        scope.record_authorization(
            &Method::Invite,
            TelemetryTransport::Udp,
            Some(source()),
            facts,
            decision,
        );
        records.push(receiver.try_recv().unwrap());
    }
    assert!(records[4].destination.is_some());
    assert!(records[5].destination.is_some());
    assert_ne!(records[4].destination, records[5].destination);
    assert_eq!(records[6].destination, None);
    assert_eq!(records[6].route_access, None);
    assert_eq!(records[6].route_operation, None);
    assert_eq!(records[6].rule_id, None);
    assert_eq!(records[6].reason, None);
    assert_eq!(records[6].mode, None);
    assert_eq!(records[6].revision, None);
    assert_eq!(records[6].would_action, None);
    assert_eq!(records[6].outcome, TelemetryOutcome::Deny);

    assert!(sink.rotate_key(3, rand::random()).is_err());
    assert!(sink.rotate_key(2, rand::random()).is_err());
    a.record_authorization(
        &Method::Invite,
        TelemetryTransport::Udp,
        Some(source()),
        &tenant_a_route,
        &decision_a,
    );
    sink.rotate_key(8, key).unwrap();
    assert_eq!(receiver.try_recv().unwrap(), records[4]);
    clock.set(60_000);
    a.record_authorization(
        &Method::Invite,
        TelemetryTransport::Udp,
        Some(source()),
        &tenant_a_route,
        &decision_a,
    );
    let rotated = receiver.try_recv().unwrap();
    assert_eq!(records[4].key_epoch, Some(3));
    assert_eq!(rotated.key_epoch, Some(8));
    assert_eq!(a.cohort().key_epoch, rotated.key_epoch);
    assert_eq!(a.cohort().tenant, rotated.tenant);
    assert_ne!(records[4].tenant, rotated.tenant);
    assert_ne!(records[4].source, rotated.source);
    assert_ne!(records[4].destination, rotated.destination);
    let previous_json = serde_json::to_value(&records[4]).unwrap();
    let rotated_json = serde_json::to_string(&rotated).unwrap();
    for field in ["tenant", "source", "destination"] {
        let previous_identifier = serde_json::to_string(&previous_json[field]).unwrap();
        assert!(!rotated_json.contains(&previous_identifier));
    }
}

#[test]
fn invalid_configuration_or_excess_scope_count_cannot_expand_the_telemetry_state() {
    let all = SamplingRate::new(1, 1).unwrap();
    assert!(SamplingRate::new(1, 0).is_err());
    assert!(SamplingRate::new(2, 1).is_err());
    assert!(TelemetryConfig::new(0, all).is_err());
    assert!(TelemetryConfig::new(MAX_TELEMETRY_QUEUE_CAPACITY + 1, all).is_err());
    assert!(TelemetryConfig::new(MAX_TELEMETRY_QUEUE_CAPACITY, all).is_ok());

    let clock = ManualClock::new();
    let (without_key, _) = channel(&clock, 1, all, None);
    assert!(without_key.tenant_scope(1, TENANT).is_err());
    assert!(without_key.rotate_key(1, rand::random()).is_err());

    let (configured, _) = channel(&clock, 1, all, Some((1, rand::random())));
    assert!(configured.tenant_scope(1, "").is_err());
    assert!(configured
        .tenant_scope(1, "a".repeat(MAX_TELEMETRY_IDENTITY_BYTES + 1))
        .is_err());
    for listener in 0..MAX_TELEMETRY_SCOPES {
        assert!(configured.scope(listener.try_into().unwrap()).is_ok());
    }
    assert!(configured.scope(0).is_ok());
    assert!(configured
        .scope(MAX_TELEMETRY_SCOPES.try_into().unwrap())
        .is_err());
    assert!(configured.tenant_scope(0, TENANT).is_err());
    assert_eq!(configured.stats().offered, 0);
}

#[test]
fn transaction_and_concurrency_aggregates_track_authoritative_classifications() {
    let clock = ManualClock::new();
    let (sink, receiver) = channel(&clock, 8, SamplingRate::new(1, 1).unwrap(), None);
    let scope = sink.scope(97).unwrap();
    for (classification, action, outcome) in [
        (
            TransactionMatch::New,
            Action::Continue,
            TelemetryOutcome::Continue,
        ),
        (
            TransactionMatch::Existing,
            Action::Continue,
            TelemetryOutcome::Continue,
        ),
        (
            TransactionMatch::Retransmission,
            Action::Continue,
            TelemetryOutcome::Continue,
        ),
        (
            TransactionMatch::Unmatched,
            Action::Discard,
            TelemetryOutcome::Discard,
        ),
    ] {
        scope.record_transaction(
            &Method::Invite,
            TelemetryTransport::Tcp,
            Some(source()),
            classification,
            action,
        );
        let event = receiver.try_recv().unwrap();
        assert_eq!(event.stage, TelemetryStage::Transaction);
        assert_eq!(event.transaction, Some(classification));
        assert_eq!(event.outcome, outcome);
        assert_eq!(scope.stats().transaction_count(classification), 1);
    }
    for (reservation, outcome, in_flight) in [
        (
            TelemetryConcurrencyOutcome::Acquired,
            TelemetryOutcome::Acquired,
            1,
        ),
        (
            TelemetryConcurrencyOutcome::Rejected,
            TelemetryOutcome::Rejected,
            1,
        ),
        (
            TelemetryConcurrencyOutcome::Released,
            TelemetryOutcome::Released,
            0,
        ),
    ] {
        scope.record_concurrency(reservation, in_flight);
        let event = receiver.try_recv().unwrap();
        assert_eq!(event.stage, TelemetryStage::Concurrency);
        assert_eq!(event.outcome, outcome);
        assert_eq!(event.concurrency_in_flight, Some(in_flight));
        assert_eq!(scope.stats().count(TelemetryStage::Concurrency, outcome), 1);
    }
    let totals = sink.stats();
    assert_eq!((totals.offered, totals.enqueued), (7, 7));
    assert_eq!(
        totals.count(TelemetryStage::Transaction, TelemetryOutcome::Continue),
        3
    );
    assert_eq!(
        totals.count(TelemetryStage::Transaction, TelemetryOutcome::Discard),
        1
    );
    assert_eq!(
        totals.count(TelemetryStage::Authentication, TelemetryOutcome::Rejected),
        0
    );
}
