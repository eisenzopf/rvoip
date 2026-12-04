use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvoip_sip_policy::{
    baseline, Action, AuthorizationContext, Clock, ConcurrencyDenied, ConcurrencyLimiter,
    DecisionReason, RateDecision, RateLimit, RateLimiter, RateLimiterConfig, ResolvedRoute,
    RouteAccess, RouteFacts, RouteOperation, RoutePermission, VerifiedPrincipal,
    MAX_PRINCIPAL_COMPONENT_BYTES,
};

#[derive(Clone)]
struct FakeClock {
    origin: Instant,
    elapsed_ns: Arc<AtomicU64>,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            elapsed_ns: Arc::new(AtomicU64::new(0)),
        }
    }

    fn advance(&self, elapsed: Duration) {
        self.elapsed_ns
            .fetch_add(elapsed.as_nanos().try_into().unwrap(), Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.origin + Duration::from_nanos(self.elapsed_ns.load(Ordering::SeqCst))
    }
}

fn source(last_octet: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(192, 0, 2, last_octet))
}

fn principal<'a>(tenant: &'a str, subject: &'a str) -> VerifiedPrincipal<'a> {
    VerifiedPrincipal::new("fixture-issuer", tenant, subject)
}

const SECOND: Duration = Duration::from_secs(1);
const NANOSECOND: Duration = Duration::from_nanos(1);

fn rate_limiter(
    clock: &FakeClock,
    max_keys: usize,
    idle: Duration,
    aggregate: RateLimit,
    per_key: RateLimit,
) -> RateLimiter {
    let config = RateLimiterConfig::new(aggregate, per_key, max_keys, idle).unwrap();
    RateLimiter::new(config, clock.clone())
}

#[test]
fn a_full_key_table_uses_only_the_remaining_aggregate_budget() {
    use RateDecision::{AggregateLimited, Allowed, AllowedAggregateFallback, KeyLimited};

    let clock = FakeClock::new();
    let aggregate = RateLimit::new(4, SECOND, 3).unwrap();
    let per_key = RateLimit::new(1, SECOND, 1).unwrap();
    let limiter = rate_limiter(&clock, 1, Duration::from_secs(60), aggregate, per_key);
    let first_peer = SocketAddr::new(source(1), 5060);
    let other_port = SocketAddr::new(source(1), 5070);
    let mapped = SocketAddr::new(Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped().into(), 5080);
    assert_eq!(limiter.check_source(first_peer.ip()), Allowed);
    assert_eq!(limiter.check_source(other_port.ip()), KeyLimited);
    assert_eq!(limiter.check_source(mapped.ip()), KeyLimited);
    assert_eq!(
        limiter.check_principal(principal("fixture-tenant", "fixture-trunk")),
        AllowedAggregateFallback
    );
    assert_eq!(limiter.check_source(source(2)), AllowedAggregateFallback);
    assert_eq!(limiter.check_source(source(3)), AggregateLimited);
    let stats = limiter.stats();
    assert_eq!(stats.tracked_keys, 1);
    assert_eq!(stats.saturation_count, 3);

    clock.advance(Duration::from_millis(250) - NANOSECOND);
    assert_eq!(limiter.check_source(source(3)), AggregateLimited);
    clock.advance(NANOSECOND);
    assert_eq!(limiter.check_source(source(3)), AllowedAggregateFallback);
    assert_eq!(limiter.check_source(source(4)), AggregateLimited);
    let stats = limiter.stats();
    assert_eq!(stats.tracked_keys, 1);
    assert_eq!(stats.saturation_count, 6);
}

#[test]
fn aggregate_only_configuration_tracks_no_keys_and_still_sheds() {
    use RateDecision::{AggregateLimited, AllowedAggregateFallback, InvalidPrincipal};

    let clock = FakeClock::new();
    let budget = RateLimit::new(1, SECOND, 1).unwrap();
    let limiter = rate_limiter(&clock, 0, 10 * SECOND, budget, budget);
    let incomplete = VerifiedPrincipal::new("fixture-issuer", "", "fixture-trunk");
    assert_eq!(limiter.check_principal(incomplete), InvalidPrincipal);
    assert_eq!(limiter.stats().saturation_count, 0);
    assert_eq!(limiter.check_source(source(1)), AllowedAggregateFallback);
    assert_eq!(
        limiter.check_principal(principal("fixture-tenant", "fixture-trunk")),
        AggregateLimited
    );
    clock.advance(SECOND);
    assert_eq!(
        limiter.check_principal(principal("fixture-tenant", "fixture-trunk")),
        AllowedAggregateFallback
    );
    let stats = limiter.stats();
    assert_eq!(stats.tracked_keys, 0);
    assert_eq!(stats.saturation_count, 3);
}

#[test]
fn expired_keys_are_reclaimed_only_when_idle_and_fully_refilled() {
    use RateDecision::{Allowed, AllowedAggregateFallback};

    let clock = FakeClock::new();
    let aggregate = RateLimit::new(20, SECOND, 20).unwrap();
    let per_key = RateLimit::new(1, SECOND, 2).unwrap();
    let idle = Duration::from_millis(100);
    let limiter = rate_limiter(&clock, 1, idle, aggregate, per_key);
    let verified = principal("fixture-tenant", "fixture-trunk");
    assert_eq!(limiter.check_source(source(1)), Allowed);
    assert_eq!(limiter.check_source(source(1)), Allowed);
    clock.advance(idle);
    assert_eq!(limiter.stats().tracked_keys, 1);
    assert_eq!(limiter.check_principal(verified), AllowedAggregateFallback);
    clock.advance(2 * SECOND - idle - NANOSECOND);
    assert_eq!(limiter.stats().tracked_keys, 1);
    clock.advance(NANOSECOND);
    assert_eq!(limiter.stats().tracked_keys, 0);
    assert_eq!(limiter.check_principal(verified), Allowed);
    assert_eq!(limiter.stats().tracked_keys, 1);

    let longer_idle = 3 * SECOND;
    let limiter = rate_limiter(&clock, 1, longer_idle, aggregate, per_key);
    assert_eq!(limiter.check_principal(verified), Allowed);
    clock.advance(longer_idle - NANOSECOND);
    assert_eq!(limiter.stats().tracked_keys, 1);
    clock.advance(NANOSECOND);
    assert_eq!(limiter.stats().tracked_keys, 0);
    assert_eq!(limiter.check_source(source(2)), Allowed);
    assert_eq!(limiter.stats().tracked_keys, 1);
}

#[test]
fn principal_buckets_use_issuer_tenant_and_subject_and_reject_incomplete_facts() {
    use RateDecision::{AggregateLimited, Allowed, InvalidPrincipal, KeyLimited};

    let clock = FakeClock::new();
    let aggregate = RateLimit::new(4, SECOND, 4).unwrap();
    let per_key = RateLimit::new(2, SECOND, 1).unwrap();
    let limiter = rate_limiter(&clock, 4, 60 * SECOND, aggregate, per_key);
    let original = principal("tenant-a", "fixture-trunk");
    let alternatives = [
        principal("tenant-b", "fixture-trunk"),
        principal("tenant-a", "fixture-neighbor"),
        VerifiedPrincipal::new("other-issuer", "tenant-a", "fixture-trunk"),
    ];
    let oversized = "x".repeat(MAX_PRINCIPAL_COMPONENT_BYTES + 1);
    for principal in [
        VerifiedPrincipal::new("fixture-issuer", "", "fixture-trunk"),
        VerifiedPrincipal::new(&oversized, "tenant-a", "fixture-trunk"),
        VerifiedPrincipal::new("fixture-issuer", &oversized, "fixture-trunk"),
        VerifiedPrincipal::new("fixture-issuer", "tenant-a", &oversized),
    ] {
        assert_eq!(limiter.check_principal(principal), InvalidPrincipal);
    }
    assert_eq!(limiter.stats().tracked_keys, 0);
    assert_eq!(limiter.stats().saturation_count, 0);
    assert_eq!(limiter.check_principal(original), Allowed);
    assert_eq!(limiter.check_principal(original), KeyLimited);
    for key in alternatives {
        assert_eq!(limiter.check_principal(key), Allowed);
    }
    assert_eq!(limiter.stats().tracked_keys, 4);
    assert_eq!(limiter.check_source(source(5)), AggregateLimited);

    clock.advance(Duration::from_millis(500) - NANOSECOND);
    assert_eq!(limiter.check_principal(original), KeyLimited);
    clock.advance(NANOSECOND);
    assert_eq!(limiter.check_principal(original), Allowed);
}

#[test]
fn concurrent_reservations_obey_global_and_principal_caps() {
    const PRINCIPALS: [&str; 6] = ["a", "b", "c", "d", "e", "f"];
    const CALLERS: usize = 2 * PRINCIPALS.len();
    const GLOBAL_LIMIT: usize = 3;

    let limiter = ConcurrencyLimiter::new(GLOBAL_LIMIT, 1).unwrap();
    let start = Barrier::new(CALLERS + 1);
    let attempts = thread::scope(|scope| {
        let limiter = &limiter;
        let start = &start;
        let callers: Vec<_> = (0..CALLERS)
            .map(|index| {
                scope.spawn(move || {
                    let subject = PRINCIPALS[index % PRINCIPALS.len()];
                    start.wait();
                    (
                        subject,
                        limiter.try_reserve(principal("fixture-tenant", subject)),
                    )
                })
            })
            .collect();
        start.wait();
        callers
            .into_iter()
            .map(|caller| caller.join().unwrap())
            .collect::<Vec<_>>()
    });
    // Returned permits stay alive across the joined wave of contenders.
    let successful: Vec<_> = attempts
        .iter()
        .filter_map(|(subject, result)| result.as_ref().ok().map(|_| *subject))
        .collect();
    let unique: BTreeSet<_> = successful.iter().copied().collect();
    assert_eq!(successful.len(), GLOBAL_LIMIT);
    assert_eq!(unique.len(), GLOBAL_LIMIT);
    assert_eq!(limiter.in_flight(), GLOBAL_LIMIT);
    assert_eq!(limiter.stats().tracked_principals, GLOBAL_LIMIT);
    assert!(matches!(
        limiter.try_reserve(principal("other-tenant", "new-trunk")),
        Err(ConcurrencyDenied::GlobalLimit)
    ));

    drop(attempts);
    assert_eq!(limiter.in_flight(), 0);
    assert_eq!(limiter.stats().tracked_principals, 0);
    let permit = limiter
        .try_reserve(principal("fixture-tenant", "a"))
        .unwrap();
    assert!(matches!(
        limiter.try_reserve(principal("fixture-tenant", "a")),
        Err(ConcurrencyDenied::PrincipalLimit)
    ));
    let other_tenant = limiter.try_reserve(principal("other-tenant", "a")).unwrap();
    assert_eq!(limiter.in_flight(), 2);
    let before_invalid = limiter.stats();
    let oversized = "x".repeat(MAX_PRINCIPAL_COMPONENT_BYTES + 1);
    for principal in [
        VerifiedPrincipal::new("fixture-issuer", "", "a"),
        VerifiedPrincipal::new("fixture-issuer", "fixture-tenant", &oversized),
    ] {
        assert!(matches!(
            limiter.try_reserve(principal),
            Err(ConcurrencyDenied::InvalidPrincipal)
        ));
    }
    assert_eq!(limiter.stats(), before_invalid);
    drop((permit, other_tenant));
    assert_eq!(limiter.in_flight(), 0);
}

#[test]
fn timeout_cancel_and_final_rejection_release_one_shared_reservation() {
    let limiter = ConcurrencyLimiter::new(2, 1).unwrap();
    let verified = principal("fixture-tenant", "fixture-trunk");
    let finishing = Arc::new(limiter.try_reserve(verified).unwrap());
    let established = limiter
        .try_reserve(principal("fixture-tenant", "neighbor"))
        .unwrap();
    let start = Barrier::new(4);
    let releases = thread::scope(|scope| {
        let callbacks = ["timeout", "cancellation", "final rejection"].map(|cause| {
            let (permit, start) = (Arc::clone(&finishing), &start);
            scope.spawn(move || {
                start.wait();
                (cause, permit.release())
            })
        });
        start.wait();
        callbacks.map(|callback| callback.join().unwrap())
    });
    assert_eq!(
        releases.iter().filter(|(_, released)| *released).count(),
        1,
        "{releases:?}"
    );
    assert_eq!(limiter.in_flight(), 1);

    let replacement = limiter.try_reserve(verified).unwrap();
    assert!(!finishing.release());
    drop(finishing);
    assert_eq!(limiter.in_flight(), 2);
    assert!(matches!(
        limiter.try_reserve(principal("fixture-tenant", "another")),
        Err(ConcurrencyDenied::GlobalLimit)
    ));

    drop(replacement);
    assert_eq!(limiter.in_flight(), 1);
    assert!(matches!(
        limiter.try_reserve(principal("fixture-tenant", "neighbor")),
        Err(ConcurrencyDenied::PrincipalLimit)
    ));
    drop(established);
    assert_eq!(limiter.in_flight(), 0);
    let recovered = limiter.try_reserve(verified).unwrap();
    assert!(recovered.release());
    assert_eq!(limiter.in_flight(), 0);
}

#[test]
fn resource_configs_validate_positive_rates_and_explicit_caps() {
    assert!(RateLimit::new(0, SECOND, 1).is_err());
    assert!(RateLimit::new(1, Duration::ZERO, 1).is_err());
    assert!(RateLimit::new(1, SECOND, 0).is_err());
    let budget = RateLimit::new(1, SECOND, 1).unwrap();
    assert!(RateLimiterConfig::new(budget, budget, 1, Duration::ZERO).is_err());
    assert!(RateLimiterConfig::new(budget, budget, 65_536, SECOND).is_ok());
    assert!(RateLimiterConfig::new(budget, budget, 65_537, SECOND).is_err());
    assert!(ConcurrencyLimiter::new(0, 0).is_err());
    assert!(ConcurrencyLimiter::new(1, 0).is_err());
    assert!(ConcurrencyLimiter::new(1, 2).is_err());
    assert!(ConcurrencyLimiter::new(65_537, 1).is_err());
}

#[test]
fn a_delayed_clock_sample_cannot_rewind_credit_or_key_expiry() {
    let clock = FakeClock::new();
    let paused_clock = clock.clone();
    let armed = Arc::new(AtomicBool::new(false));
    let pause_next = Arc::clone(&armed);
    let (sampled, wait_for_sample) = mpsc::channel();
    let (resume, wait_for_resume) = mpsc::channel();
    let wait_for_resume = Mutex::new(wait_for_resume);
    let config = RateLimiterConfig::new(
        RateLimit::new(20, SECOND, 20).unwrap(),
        RateLimit::new(2, SECOND, 1).unwrap(),
        1,
        SECOND,
    )
    .unwrap();
    let limiter = RateLimiter::new(config, move || {
        let sample = paused_clock.now();
        if pause_next.swap(false, Ordering::SeqCst) {
            sampled.send(()).unwrap();
            wait_for_resume
                .lock()
                .unwrap()
                .recv_timeout(SECOND)
                .unwrap();
        }
        sample
    });

    let key = source(8);
    assert_eq!(limiter.check_source(key), RateDecision::Allowed);
    clock.advance(Duration::from_millis(250));
    armed.store(true, Ordering::SeqCst);
    let (stale, fresh) = thread::scope(|scope| {
        let delayed = scope.spawn(|| limiter.check_source(key));
        wait_for_sample.recv_timeout(SECOND).unwrap();
        clock.advance(Duration::from_millis(250));
        let (fresh_done, fresh_wait) = mpsc::channel();
        let limiter = &limiter;
        let current = scope.spawn(move || {
            let result = limiter.check_source(key);
            fresh_done.send(()).unwrap();
            result
        });
        // Commit the newer sample while the older caller still holds its captured time.
        let sampled_out_of_order = fresh_wait.recv_timeout(Duration::from_millis(500));
        resume.send(()).unwrap();
        sampled_out_of_order.expect("fresh sample committed while the older sample was paused");
        (delayed.join().unwrap(), current.join().unwrap())
    });
    assert_eq!(stale, RateDecision::KeyLimited);
    assert_eq!(fresh, RateDecision::Allowed);

    clock.advance(Duration::from_millis(250));
    assert_eq!(limiter.check_source(key), RateDecision::KeyLimited);
    clock.advance(Duration::from_millis(750) - NANOSECOND);
    assert_eq!(limiter.stats().tracked_keys, 1);
    clock.advance(Duration::from_millis(250) + NANOSECOND);
    assert_eq!(limiter.stats().tracked_keys, 0);
}

#[test]
fn principal_accounting_remains_until_its_last_live_permit() {
    let limiter = ConcurrencyLimiter::new(3, 2).unwrap();
    let boundary_subject = "x".repeat(MAX_PRINCIPAL_COMPONENT_BYTES);
    let verified = principal("fixture-tenant", &boundary_subject);
    let first = limiter.try_reserve(verified).unwrap();
    let second = limiter.try_reserve(verified).unwrap();
    let other = limiter
        .try_reserve(principal("fixture-tenant", "neighbor"))
        .unwrap();
    let full = limiter.stats();
    assert_eq!((full.in_flight, full.tracked_principals), (3, 2));
    assert!(first.release());
    let still_active = limiter.stats();
    assert_eq!(
        (still_active.in_flight, still_active.tracked_principals),
        (2, 2)
    );
    drop(second);
    let last = limiter.stats();
    assert_eq!((last.in_flight, last.tracked_principals), (1, 1));
    drop(other);
    let empty = limiter.stats();
    assert_eq!((empty.in_flight, empty.tracked_principals), (0, 0));
}

#[test]
fn equal_volume_recovery_and_destination_shift_preserve_independent_rate_and_route_outcomes() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Destination {
        Published,
        GrantedRelay,
        UngrantedRelay,
    }

    use Destination::{GrantedRelay, Published, UngrantedRelay};

    let clock = FakeClock::new();
    let burst = RateLimit::new(8, SECOND, 8).unwrap();
    let source_budget = rate_limiter(&clock, 2, 60 * SECOND, burst, burst);
    let trunk_budget = rate_limiter(&clock, 1, 60 * SECOND, burst, burst);
    let authorization = baseline::route_permissions(1).unwrap();

    let tenant = "fixture-tenant";
    let trunk = principal(tenant, "recovered-trunk");
    let verified = AuthorizationContext::new(Some(trunk));
    let published = ResolvedRoute::new(
        tenant,
        "published-inbound",
        RouteOperation::Inbound,
        RouteAccess::Public,
    );
    let granted = ResolvedRoute::new(
        tenant,
        "approved-relay",
        RouteOperation::Relay,
        RouteAccess::Protected,
    );
    let ungranted = ResolvedRoute::new(
        tenant,
        "unapproved-relay",
        RouteOperation::Relay,
        RouteAccess::Protected,
    );
    let grant = RoutePermission::new(trunk, granted);

    let recovery = [
        Published,
        Published,
        Published,
        Published,
        Published,
        Published,
        GrantedRelay,
        GrantedRelay,
    ];
    let shifted = [
        Published,
        Published,
        UngrantedRelay,
        GrantedRelay,
        UngrantedRelay,
        UngrantedRelay,
        GrantedRelay,
        UngrantedRelay,
    ];
    let shifted_deliveries = [Published, Published, GrantedRelay, GrantedRelay];

    for (peer, attempts, expected_offered, expected_denied, expected_deliveries) in [
        (source(1), recovery, (6, 2), 0, recovery.as_slice()),
        (source(2), shifted, (2, 6), 4, shifted_deliveries.as_slice()),
    ] {
        let mut public = 0;
        let mut protected = 0;
        let mut denied = 0;
        let mut downstream = Vec::new();
        for destination in attempts {
            assert_eq!(source_budget.check_source(peer), RateDecision::Allowed);
            assert_eq!(trunk_budget.check_principal(trunk), RateDecision::Allowed);

            let (route, permission, operation, expected_reason) = match destination {
                Published => {
                    public += 1;
                    (
                        published,
                        None,
                        RouteOperation::Inbound,
                        DecisionReason::PublicInbound,
                    )
                }
                GrantedRelay => {
                    protected += 1;
                    (
                        granted,
                        Some(grant),
                        RouteOperation::Relay,
                        DecisionReason::PermissionGranted,
                    )
                }
                UngrantedRelay => {
                    protected += 1;
                    (
                        ungranted,
                        Some(grant),
                        RouteOperation::Relay,
                        DecisionReason::PermissionMismatch,
                    )
                }
            };
            let decision = authorization.begin_request().authorize_operations(
                &verified,
                &RouteFacts::new(Some(route), permission),
                &[operation],
            );
            assert_eq!(decision.reason, expected_reason);
            if decision.action == Action::Continue {
                downstream.push(destination);
            } else {
                assert_eq!(decision.action, Action::Deny);
                denied += 1;
            }
        }
        assert_eq!((public, protected), expected_offered);
        assert_eq!(public + protected, 8);
        assert_eq!(denied, expected_denied);
        assert_eq!(downstream.as_slice(), expected_deliveries);
        assert_eq!(
            source_budget.check_source(peer),
            RateDecision::AggregateLimited
        );
        assert_eq!(
            trunk_budget.check_principal(trunk),
            RateDecision::AggregateLimited
        );
        clock.advance(SECOND);
    }

    assert_eq!(source_budget.stats().tracked_keys, 2);
    assert_eq!(trunk_budget.stats().tracked_keys, 1);
}
