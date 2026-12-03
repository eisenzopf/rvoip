use std::io::ErrorKind;
use std::net::UdpSocket;
use std::sync::{mpsc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use rvoip_sip_core::types::Response;
use rvoip_sip_core::{parse_message, Message, StatusCode};
use rvoip_sip_policy::{
    Action, AuthorizationContext, Decision, DecisionReason, IngressContext, Mode, PackError,
    PolicyEngine, PolicyPack, PolicySnapshot, ReloadError, ResolvedRoute, RouteAccess, RouteFacts,
    RouteOperation, RoutePermission, Rule, RuleCondition, Stage, TransactionContext,
    TransactionMatch, VerifiedPrincipal, MAX_LIVE_REVISIONS, SCHEMA_VERSION,
};

const PRODUCT: &str = "fixture-agent";
const LISTENER: &str = "fixture-ingress";

fn options(user_agent: &str) -> Vec<u8> {
    format!(
        concat!(
            "OPTIONS sip:service@example.invalid SIP/2.0\r\n",
            "Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-policy-revision-test\r\n",
            "From: <sip:fixture@example.invalid>;tag=fixture\r\n",
            "To: <sip:service@example.invalid>;tag=fixture-destination\r\n",
            "Call-ID: policy-revision-fixture@example.invalid\r\n",
            "CSeq: 1 OPTIONS\r\n",
            "Max-Forwards: 70\r\n",
            "User-Agent: {}\r\n",
            "Content-Length: 0\r\n\r\n",
        ),
        user_agent,
    )
    .into_bytes()
}

fn policy_pack(revision: u64) -> PolicyPack {
    PolicyPack::new(
        SCHEMA_VERSION,
        revision,
        vec![
            Rule::new(
                format!("screen.fixture-{revision}"),
                Stage::Ingress,
                RuleCondition::UserAgentProduct {
                    product: PRODUCT.to_owned(),
                    version: None,
                },
            ),
            Rule::new(
                format!("route.fixture-{revision}"),
                Stage::Authorization,
                RuleCondition::RequireRoutePermission,
            ),
        ],
    )
}

fn protected_route() -> ResolvedRoute<'static> {
    ResolvedRoute::new(
        "fixture-tenant",
        "fixture-route",
        RouteOperation::Inbound,
        RouteAccess::Protected,
    )
}

fn verified_fixture() -> VerifiedPrincipal<'static> {
    VerifiedPrincipal::new("fixture-issuer", "fixture-tenant", "fixture-subject")
}

fn ingress_context() -> IngressContext<'static> {
    IngressContext::new(LISTENER, "127.0.0.1:5060".parse().unwrap())
}

fn remaining_decisions(snapshot: &PolicySnapshot, ingress: &IngressContext<'_>) -> [Decision; 2] {
    let auth = AuthorizationContext::new(Some(verified_fixture()));
    let route = RouteFacts::new(Some(protected_route()), None);
    [
        snapshot.admit_transaction(&TransactionContext::new(ingress, TransactionMatch::New)),
        snapshot.authorize(&auth, &route),
    ]
}

fn decisions(snapshot: &PolicySnapshot, message: &Message) -> [Decision; 3] {
    let ingress = ingress_context();
    let screened = snapshot.screen_message(message, &ingress);
    let [transaction, authorization] = remaining_decisions(snapshot, &ingress);
    [screened, transaction, authorization]
}

fn assert_policy_decisions(decisions: [Decision; 3], revision: u64, mode: Mode) {
    for (decision, stage, action, reason, rule_id) in [
        (
            &decisions[0],
            Stage::Ingress,
            Action::Discard,
            DecisionReason::UserAgentProduct,
            Some(format!("screen.fixture-{revision}")),
        ),
        (
            &decisions[1],
            Stage::Transaction,
            Action::Continue,
            DecisionReason::NoMatchingRule,
            None,
        ),
        (
            &decisions[2],
            Stage::Authorization,
            Action::Deny,
            DecisionReason::MissingPermission,
            Some(format!("route.fixture-{revision}")),
        ),
    ] {
        assert_eq!(decision.stage, stage);
        assert_eq!(decision.revision, Some(revision));
        assert_eq!(decision.mode, mode);
        if mode == Mode::Disabled {
            assert_eq!(decision.action, Action::Continue);
            assert_eq!(decision.reason, DecisionReason::PolicyDisabled);
            assert_eq!(decision.rule_id, None);
            assert_eq!(decision.would_action, None);
        } else {
            assert_eq!(decision.reason, reason);
            assert_eq!(decision.rule_id.as_deref(), rule_id.as_deref());
            if mode == Mode::Observe {
                assert_eq!(decision.action, Action::Continue);
                assert_eq!(decision.would_action, Some(action));
            } else {
                assert_eq!(decision.action, action);
                assert_eq!(decision.would_action, None);
            }
        }
    }
}

#[test]
fn a_barrier_pins_revision_and_mode_through_reload_and_rollback() {
    let engine = PolicyEngine::compile(policy_pack(1)).unwrap();
    let message = parse_message(&options(PRODUCT)).unwrap();
    let barrier = Barrier::new(2);
    let (ingress_done, ingress_seen) = mpsc::channel();
    let (publication_done, wait_for_publication) = mpsc::channel();

    let (original, observed, reloaded) = thread::scope(|scope| {
        let message = &message;
        let engine_ref = &engine;
        let reader_barrier = &barrier;
        let reader = scope.spawn(move || {
            let ingress = ingress_context();
            let evaluate_during_publication = |held: &PolicySnapshot| {
                let screened = held.screen_message(message, &ingress);
                ingress_done.send(()).unwrap();
                wait_for_publication
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                reader_barrier.wait();
                let [transaction, authorization] = remaining_decisions(held, &ingress);
                [screened, transaction, authorization]
            };
            let original = evaluate_during_publication(&engine_ref.begin_request());
            let reloaded = engine_ref.begin_request();
            let observed = evaluate_during_publication(&reloaded);
            (original, observed, reloaded)
        });
        ingress_seen.recv_timeout(Duration::from_secs(5)).unwrap();
        let publication = engine.reload(policy_pack(2), Mode::Observe);
        publication_done.send(()).unwrap();
        barrier.wait();
        ingress_seen.recv_timeout(Duration::from_secs(5)).unwrap();
        let rollback = engine.rollback();
        publication_done.send(()).unwrap();
        barrier.wait();
        publication.unwrap();
        rollback.unwrap();
        reader.join().unwrap()
    });
    assert_policy_decisions(original, 1, Mode::Enforce);
    assert_policy_decisions(observed, 2, Mode::Observe);
    assert_policy_decisions(
        decisions(&engine.begin_request(), &message),
        1,
        Mode::Observe,
    );
    for stale in [0, 1, 2] {
        assert!(matches!(
            engine.reload(policy_pack(stale), Mode::Enforce),
            Err(ReloadError::NonIncreasingRevision { proposed, highest: 2 }) if proposed == stale
        ));
    }
    assert_eq!(engine.begin_request().mode(), Mode::Observe);
    engine.set_mode(Mode::Disabled).unwrap();
    engine.rollback().unwrap();
    assert_policy_decisions(
        decisions(&engine.begin_request(), &message),
        2,
        Mode::Disabled,
    );
    assert_policy_decisions(decisions(&reloaded, &message), 2, Mode::Observe);
    engine.reload(policy_pack(3), Mode::Enforce).unwrap();
    assert_policy_decisions(
        decisions(&engine.begin_request(), &message),
        3,
        Mode::Enforce,
    );
}

#[test]
fn readers_see_complete_revisions_during_valid_and_invalid_publication() {
    const READERS: usize = 2;
    const ROUNDS: u64 = 20;
    let engine = PolicyEngine::compile(policy_pack(1)).unwrap();
    let message = parse_message(&options(PRODUCT)).unwrap();
    let barrier = Barrier::new(READERS + 1);

    let (updates, observations) = thread::scope(|scope| {
        let readers: Vec<_> = (0..READERS)
            .map(|_| {
                scope.spawn(|| {
                    (0..ROUNDS)
                        .map(|_| {
                            barrier.wait();
                            let held = engine.begin_request();
                            (held.revision(), held.mode(), decisions(&held, &message))
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut updates = Vec::new();
        for round in 0..ROUNDS {
            barrier.wait();
            let candidate_revision = round / 2 + 2;
            let before = engine.begin_request();
            let valid = round % 2 == 0;
            let mode = if candidate_revision % 2 == 0 {
                Mode::Observe
            } else {
                Mode::Enforce
            };
            let candidate = if valid {
                policy_pack(candidate_revision)
            } else {
                PolicyPack::new(SCHEMA_VERSION + 1, u64::MAX, Vec::new())
            };
            let result = engine.reload(candidate, mode);
            let after = engine.begin_request();
            updates.push((
                valid,
                candidate_revision,
                mode,
                result,
                before.revision(),
                before.mode(),
                after.revision(),
                after.mode(),
            ));
        }
        let observations = readers
            .into_iter()
            .flat_map(|reader| reader.join().unwrap())
            .collect::<Vec<_>>();
        (updates, observations)
    });

    for (valid, revision, mode, result, before_rev, before_mode, after_rev, after_mode) in updates {
        if valid {
            result.unwrap();
            assert_eq!((after_rev, after_mode), (Some(revision), mode));
        } else {
            assert!(matches!(
                result,
                Err(ReloadError::InvalidPack(
                    PackError::UnsupportedSchema { .. }
                ))
            ));
            assert_eq!((after_rev, after_mode), (before_rev, before_mode));
        }
    }
    assert_eq!(observations.len(), READERS * ROUNDS as usize);
    for (revision, mode, decision) in observations {
        let revision = revision.unwrap();
        let expected_mode = if revision % 2 == 0 {
            Mode::Observe
        } else {
            Mode::Enforce
        };
        assert_eq!(mode, expected_mode);
        assert_policy_decisions(decision, revision, mode);
    }
    engine.rollback().unwrap();
    assert_eq!(engine.begin_request().revision(), Some(ROUNDS / 2));
}

#[test]
fn rejected_reload_preserves_active_and_pinned_revisions() {
    let engine = PolicyEngine::compile(policy_pack(1)).unwrap();
    let message = parse_message(&options(PRODUCT)).unwrap();
    let held = engine.begin_request();

    engine.reload(policy_pack(2), Mode::Observe).unwrap();
    assert_policy_decisions(
        decisions(&engine.begin_request(), &message),
        2,
        Mode::Observe,
    );

    let invalid = PolicyPack::new(SCHEMA_VERSION + 1, 3, Vec::new());
    assert!(matches!(
        engine.reload(invalid, Mode::Disabled),
        Err(ReloadError::InvalidPack(
            PackError::UnsupportedSchema { .. }
        ))
    ));
    assert_policy_decisions(
        decisions(&engine.begin_request(), &message),
        2,
        Mode::Observe,
    );
    assert_policy_decisions(decisions(&held, &message), 1, Mode::Enforce);
    engine.rollback().unwrap();
    assert_policy_decisions(
        decisions(&engine.begin_request(), &message),
        1,
        Mode::Observe,
    );
    engine.rollback().unwrap();

    // A successful revision 3 moves revision 1 out of rollback history.
    engine.reload(policy_pack(3), Mode::Enforce).unwrap();
    assert_eq!(engine.live_revisions(), 3);
    assert_policy_decisions(decisions(&held, &message), 1, Mode::Enforce);
    drop(held);
    assert_eq!(engine.live_revisions(), 2);
    assert_policy_decisions(
        decisions(&engine.begin_request(), &message),
        3,
        Mode::Enforce,
    );
}

#[test]
fn live_bound_includes_evicted_pins_and_releases_capacity_after_drop() {
    assert_eq!(MAX_LIVE_REVISIONS, 4);
    let engine = PolicyEngine::compile(policy_pack(1)).unwrap();
    assert!(matches!(engine.rollback(), Err(ReloadError::NoRollback)));
    let message = parse_message(&options(PRODUCT)).unwrap();
    let evicted = engine.begin_request();
    let mut held = Vec::new();
    for revision in 2..=MAX_LIVE_REVISIONS as u64 {
        engine.reload(policy_pack(revision), Mode::Enforce).unwrap();
        held.push(engine.begin_request());
    }
    assert_eq!(engine.live_revisions(), MAX_LIVE_REVISIONS);
    for _ in 0..3 {
        assert!(matches!(
            engine.reload(policy_pack(5), Mode::Observe),
            Err(ReloadError::RevisionCapacity {
                limit: MAX_LIVE_REVISIONS
            })
        ));
        assert_eq!(engine.live_revisions(), MAX_LIVE_REVISIONS);
        assert_eq!(engine.begin_request().revision(), Some(4));
    }
    engine.set_mode(Mode::Disabled).unwrap();
    engine.rollback().unwrap();
    assert_policy_decisions(
        decisions(&engine.begin_request(), &message),
        3,
        Mode::Disabled,
    );
    assert_eq!(engine.live_revisions(), MAX_LIVE_REVISIONS);
    assert_policy_decisions(decisions(&held[2], &message), 4, Mode::Enforce);
    assert_policy_decisions(decisions(&evicted, &message), 1, Mode::Enforce);
    assert!(matches!(
        engine.reload(policy_pack(5), Mode::Observe),
        Err(ReloadError::RevisionCapacity { .. })
    ));

    drop(evicted);
    assert_eq!(engine.live_revisions(), MAX_LIVE_REVISIONS - 1);
    engine.reload(policy_pack(5), Mode::Observe).unwrap();
    assert_policy_decisions(decisions(&held[0], &message), 2, Mode::Enforce);
    assert_policy_decisions(
        decisions(&engine.begin_request(), &message),
        5,
        Mode::Observe,
    );
    assert_eq!(engine.live_revisions(), MAX_LIVE_REVISIONS);
    drop(held);
    assert_eq!(engine.live_revisions(), 2);
    engine.rollback().unwrap();
    assert_policy_decisions(
        decisions(&engine.begin_request(), &message),
        3,
        Mode::Observe,
    );
    engine.rollback().unwrap();
    assert_policy_decisions(
        decisions(&engine.begin_request(), &message),
        5,
        Mode::Observe,
    );
    assert_eq!(engine.live_revisions(), 2);
}

#[test]
fn reload_at_capacity_can_replace_an_unpinned_history_entry() {
    let engine = PolicyEngine::compile(policy_pack(1)).unwrap();
    let first = engine.begin_request();
    engine.reload(policy_pack(2), Mode::Enforce).unwrap();
    let second = engine.begin_request();
    engine.reload(policy_pack(3), Mode::Enforce).unwrap();
    engine.reload(policy_pack(4), Mode::Enforce).unwrap();
    assert_eq!(engine.live_revisions(), MAX_LIVE_REVISIONS);
    engine.reload(policy_pack(5), Mode::Observe).unwrap();
    assert_eq!(engine.live_revisions(), MAX_LIVE_REVISIONS);
    assert_eq!(engine.begin_request().revision(), Some(5));
    engine.rollback().unwrap();
    assert_eq!(engine.begin_request().revision(), Some(4));
    assert_eq!(first.revision(), Some(1));
    assert_eq!(second.revision(), Some(2));
}

#[test]
fn observe_preserves_enforcement_verdicts_and_disabled_actions() {
    let now = Instant::now();
    let engine = PolicyEngine::compile_with_clock(policy_pack(7), move || now).unwrap();
    let message = parse_message(&options(PRODUCT)).unwrap();
    let enforce = engine.begin_request();
    engine.set_mode(Mode::Observe).unwrap();
    let observe = engine.begin_request();
    engine.set_mode(Mode::Disabled).unwrap();
    let disabled = engine.begin_request();
    for ((enforcement, observation), baseline) in decisions(&enforce, &message)
        .into_iter()
        .zip(decisions(&observe, &message))
        .zip(decisions(&disabled, &message))
    {
        assert_eq!(observation.stage, enforcement.stage);
        assert_eq!(observation.would_action, Some(enforcement.action));
        assert_eq!(observation.reason, enforcement.reason);
        assert_eq!(observation.rule_id, enforcement.rule_id);
        assert_eq!(observation.revision, enforcement.revision);
        assert_eq!(observation.evaluated_at, now);
        assert_eq!(observation.action, baseline.action);
        assert_eq!(baseline.action, Action::Continue);
        assert_eq!(baseline.reason, DecisionReason::PolicyDisabled);
        assert_eq!(baseline.rule_id, None);
        assert_eq!(baseline.would_action, None);
    }
    assert!(matches!(engine.rollback(), Err(ReloadError::NoRollback)));
    let empty = PolicyEngine::default();
    assert_eq!(empty.begin_request().revision(), None);
    assert!(matches!(
        empty.set_mode(Mode::Observe),
        Err(ReloadError::MissingPack)
    ));
    empty.reload(policy_pack(0), Mode::Enforce).unwrap();
    assert_eq!(empty.begin_request().revision(), Some(0));
}

struct WireCase {
    user_agent: &'static str,
    has_permission: bool,
    at_capacity: bool,
    expected: StatusCode,
}

fn exchange_through_standalone_adapter(
    client: &UdpSocket,
    server: &UdpSocket,
    engine: &PolicyEngine,
    case: &WireCase,
) -> Option<Vec<u8>> {
    client.send(&options(case.user_agent)).unwrap();
    let mut buffer = [0u8; 2048];
    let (length, peer) = server.recv_from(&mut buffer).unwrap();
    let request = parse_message(&buffer[..length]).unwrap();
    let ingress = IngressContext::new(LISTENER, peer);
    let pinned = engine.begin_request();
    let screened = pinned.screen_message(&request, &ingress);
    if screened.action != Action::Discard {
        let admitted =
            pinned.admit_transaction(&TransactionContext::new(&ingress, TransactionMatch::New));
        assert_eq!(admitted.action, Action::Continue);
        let verified = verified_fixture();
        let context = AuthorizationContext::new(Some(verified));
        let route = protected_route();
        let permission = case
            .has_permission
            .then(|| RoutePermission::new(verified, route));
        let authorization = pinned.authorize(&context, &RouteFacts::new(Some(route), permission));
        let status = if authorization.action == Action::Deny || !case.has_permission {
            StatusCode::Forbidden
        } else if case.at_capacity {
            StatusCode::ServiceUnavailable
        } else {
            StatusCode::Ok
        };
        let Message::Request(request) = request else {
            panic!("expected fixture request");
        };
        let response = Message::Response(Response::from_request(status, &request));
        server.send_to(&response.to_bytes(), peer).unwrap();
    }
    match client.recv(&mut buffer) {
        Ok(length) => Some(buffer[..length].to_vec()),
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => None,
        Err(error) => panic!("could not receive fixture response: {error}"),
    }
}

#[test]
fn standalone_observe_matches_disabled_sip_wire_behavior() {
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    client.connect(server.local_addr().unwrap()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let baseline_engine = PolicyEngine::default();
    let engine = PolicyEngine::compile(policy_pack(1)).unwrap();
    for case in [
        WireCase {
            user_agent: PRODUCT,
            has_permission: true,
            at_capacity: false,
            expected: StatusCode::Ok,
        },
        WireCase {
            user_agent: "ordinary-client",
            has_permission: false,
            at_capacity: false,
            expected: StatusCode::Forbidden,
        },
        WireCase {
            user_agent: "ordinary-client",
            has_permission: true,
            at_capacity: false,
            expected: StatusCode::Ok,
        },
        WireCase {
            user_agent: "ordinary-client",
            has_permission: true,
            at_capacity: true,
            expected: StatusCode::ServiceUnavailable,
        },
    ] {
        let baseline =
            exchange_through_standalone_adapter(&client, &server, &baseline_engine, &case)
                .expect("baseline fixture response");
        engine.set_mode(Mode::Disabled).unwrap();
        let disabled = exchange_through_standalone_adapter(&client, &server, &engine, &case);
        assert_eq!(disabled.as_deref(), Some(baseline.as_slice()));
        let Message::Response(response) = parse_message(&baseline).unwrap() else {
            panic!("expected an actual SIP response datagram");
        };
        assert_eq!(response.status, case.expected);

        engine.set_mode(Mode::Observe).unwrap();
        let observed = exchange_through_standalone_adapter(&client, &server, &engine, &case);
        assert_eq!(observed.as_deref(), Some(baseline.as_slice()));

        engine.set_mode(Mode::Enforce).unwrap();
        let enforced = exchange_through_standalone_adapter(&client, &server, &engine, &case);
        if case.user_agent == PRODUCT {
            assert_eq!(enforced, None);
        } else {
            assert_eq!(enforced.as_deref(), Some(baseline.as_slice()));
        }
    }
}
