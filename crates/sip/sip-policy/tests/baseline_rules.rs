//! Verify the distributed baseline with parsed SIP and trusted route facts.

use rvoip_sip_core::builder::SimpleResponseBuilder;
use rvoip_sip_core::types::headers::HeaderValue;
use rvoip_sip_core::{parse_message, HeaderName, Message, Request, StatusCode, TypedHeader};
use rvoip_sip_policy::{
    baseline, Action, AuthorizationContext, DecisionReason, IngressContext, Mode, PackError,
    PolicyEngine, PolicyPack, ResolvedRoute, RouteAccess, RouteFacts, RouteOperation,
    RoutePermission, Rule, RuleCondition, RuleScope, Stage, VerifiedPrincipal,
    MAX_SCREENED_HEADERS, SCHEMA_VERSION,
};

const LISTENER: &str = "public-fixture";
const OTHER_LISTENER: &str = "private-fixture";
const REVISION: u64 = 3;
const ROUTE_RULE: &str = "baseline-exact-route-permission";
const INITIAL_TO: &[&str] = &["<sip:service@example.invalid>"];
const DIALOG_TO: &[&str] = &["<sip:service@example.invalid>;tag=fixture-peer"];

const CLASSIFIERS: [(&str, &str, Action); 3] = [
    (
        "baseline-friendly-scanner",
        "friendly-scanner",
        Action::Discard,
    ),
    ("baseline-pplsip", "pplsip", Action::Discard),
    ("baseline-sipcli", "sipcli", Action::Continue),
];

fn ingress(listener: &str) -> IngressContext<'_> {
    IngressContext::new(listener, "127.0.0.1:5060".parse().unwrap())
}

fn sip(method: &str, response: bool, destinations: &[&str], fields: &[(&str, &str)]) -> Message {
    let start = if response {
        "SIP/2.0 200 OK".to_owned()
    } else {
        format!("{method} sip:service@example.invalid SIP/2.0")
    };
    let mut message = format!(
        "{start}\r\n\
         Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-baseline-rule\r\n\
         From: <sip:fixture@example.invalid>;tag=fixture-caller\r\n\
         Contact: <sip:fixture@127.0.0.1:5060>\r\n\
         Call-ID: baseline-rule@example.invalid\r\n\
         CSeq: 1 {method}\r\n\
         Max-Forwards: 70\r\n"
    );
    for to in destinations {
        message.push_str(&format!("To: {to}\r\n"));
    }
    for (field, value) in fields {
        message.push_str(&format!("{field}: {value}\r\n"));
    }
    message.push_str("Content-Length: 0\r\n\r\n");
    parse_message(message.as_bytes()).expect("parse synthetic baseline fixture as SIP")
}

#[test]
fn bundled_scanner_classifiers_default_to_observe_on_the_configured_listener() {
    let policy =
        baseline::scanner_observation(REVISION, LISTENER).expect("load distributed baseline");
    let context = ingress(LISTENER);
    for (id, product, would_action) in CLASSIFIERS {
        let versioned = format!("{product}/1.0");
        let mixed_case = format!("{}{}", product[..1].to_ascii_uppercase(), &product[1..]);
        let mixed_versioned = format!("{mixed_case}/1.0");
        let compact = sip(
            "OPTIONS",
            false,
            &[],
            &[("t", INITIAL_TO[0]), ("User-Agent", product)],
        );
        assert_eq!(
            policy.screen_message(&compact, &context).rule_id.as_deref(),
            Some(id)
        );
        for method in ["INVITE", "OPTIONS", "REGISTER"] {
            for value in [product, &versioned, &mixed_case, &mixed_versioned] {
                let message = sip(method, false, INITIAL_TO, &[("User-Agent", value)]);
                let verdict = policy.screen_message(&message, &context);
                assert_eq!(verdict.stage, Stage::Ingress);
                assert_eq!(verdict.rule_id.as_deref(), Some(id), "{method}: {value}");
                assert_eq!(verdict.reason, DecisionReason::UserAgentProduct);
                assert_eq!(verdict.action, Action::Continue);
                assert_eq!(verdict.would_action, Some(would_action));
                assert_eq!(verdict.mode, Mode::Observe);
                assert_eq!(verdict.revision, Some(REVISION));
                let exempt = policy.screen_message(&message, &ingress(OTHER_LISTENER));
                assert_eq!(exempt.action, Action::Continue);
                assert_eq!(exempt.reason, DecisionReason::NoMatchingRule);
                assert_eq!(exempt.rule_id, None, "{id} on a private listener");
            }
        }
    }
}

#[test]
fn exact_decoded_user_agent_product_is_the_only_authoritative_classifier_field() {
    let policy = baseline::scanner_observation(REVISION, LISTENER).unwrap();
    let context = ingress(LISTENER);
    for (id, product, _) in CLASSIFIERS {
        let prefix_match = format!("{product}-compat/1.0");
        let suffix_match = format!("Fixture-{product}/1.0");
        let product_inside_version = format!("OrdinarySoftphone/{product}");
        let product_inside_comment = format!("OrdinarySoftphone/1.0 ({product})");
        let cases = [
            Vec::new(),
            vec![("X-User-Agent", product)],
            vec![("Server", product), ("Organization", product)],
            vec![("User-Agent", "ExampleDeskPhone/2.0")],
            vec![("User-Agent", &prefix_match)],
            vec![("User-Agent", &suffix_match)],
            vec![("User-Agent", &product_inside_version)],
            vec![("User-Agent", &product_inside_comment)],
        ];
        for fields in cases {
            let message = sip("OPTIONS", false, INITIAL_TO, &fields);
            let verdict = policy.screen_message(&message, &context);
            assert_eq!(
                verdict.reason,
                DecisionReason::NoMatchingRule,
                "{id}: {fields:?}"
            );
            assert_eq!(verdict.rule_id, None);
            assert_eq!(verdict.action, Action::Continue);
            assert_eq!(verdict.would_action, Some(Action::Continue));
        }
    }
}

#[test]
fn responses_in_dialog_requests_and_control_methods_bypass_scanner_rules() {
    let policy = baseline::scanner_observation(REVISION, LISTENER).unwrap();
    policy.set_mode(Mode::Enforce).unwrap();
    let context = ingress(LISTENER);
    for (id, product, _) in CLASSIFIERS {
        let agent = [("User-Agent", product)];
        for (method, response, destinations) in [
            ("INVITE", false, DIALOG_TO),
            ("OPTIONS", false, DIALOG_TO),
            ("REGISTER", false, DIALOG_TO),
            ("ACK", false, DIALOG_TO),
            ("BYE", false, DIALOG_TO),
            ("CANCEL", false, INITIAL_TO),
            ("INFO", false, DIALOG_TO),
            ("PRACK", false, DIALOG_TO),
            ("UPDATE", false, DIALOG_TO),
            ("SUBSCRIBE", false, INITIAL_TO),
            ("OPTIONS", true, DIALOG_TO),
        ] {
            let verdict =
                policy.screen_message(&sip(method, response, destinations, &agent), &context);
            assert_eq!(
                verdict.reason,
                DecisionReason::NoMatchingRule,
                "{id}: {method} to {destinations:?}"
            );
            assert_eq!(verdict.action, Action::Continue);
            assert_eq!(verdict.rule_id, None);
            assert_eq!(verdict.would_action, None);
        }
    }

    // Compatibility adapters may supply a typed or raw known header directly.
    // A missing, duplicate, or undecoded To must keep the request out of the profile.
    let candidate = sip(
        "OPTIONS",
        false,
        INITIAL_TO,
        &[("User-Agent", "friendly-scanner")],
    );
    let raw_to = TypedHeader::Other(
        HeaderName::To,
        HeaderValue::Raw(b"fixture-unparsed".to_vec()),
    );
    let mut missing_to = candidate.clone();
    request(&mut missing_to)
        .headers
        .retain(|header| !matches!(header, TypedHeader::To(_)));
    let mut unparsed_to = missing_to.clone();
    request(&mut unparsed_to).headers.push(raw_to.clone());
    let mut duplicate_to = candidate.clone();
    let to = request(&mut duplicate_to).to().unwrap().clone();
    request(&mut duplicate_to).headers.push(TypedHeader::To(to));
    let mut mixed_to = candidate;
    request(&mut mixed_to).headers.push(raw_to);
    for message in [missing_to, unparsed_to, duplicate_to, mixed_to] {
        let verdict = policy.screen_message(&message, &context);
        assert_eq!(verdict.reason, DecisionReason::NoMatchingRule);
        assert_eq!(verdict.action, Action::Continue);
        assert_eq!(verdict.rule_id, None);
    }

    // The transport consumes CRLF pings and pongs before passing decoded SIP
    // messages to this policy. The SIP parser itself creates no request for either.
    for frame in [b"\r\n".as_slice(), b"\r\n\r\n".as_slice()] {
        assert!(parse_message(frame).is_err());
    }
}

#[test]
fn enforcement_is_explicit_and_sipcli_remains_observation_only() {
    let policy = baseline::scanner_observation(REVISION, LISTENER).unwrap();
    policy.set_mode(Mode::Enforce).unwrap();
    for (id, product, action) in CLASSIFIERS {
        let message = sip("OPTIONS", false, INITIAL_TO, &[("User-Agent", product)]);
        let verdict = policy.screen_message(&message, &ingress(LISTENER));
        assert_eq!(verdict.rule_id.as_deref(), Some(id));
        assert_eq!(verdict.action, action);
        assert_eq!(verdict.mode, Mode::Enforce);
        assert_eq!(verdict.would_action, None);
    }
}

fn request(message: &mut Message) -> &mut Request {
    let Message::Request(request) = message else {
        panic!("expected parsed SIP request fixture");
    };
    request
}

#[test]
fn sipcli_does_not_mask_a_higher_priority_discard_product() {
    let policy = baseline::scanner_observation(REVISION, LISTENER).unwrap();
    for (id, product, _) in CLASSIFIERS
        .into_iter()
        .filter(|(_, _, action)| *action == Action::Discard)
    {
        for value in [
            format!("sipcli/1.0 {product}/1.0"),
            format!("{product}/1.0 sipcli/1.0"),
        ] {
            let message = sip("OPTIONS", false, INITIAL_TO, &[("User-Agent", &value)]);
            let verdict = policy.screen_message(&message, &ingress(LISTENER));
            assert_eq!(verdict.rule_id.as_deref(), Some(id));
            assert_eq!(verdict.action, Action::Continue);
            assert_eq!(verdict.would_action, Some(Action::Discard));
        }
    }
}

#[test]
fn baseline_to_parameter_limit_and_shared_header_budget_are_bounded() {
    let policy = baseline::scanner_observation(REVISION, LISTENER).unwrap();
    let context = ingress(LISTENER);
    let user_agent = [("User-Agent", "friendly-scanner")];
    let mut to = INITIAL_TO[0].to_owned();
    for index in 0..32 {
        to.push_str(&format!(";fixture-{index}=value"));
    }
    let mut at_parameter_limit = sip("OPTIONS", false, &[&to], &user_agent);
    assert_eq!(
        request(&mut at_parameter_limit)
            .to()
            .unwrap()
            .address()
            .params
            .len(),
        32
    );
    assert_eq!(
        policy
            .screen_message(&at_parameter_limit, &context)
            .rule_id
            .as_deref(),
        Some("baseline-friendly-scanner")
    );

    to.push_str(";fixture-over-limit=value");
    let mut above_parameter_limit = sip("OPTIONS", false, &[&to], &user_agent);
    assert_eq!(
        request(&mut above_parameter_limit)
            .to()
            .unwrap()
            .address()
            .params
            .len(),
        33
    );
    let verdict = policy.screen_message(&above_parameter_limit, &context);
    assert_eq!(verdict.action, Action::Continue);
    assert_eq!(verdict.reason, DecisionReason::NoMatchingRule);
    assert_eq!(verdict.rule_id, None);

    let mut at_header_limit = sip("OPTIONS", false, INITIAL_TO, &user_agent);
    let extension = TypedHeader::Other(
        HeaderName::Other("X-Fixture".into()),
        HeaderValue::Raw(b"bounded".to_vec()),
    );
    let headers = &mut request(&mut at_header_limit).headers;
    headers.resize(MAX_SCREENED_HEADERS, extension.clone());
    assert_eq!(
        policy
            .screen_message(&at_header_limit, &context)
            .rule_id
            .as_deref(),
        Some("baseline-friendly-scanner")
    );

    request(&mut at_header_limit).headers.push(extension);
    let limited = policy.screen_message(&at_header_limit, &context);
    assert_eq!(limited.action, Action::Continue);
    assert_eq!(limited.reason, DecisionReason::InspectionLimit);
    assert_eq!(limited.rule_id, None);
}

#[test]
fn bundled_permission_rule_requires_exact_same_tenant_grants_for_protected_effects() {
    let policy = baseline::route_permissions(REVISION).expect("load route authorization baseline");
    let snapshot = policy.begin_request();
    assert_eq!(snapshot.revision(), Some(REVISION));
    assert_eq!(snapshot.mode(), Mode::Enforce);

    let trusted = VerifiedPrincipal::new("fixture-issuer", "tenant", "fixture-trunk");
    let foreign = VerifiedPrincipal::new("fixture-issuer", "other-tenant", "fixture-trunk");
    for operation in [
        RouteOperation::Inbound,
        RouteOperation::Register,
        RouteOperation::Relay,
        RouteOperation::Redirect,
        RouteOperation::Transfer,
    ] {
        let route = ResolvedRoute::new(
            "tenant",
            "protected-route",
            operation,
            RouteAccess::Protected,
        );
        let checks = [
            (
                None,
                None,
                Action::Deny,
                DecisionReason::MissingVerifiedPrincipal,
            ),
            (
                Some(trusted),
                None,
                Action::Deny,
                DecisionReason::MissingPermission,
            ),
            (
                Some(foreign),
                Some(RoutePermission::new(foreign, route)),
                Action::Deny,
                DecisionReason::PermissionMismatch,
            ),
            (
                Some(trusted),
                Some(RoutePermission::new(trusted, route)),
                Action::Continue,
                DecisionReason::PermissionGranted,
            ),
        ];
        for (principal, permission, action, reason) in checks {
            let verdict = snapshot.authorize_operations(
                &AuthorizationContext::new(principal),
                &RouteFacts::new(Some(route), permission),
                &[operation],
            );
            assert_eq!(verdict.stage, Stage::Authorization);
            assert_eq!(verdict.rule_id.as_deref(), Some(ROUTE_RULE));
            assert_eq!(verdict.action, action, "{operation:?}");
            assert_eq!(verdict.reason, reason);
            assert_eq!(verdict.would_action, None);
            assert_eq!(verdict.revision, Some(REVISION));
        }
    }

    let published = ResolvedRoute::new(
        "tenant",
        "published-inbound",
        RouteOperation::Inbound,
        RouteAccess::Public,
    );
    let allowed = snapshot.authorize_operations(
        &AuthorizationContext::new(None),
        &RouteFacts::new(Some(published), None),
        &[RouteOperation::Inbound],
    );
    assert_eq!(allowed.action, Action::Continue);
    assert_eq!(allowed.reason, DecisionReason::PublicInbound);
    assert_eq!(allowed.rule_id.as_deref(), Some(ROUTE_RULE));
}

#[test]
fn scanner_matches_never_supply_route_authority() {
    let scanner = baseline::scanner_observation(REVISION, LISTENER).unwrap();
    let authorization = baseline::route_permissions(REVISION).unwrap();
    let candidate = ResolvedRoute::new(
        "tenant",
        "outbound",
        RouteOperation::Relay,
        RouteAccess::Protected,
    );
    for (rule_id, product, would_action) in CLASSIFIERS {
        let suspicious = sip("INVITE", false, INITIAL_TO, &[("User-Agent", product)]);
        let screening = scanner.screen_message(&suspicious, &ingress(LISTENER));
        assert_eq!(screening.action, Action::Continue);
        assert_eq!(screening.would_action, Some(would_action));
        assert_eq!(screening.rule_id.as_deref(), Some(rule_id));

        let authorization_request = authorization.begin_request();
        assert_eq!(
            authorization_request
                .screen_message(&suspicious, &ingress(LISTENER))
                .rule_id,
            None
        );
        let denied = authorization_request.authorize_operations(
            &AuthorizationContext::new(None),
            &RouteFacts::new(Some(candidate), None),
            &[RouteOperation::Relay],
        );
        assert_eq!(denied.action, Action::Deny);
        assert_eq!(denied.reason, DecisionReason::MissingVerifiedPrincipal);
        assert_eq!(denied.rule_id.as_deref(), Some(ROUTE_RULE));
    }
}

#[test]
fn distributed_catalog_has_a_fixture_for_every_rule_id() {
    let mut catalog_ids: Vec<_> = include_str!("../BASELINE_RULES.md")
        .lines()
        .filter_map(|line| line.split('|').nth(1))
        .filter_map(|cell| cell.trim().strip_prefix('`')?.strip_suffix('`'))
        .filter(|id| id.starts_with("baseline-"))
        .collect();
    catalog_ids.sort_unstable();

    let mut fixture_ids: Vec<_> = CLASSIFIERS.into_iter().map(|(id, _, _)| id).collect();
    fixture_ids.push(ROUTE_RULE);
    fixture_ids.sort_unstable();
    assert_eq!(catalog_ids, fixture_ids);
}

#[test]
fn optional_et_pack_is_absent_and_decoded_observation_cannot_change_route_authority() {
    let provenance: serde_json::Value =
        serde_json::from_str(include_str!("../RULE_PROVENANCE.json")).unwrap();
    assert!(provenance["packs"].as_array().unwrap().is_empty());

    let optional = empty_et_observe_engine();

    const APPROXIMATION_ID: &str = "fixture-unshipped-asterisk-product";
    let compile_input = |product: &str| {
        PolicyPack::single(
            REVISION,
            Rule::new(
                APPROXIMATION_ID,
                Stage::Ingress,
                RuleCondition::UserAgentProduct {
                    product: product.to_owned(),
                    version: None,
                },
            )
            .with_scope(RuleScope::Listener {
                listener_id: LISTENER.to_owned(),
            }),
        )
    };
    assert!(matches!(
        PolicyEngine::compile(compile_input("Asterisk PBX")),
        Err(PackError::InvalidPattern {
            field: "product",
            ..
        })
    ));

    // A single complete product cannot represent the ET raw two-token match.
    // Keep this deliberately incomplete approximation confined to the fixture.
    let approximation = PolicyEngine::default();
    approximation
        .reload(compile_input("Asterisk"), Mode::Observe)
        .unwrap();
    let original = baseline::scanner_observation(REVISION, LISTENER).unwrap();
    let authorization = baseline::route_permissions(REVISION).unwrap();
    let ingress = ingress(LISTENER);

    let invite = sip("INVITE", false, INITIAL_TO, &[]);
    let register = sip("REGISTER", false, INITIAL_TO, &[]);
    let Message::Request(register_request) = &register else {
        unreachable!();
    };
    let challenge = SimpleResponseBuilder::response_from_request(
        register_request,
        StatusCode::Unauthorized,
        None,
    )
    .header(TypedHeader::Other(
        HeaderName::WwwAuthenticate,
        HeaderValue::Raw(
            b"Digest realm=\"fixture.invalid\", nonce=\"fixture-nonce\", qop=\"auth\"".to_vec(),
        ),
    ))
    .build();
    let response = parse_message(&Message::Response(challenge).to_bytes()).unwrap();
    for (message, case) in [
        (&invite, "ordinary INVITE"),
        (&register, "ordinary REGISTER"),
        (&response, "ordinary 401 challenge"),
    ] {
        assert_empty_et_observation(&optional, &ingress, message, case);
    }

    for (user_agent, original_match, approximation_match) in [
        ("Asterisk PBX", false, true),
        ("asterisk pbx", false, true),
        ("Asterisk", false, true),
        ("ExampleDeskPhone/2.0", false, false),
        ("friendly-scanner", true, false),
    ] {
        let request = sip("OPTIONS", false, INITIAL_TO, &[("User-Agent", user_agent)]);
        assert_empty_et_observation(&optional, &ingress, &request, user_agent);

        let shipped = original.screen_message(&request, &ingress);
        let approximate = approximation.screen_message(&request, &ingress);
        for (decision, expected_rule) in [
            (
                shipped,
                original_match.then_some("baseline-friendly-scanner"),
            ),
            (approximate, approximation_match.then_some(APPROXIMATION_ID)),
        ] {
            assert_eq!(decision.mode, Mode::Observe);
            assert_eq!(decision.action, Action::Continue);
            assert_eq!(decision.rule_id.as_deref(), expected_rule, "{user_agent}");
            let would_action = if expected_rule.is_some() {
                Action::Discard
            } else {
                Action::Continue
            };
            assert_eq!(decision.would_action, Some(would_action), "{user_agent}");
        }

        assert_exact_et_route_authorization(&authorization);
    }
}

fn empty_et_observe_engine() -> PolicyEngine {
    let optional = PolicyEngine::default();
    optional
        .reload(
            PolicyPack::new(SCHEMA_VERSION, REVISION, Vec::new()),
            Mode::Observe,
        )
        .unwrap();
    optional
}

fn assert_empty_et_observation(
    optional: &PolicyEngine,
    ingress: &IngressContext<'_>,
    message: &Message,
    case: impl std::fmt::Display,
) {
    let decision = optional.screen_message(message, ingress);
    assert_eq!(decision.stage, Stage::Ingress);
    assert_eq!(decision.mode, Mode::Observe);
    assert_eq!(decision.revision, Some(REVISION));
    assert_eq!(decision.action, Action::Continue, "{case}");
    assert_eq!(decision.would_action, Some(Action::Continue));
    assert_eq!(decision.reason, DecisionReason::NoMatchingRule);
    assert_eq!(decision.rule_id, None);
}

fn assert_exact_et_route_authorization(authorization: &PolicyEngine) {
    let principal = VerifiedPrincipal::new("fixture-issuer", "fixture-tenant", "fixture-trunk");
    let verified = AuthorizationContext::new(Some(principal));
    let route = ResolvedRoute::new(
        "fixture-tenant",
        "protected-destination",
        RouteOperation::Inbound,
        RouteAccess::Protected,
    );
    let grant = RoutePermission::new(principal, route);
    let revision = authorization.begin_request();
    for (permission, action, reason) in [
        (None, Action::Deny, DecisionReason::MissingPermission),
        (
            Some(grant),
            Action::Continue,
            DecisionReason::PermissionGranted,
        ),
    ] {
        let result = revision.authorize_operations(
            &verified,
            &RouteFacts::new(Some(route), permission),
            &[RouteOperation::Inbound],
        );
        assert_eq!(result.action, action);
        assert_eq!(result.reason, reason);
        assert_eq!(result.rule_id.as_deref(), Some(ROUTE_RULE));
    }
}

#[test]
#[ignore = "requires the temporary SIP corpus generated for the offline ET qualification"]
fn empty_et_observe_replays_shared_offline_payloads() {
    let path = std::env::var_os("RVOIP_SIP_POLICY_ET_REPLAY")
        .expect("set RVOIP_SIP_POLICY_ET_REPLAY to the generated sip-payloads.json");
    let source = std::fs::read_to_string(path).expect("read the local UTF-8 SIP corpus");
    let payloads: Vec<String> =
        serde_json::from_str(&source).expect("the corpus must be a JSON array of SIP strings");
    assert!(!payloads.is_empty());

    let optional = empty_et_observe_engine();
    let authorization = baseline::route_permissions(REVISION).unwrap();
    let ingress = ingress(LISTENER);
    for (index, payload) in payloads.iter().enumerate() {
        let message = parse_message(payload.as_bytes())
            .unwrap_or_else(|_| panic!("shared SIP payload {index} failed decoding"));
        assert_empty_et_observation(&optional, &ingress, &message, index);
        assert_exact_et_route_authorization(&authorization);
    }
    eprintln!(
        "{} shared SIP messages produced zero imported alerts.",
        payloads.len()
    );
}
