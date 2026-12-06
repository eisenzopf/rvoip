use std::time::Instant;

use rvoip_sip_core::types::headers::{HeaderName, HeaderValue, TypedHeader};
use rvoip_sip_core::types::MaxForwards;
use rvoip_sip_core::{parse_message, Message};
use rvoip_sip_policy::{
    Action, AuthorizationContext, Decision, DecisionReason, IngressContext, Mode, PackError,
    PolicyEngine, PolicyPack, ResolvedRoute, RouteAccess, RouteFacts, RouteOperation,
    RoutePermission, Rule, RuleCondition, RuleScope, Stage, VerifiedPrincipal,
};

const SCHEMA: u16 = 1;
const RULE_ID: &str = "screen.fixture";
const MAX_RULES: usize = 128;
const MAX_JSON_BYTES: usize = 65_536;
const MAX_HEADER_COUNT: usize = 128;
const MAX_PRODUCT_COUNT: usize = 32;
const MAX_USER_AGENT_BYTES: usize = 4096;

const LISTENER: &str = "fixture-public";
const OTHER_LISTENER: &str = "fixture-private";
const PRODUCT: &str = "fixture-agent";
const REVISION: u64 = 26;

fn sip_message(method: &str, response: bool, user_agents: &[&str]) -> Message {
    let mut wire = if response {
        String::from("SIP/2.0 200 OK\r\n")
    } else {
        format!("{method} sip:service@example.invalid SIP/2.0\r\n")
    };
    wire.push_str(concat!(
        "Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-policy-pack-test\r\n",
        "From: <sip:example@example.invalid>;tag=fixture-alice\r\n",
        "To: <sip:service@example.invalid>;tag=fixture-peer\r\n",
        "Call-ID: policy-pack-test@example.invalid\r\n",
    ));
    wire.push_str(&format!("CSeq: 1 {method}\r\nMax-Forwards: 70\r\n"));
    for value in user_agents {
        wire.push_str(&format!("User-Agent: {value}\r\n"));
    }
    wire.push_str("Content-Length: 0\r\n\r\n");
    parse_message(wire.as_bytes()).expect("parse synthetic SIP fixture")
}

/// An out-of-dialog request: the same fixture without a To tag.
fn initial_request(method: &str, user_agents: &[&str]) -> Message {
    let mut wire = format!("{method} sip:service@example.invalid SIP/2.0\r\n");
    wire.push_str(concat!(
        "Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-policy-pack-test\r\n",
        "From: <sip:example@example.invalid>;tag=fixture-alice\r\n",
        "To: <sip:service@example.invalid>\r\n",
        "Call-ID: policy-pack-test@example.invalid\r\n",
    ));
    wire.push_str(&format!("CSeq: 1 {method}\r\nMax-Forwards: 70\r\n"));
    for value in user_agents {
        wire.push_str(&format!("User-Agent: {value}\r\n"));
    }
    wire.push_str("Content-Length: 0\r\n\r\n");
    parse_message(wire.as_bytes()).expect("parse synthetic SIP fixture")
}

fn listener(id: &str) -> IngressContext<'_> {
    IngressContext::new(id, "127.0.0.1:5060".parse().unwrap())
}

fn product_rule(id: &str, product: &str, version: Option<&str>) -> Rule {
    Rule::new(
        id,
        Stage::Ingress,
        RuleCondition::UserAgentProduct {
            product: product.into(),
            version: version.map(str::to_owned),
        },
    )
}

fn permission_rule(id: &str) -> Rule {
    Rule::new(
        id,
        Stage::Authorization,
        RuleCondition::RequireRoutePermission,
    )
}

fn listener_scope(id: &str) -> RuleScope {
    RuleScope::Listener {
        listener_id: id.into(),
    }
}

fn compile(rules: Vec<Rule>) -> PolicyEngine {
    PolicyEngine::compile(PolicyPack::new(SCHEMA, REVISION, rules)).expect("compile fixture rules")
}

fn assert_ingress(decision: Decision, action: Action, reason: DecisionReason, rule: Option<&str>) {
    assert_eq!(decision.stage, Stage::Ingress);
    assert_eq!(decision.action, action);
    assert_eq!(decision.reason, reason);
    assert_eq!(decision.rule_id.as_deref(), rule);
    assert_eq!(decision.mode, Mode::Enforce);
    assert_eq!(decision.revision, Some(REVISION));
}

fn assert_match(decision: Decision) {
    assert_ingress(
        decision,
        Action::Discard,
        DecisionReason::UserAgentProduct,
        Some(RULE_ID),
    );
}

fn assert_no_match(decision: Decision) {
    assert_ingress(
        decision,
        Action::Continue,
        DecisionReason::NoMatchingRule,
        None,
    );
}

#[test]
fn matches_complete_case_folded_products_and_optional_versions() {
    let ingress = listener(LISTENER);
    let any_version = compile(vec![product_rule(RULE_ID, "FiXtUrE-Agent", None)]);
    for value in [
        "fixture-agent",
        "FiXtUrE-aGeNt/7.2-RC1",
        "ordinary-client/8.0\tfixture-agent/1.0",
        "ordinary-client/1.0 (platform details) fixture-agent/2.0",
    ] {
        let decision =
            any_version.screen_message(&sip_message("OPTIONS", false, &[value]), &ingress);
        assert_eq!(
            decision.rule_id.as_deref(),
            Some(RULE_ID),
            "User-Agent {value:?}"
        );
        assert_match(decision);
    }
    for value in [
        "fixture-agent-compatible/2.0",
        "pre-fixture-agent/2.0",
        "ordinary-client/fixture-agent",
        "ordinary-client/1.0 (info (fixture-agent/2.0))",
        "fixture-agent/",
    ] {
        assert_no_match(
            any_version.screen_message(&sip_message("OPTIONS", false, &[value]), &ingress),
        );
    }
    assert_no_match(any_version.screen_message(&sip_message("OPTIONS", false, &[]), &ingress));

    let exact_version = compile(vec![product_rule(RULE_ID, PRODUCT, Some("7.2-RC1"))]);
    assert_match(exact_version.screen_message(
        &sip_message("OPTIONS", false, &["FIXTURE-AGENT/7.2-rc1"]),
        &ingress,
    ));
    for value in [
        "fixture-agent",
        "fixture-agent/7.2-rc10",
        "fixture-agent/7.2-rc2",
    ] {
        assert_no_match(
            exact_version.screen_message(&sip_message("OPTIONS", false, &[value]), &ingress),
        );
    }
}

#[test]
fn screens_all_typed_user_agent_headers_on_requests_for_the_selected_listener() {
    let engine = compile(vec![
        product_rule(RULE_ID, PRODUCT, None).with_scope(listener_scope(LISTENER))
    ]);
    let marked = sip_message(
        "OPTIONS",
        false,
        &["ordinary-client/1.0", "FIXTURE-AGENT/2.0"],
    );
    assert_match(engine.screen_message(&marked, &listener(LISTENER)));
    assert_no_match(engine.screen_message(&marked, &listener(OTHER_LISTENER)));
    assert_no_match(engine.screen_message(
        &sip_message("OPTIONS", true, &[PRODUCT]),
        &listener(LISTENER),
    ));

    let mut malformed = sip_message("OPTIONS", false, &[]);
    let Message::Request(request) = &mut malformed else {
        panic!("expected fixture request");
    };
    request.headers.push(TypedHeader::UserAgent(vec![
        String::from("fixture-agent/2.0/trailing"),
        String::from("fixture-agent/2.0 suffix"),
        String::from("ordinary/1.0 fixture-agent"),
    ]));
    assert_no_match(engine.screen_message(&malformed, &listener(LISTENER)));

    let raw_fallback = sip_message("OPTIONS", false, &["ordinary-client/1.0,fixture-agent/2.0"]);
    let Message::Request(request) = &raw_fallback else {
        panic!("expected fixture request");
    };
    assert!(request.headers.iter().any(|header| matches!(
        header,
        TypedHeader::Other(HeaderName::UserAgent, HeaderValue::Raw(_))
    )));
    assert_no_match(engine.screen_message(&raw_fallback, &listener(LISTENER)));

    let normalized = typed_user_agents(
        [vec![
            String::from("ordinary-client/1.0"),
            String::from("(platform details)"),
            String::from("fixture-agent/2.0"),
        ]],
        12,
    );
    assert_match(engine.screen_message(&normalized, &listener(LISTENER)));
}

#[test]
fn rule_order_does_not_change_priority_id_ties_or_scope_outcomes() {
    let rules = [
        product_rule("b.agent", PRODUCT, None).with_priority(3),
        product_rule("a.local", PRODUCT, None)
            .with_priority(3)
            .with_scope(listener_scope(LISTENER)),
        product_rule("z.version", PRODUCT, Some("2.0"))
            .with_priority(4)
            .with_scope(listener_scope(LISTENER))
            .with_action(Action::Continue),
    ];
    let permutations = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let product = sip_message("OPTIONS", false, &[PRODUCT]);
    let versioned = sip_message("OPTIONS", false, &["fixture-agent/2.0"]);
    let near_miss = sip_message("OPTIONS", false, &["fixture-agent-other/2.0"]);
    for order in permutations {
        let engine = compile(order.map(|index| rules[index].clone()).into());
        assert_ingress(
            engine.screen_message(&product, &listener(LISTENER)),
            Action::Discard,
            DecisionReason::UserAgentProduct,
            Some("a.local"),
        );
        assert_ingress(
            engine.screen_message(&versioned, &listener(LISTENER)),
            Action::Continue,
            DecisionReason::UserAgentProduct,
            Some("z.version"),
        );
        assert_ingress(
            engine.screen_message(&versioned, &listener(OTHER_LISTENER)),
            Action::Discard,
            DecisionReason::UserAgentProduct,
            Some("b.agent"),
        );
        for versions in [
            ["fixture-agent/1.0", "fixture-agent/2.0"],
            ["fixture-agent/2.0", "fixture-agent/1.0"],
        ] {
            assert_ingress(
                engine.screen_message(
                    &sip_message("OPTIONS", false, &versions),
                    &listener(LISTENER),
                ),
                Action::Continue,
                DecisionReason::UserAgentProduct,
                Some("z.version"),
            );
        }
        assert_no_match(engine.screen_message(&near_miss, &listener(LISTENER)));
    }
}

#[test]
fn ingress_action_does_not_change_protected_route_authorization() {
    let now = Instant::now();
    let rules = vec![
        product_rule(RULE_ID, PRODUCT, None),
        permission_rule("route.fixture"),
    ];
    let pack = PolicyPack::new(SCHEMA, REVISION, rules);
    let mixed = PolicyEngine::compile_with_clock(pack, move || now).unwrap();
    let auth_only = PolicyEngine::compile_with_clock(
        PolicyPack::single(REVISION, permission_rule("route.fixture")),
        move || now,
    )
    .unwrap();
    let principal = VerifiedPrincipal::new("fixture-issuer", "fixture-tenant", "fixture-subject");
    let authorization = AuthorizationContext::new(Some(principal));
    let route = ResolvedRoute::new(
        "fixture-tenant",
        "fixture-target",
        RouteOperation::Relay,
        RouteAccess::Protected,
    );
    let grant = RoutePermission::new(principal, route);
    let without_grant = RouteFacts::new(Some(route), None);
    let with_grant = RouteFacts::new(Some(route), Some(grant));
    let expected_missing = auth_only.authorize(&authorization, &without_grant);
    let expected_allowed = auth_only.authorize(&authorization, &with_grant);
    assert_eq!(expected_missing.action, Action::Deny);
    assert_eq!(expected_missing.reason, DecisionReason::MissingPermission);
    assert_eq!(expected_allowed.action, Action::Continue);
    assert_eq!(expected_allowed.reason, DecisionReason::PermissionGranted);

    let ingress = listener(LISTENER);
    for (message, action) in [
        (
            sip_message("OPTIONS", false, &["ordinary-client"]),
            Action::Continue,
        ),
        (sip_message("OPTIONS", false, &[PRODUCT]), Action::Discard),
    ] {
        assert_eq!(mixed.screen_message(&message, &ingress).action, action);
        assert_eq!(
            mixed.authorize(&authorization, &without_grant),
            expected_missing
        );
        assert_eq!(
            mixed.authorize(&authorization, &with_grant),
            expected_allowed
        );
    }
}

fn typed_user_agents(values: impl IntoIterator<Item = Vec<String>>, headers: usize) -> Message {
    let mut message = sip_message("OPTIONS", false, &[]);
    let Message::Request(request) = &mut message else {
        panic!("expected fixture request");
    };
    request
        .headers
        .extend(values.into_iter().map(TypedHeader::UserAgent));
    request
        .headers
        .resize(headers, TypedHeader::MaxForwards(MaxForwards(70)));
    message
}

#[test]
fn over_limit_inputs_do_not_produce_a_partial_match() {
    let listener = listener(LISTENER);
    let engine = compile(vec![product_rule(RULE_ID, PRODUCT, None)]);
    for delta in [-1, 0, 1] {
        let headers = MAX_HEADER_COUNT.checked_add_signed(delta).unwrap();
        let products = MAX_PRODUCT_COUNT.checked_add_signed(delta).unwrap();
        let bytes = MAX_USER_AGENT_BYTES.checked_add_signed(delta).unwrap();
        let marked = vec![PRODUCT.to_owned()];
        let comment_count = vec![String::from("(fixture)"); products - 1];
        let comment_bytes = vec![format!("({})", "x".repeat(bytes - PRODUCT.len() - 2))];
        for message in [
            typed_user_agents([marked.clone()], headers),
            typed_user_agents([marked.clone(), comment_count], 12),
            typed_user_agents([marked, comment_bytes], 12),
        ] {
            let decision = engine.screen_message(&message, &listener);
            if delta > 0 {
                assert_ingress(
                    decision,
                    Action::Continue,
                    DecisionReason::InspectionLimit,
                    None,
                );
            } else {
                assert_match(decision);
            }
        }
    }
}

#[test]
fn validates_schema_and_accepts_the_exact_rule_count_limit() {
    let unsupported = PolicyEngine::compile(PolicyPack::new(SCHEMA + 1, REVISION, vec![]));
    assert!(
        matches!(unsupported, Err(PackError::UnsupportedSchema { found }) if found == SCHEMA + 1)
    );

    let mut rules: Vec<_> = (0..MAX_RULES)
        .map(|index| product_rule(&format!("screen.fixture-{index:03}"), PRODUCT, None))
        .collect();
    let engine = compile(rules.clone());
    assert_ingress(
        engine.screen_message(
            &sip_message("OPTIONS", false, &[PRODUCT]),
            &listener(LISTENER),
        ),
        Action::Discard,
        DecisionReason::UserAgentProduct,
        Some("screen.fixture-000"),
    );
    rules.push(product_rule(RULE_ID, PRODUCT, None));
    assert!(matches!(
        PolicyEngine::compile(PolicyPack::new(SCHEMA, REVISION, rules)),
        Err(PackError::TooManyRules { count }) if count == MAX_RULES + 1
    ));
}

fn single_error(rule: Rule) -> PackError {
    PolicyEngine::compile(PolicyPack::single(REVISION, rule)).expect_err("reject invalid fixture")
}

#[test]
fn rejects_invalid_ids_priorities_scopes_stages_actions_and_patterns() {
    let duplicate = PolicyEngine::compile(PolicyPack::new(
        SCHEMA,
        REVISION,
        vec![
            product_rule(RULE_ID, PRODUCT, None),
            permission_rule(RULE_ID),
        ],
    ));
    assert!(
        matches!(duplicate, Err(PackError::DuplicateRuleId { rule_id }) if rule_id.as_ref() == RULE_ID)
    );
    let too_long = "a".repeat(65);
    for id in ["", "contains spaces", "fixturé", &too_long] {
        assert!(
            matches!(single_error(product_rule(id, PRODUCT, None)), PackError::InvalidRuleId { rule_id } if rule_id.as_ref() == id)
        );
    }
    let valid_id = "a".repeat(64);
    let valid_token = "a".repeat(128);
    let valid_scope = "l".repeat(64);
    compile(vec![product_rule(
        &valid_id,
        &valid_token,
        Some(&valid_token),
    )
    .with_priority(1000)
    .with_scope(listener_scope(&valid_scope))]);
    assert!(matches!(
        single_error(product_rule(RULE_ID, PRODUCT, None).with_priority(1001)),
        PackError::InvalidPriority { rule_id, priority: 1001 } if rule_id.as_ref() == RULE_ID
    ));
    for scope in ["", "contains spaces", &too_long] {
        assert!(
            matches!(single_error(product_rule(RULE_ID, PRODUCT, None).with_scope(listener_scope(scope))), PackError::InvalidScope { rule_id, .. } if rule_id.as_ref() == RULE_ID)
        );
    }
    assert!(
        matches!(single_error(permission_rule(RULE_ID).with_scope(listener_scope(LISTENER))), PackError::InvalidScope { rule_id, .. } if rule_id.as_ref() == RULE_ID)
    );
    assert!(matches!(
        single_error(permission_rule(RULE_ID).with_initial_request_scope()),
        PackError::InvalidScope { rule_id, .. } if rule_id.as_ref() == RULE_ID
    ));
    let wrong_stage = Rule::new(
        RULE_ID,
        Stage::Transaction,
        RuleCondition::UserAgentProduct {
            product: PRODUCT.into(),
            version: None,
        },
    );
    assert!(matches!(single_error(wrong_stage), PackError::Stage(error)
        if error.rule_id.as_ref() == RULE_ID && error.stage == Stage::Transaction && error.required_stage == Stage::Ingress));
    for (rule, action) in [
        (product_rule(RULE_ID, PRODUCT, None), Action::Deny),
        (permission_rule(RULE_ID), Action::Discard),
        (permission_rule(RULE_ID), Action::Continue),
    ] {
        let error = single_error(rule.with_action(action));
        assert!(error.to_string().contains(RULE_ID));
        assert!(
            matches!(error, PackError::InvalidAction { rule_id, action: found } if rule_id.as_ref() == RULE_ID && found == action)
        );
    }
    let long_token = "a".repeat(129);
    for bad in ["", "two words", "x/y", "agént", &long_token] {
        for (field, rule) in [
            ("product", product_rule(RULE_ID, bad, None)),
            ("version", product_rule(RULE_ID, PRODUCT, Some(bad))),
        ] {
            assert!(
                matches!(single_error(rule), PackError::InvalidPattern { rule_id, field: found } if rule_id.as_ref() == RULE_ID && found == field)
            );
        }
    }
}

#[test]
fn rejects_ambiguous_equal_priority_actions_in_intersecting_scopes() {
    let broad = product_rule("rule.broad", PRODUCT, None);
    let scoped = product_rule("rule.local", "another-fixture", None)
        .with_scope(listener_scope(LISTENER))
        .with_action(Action::Continue);
    for rules in [
        vec![broad.clone(), scoped.clone()],
        vec![scoped.clone(), broad.clone()],
    ] {
        let failure = PolicyEngine::compile(PolicyPack::new(SCHEMA, REVISION, rules));
        assert!(
            matches!(failure, Err(PackError::ConflictingRules { first, second })
            if first.as_ref() == "rule.broad" && second.as_ref() == "rule.local")
        );
    }

    compile(vec![
        broad.with_scope(listener_scope(OTHER_LISTENER)),
        scoped,
    ]);
}

const JSON: &str = r#"{
    "schema_version": 1,
    "revision": 26,
    "rules": [{
        "id": "screen.fixture",
        "stage": "ingress",
        "condition": {"type":"user_agent_product","product":"FiXtUrE-Agent","version":"2.0"},
        "scope": {"type":"listener","listener_id":"fixture-public"}
    }]
}"#;

#[test]
fn rejects_unknown_json_fields_and_bounds_the_entire_input() {
    let mut exact_limit = JSON.as_bytes().to_vec();
    exact_limit.resize(MAX_JSON_BYTES, b' ');
    let pack = PolicyPack::from_json(&exact_limit).expect("valid JSON at byte limit");
    let engine = PolicyEngine::compile(pack).expect("valid pack");
    let version = initial_request("OPTIONS", &["fixture-agent/2.0"]);
    assert_match(engine.screen_message(&version, &listener(LISTENER)));
    assert_no_match(engine.screen_message(&version, &listener(OTHER_LISTENER)));
    assert_no_match(
        engine.screen_message(&initial_request("OPTIONS", &[PRODUCT]), &listener(LISTENER)),
    );
    exact_limit.push(b' ');
    assert!(
        matches!(PolicyPack::from_json(&exact_limit), Err(PackError::InputTooLarge { length }) if length == MAX_JSON_BYTES + 1)
    );

    for (location, changed) in [
        (
            "top-level",
            JSON.replacen("\"rules\"", "\"typo\": false, \"rules\"", 1),
        ),
        (
            "rule",
            JSON.replacen("\"id\"", "\"typo\": false, \"id\"", 1),
        ),
        (
            "condition",
            JSON.replacen("\"version\"", "\"typo\": false, \"version\"", 1),
        ),
        (
            "scope",
            JSON.replacen("\"listener_id\"", "\"typo\": false, \"listener_id\"", 1),
        ),
    ] {
        let error = PolicyPack::from_json(changed.as_bytes()).expect_err(location);
        assert!(
            matches!(error, PackError::InvalidJson(_)),
            "{location}: {error}"
        );
        assert!(error.to_string().contains("typo"), "{location}: {error}");
    }
    let unsupported = JSON.replacen("user_agent_product", "unsupported_operator", 1);
    assert!(matches!(
        PolicyPack::from_json(unsupported.as_bytes()),
        Err(PackError::InvalidJson(_))
    ));
}

#[test]
fn omitted_json_selectors_default_and_explicit_null_is_invalid() {
    const WITHOUT_SELECTORS: &str = r#"{
        "schema_version": 1,
        "revision": 26,
        "rules": [{
            "id": "screen.fixture",
            "stage": "ingress",
            "condition": {"type":"user_agent_product","product":"fixture-agent"}
        }]
    }"#;
    let pack = PolicyPack::from_json(WITHOUT_SELECTORS.as_bytes()).unwrap();
    let engine = PolicyEngine::compile(pack).unwrap();
    for name in [LISTENER, OTHER_LISTENER] {
        assert_match(
            engine.screen_message(&initial_request("OPTIONS", &[PRODUCT]), &listener(name)),
        );
    }
    for field in ["scope", "action", "priority", "initial_request_only"] {
        let changed =
            WITHOUT_SELECTORS.replacen("\"id\"", &format!("\"{field}\": null, \"id\""), 1);
        assert!(
            matches!(
                PolicyPack::from_json(changed.as_bytes()),
                Err(PackError::InvalidJson(_))
            ),
            "explicit null {field}"
        );
    }
    let null_version =
        WITHOUT_SELECTORS.replacen("\"product\"", "\"version\": null, \"product\"", 1);
    assert!(matches!(
        PolicyPack::from_json(null_version.as_bytes()),
        Err(PackError::InvalidJson(_))
    ));
}

#[test]
fn empty_json_variants_reject_superfluous_fields() {
    for (field, document) in [
        (
            "listener_id",
            r#"{"schema_version":1,"revision":26,"rules":[{
            "id":"screen.fixture","stage":"ingress",
            "condition":{"type":"user_agent_product","product":"fixture-agent"},
            "scope":{"type":"any","listener_id":"fixture-public"}
        }]}"#,
        ),
        (
            "typo",
            r#"{"schema_version":1,"revision":26,"rules":[{
            "id":"route.fixture","stage":"authorization",
            "condition":{"type":"require_route_permission","typo":true}
        }]}"#,
        ),
    ] {
        let error = PolicyPack::from_json(document.as_bytes()).expect_err(field);
        assert!(matches!(error, PackError::InvalidJson(_)), "{error}");
        assert!(error.to_string().contains(field), "{error}");
    }
}

#[test]
fn json_user_agent_rules_default_to_initial_requests() {
    const PACK: &str = r#"{
        "schema_version": 1,
        "revision": 26,
        "rules": [{
            "id": "screen.fixture",
            "stage": "ingress",
            "condition": {"type":"user_agent_product","product":"fixture-agent"}
        }]
    }"#;
    let engine = PolicyEngine::compile(PolicyPack::from_json(PACK.as_bytes()).unwrap()).unwrap();
    for method in ["INVITE", "REGISTER", "OPTIONS"] {
        assert_match(
            engine.screen_message(&initial_request(method, &[PRODUCT]), &listener(LISTENER)),
        );
    }
    // Dialog controls and in-dialog requests from the product still pass.
    for method in ["INVITE", "BYE", "ACK", "CANCEL", "UPDATE", "INFO"] {
        assert_no_match(
            engine.screen_message(&sip_message(method, false, &[PRODUCT]), &listener(LISTENER)),
        );
    }
    for method in ["BYE", "CANCEL", "MESSAGE"] {
        assert_no_match(
            engine.screen_message(&initial_request(method, &[PRODUCT]), &listener(LISTENER)),
        );
    }

    let explicit_true = PACK.replacen("\"id\"", "\"initial_request_only\": true, \"id\"", 1);
    let engine =
        PolicyEngine::compile(PolicyPack::from_json(explicit_true.as_bytes()).unwrap()).unwrap();
    assert_match(
        engine.screen_message(&initial_request("INVITE", &[PRODUCT]), &listener(LISTENER)),
    );
    assert_no_match(
        engine.screen_message(&sip_message("BYE", false, &[PRODUCT]), &listener(LISTENER)),
    );

    // Opting out screens every request from the product.
    let every_request = PACK.replacen("\"id\"", "\"initial_request_only\": false, \"id\"", 1);
    let engine =
        PolicyEngine::compile(PolicyPack::from_json(every_request.as_bytes()).unwrap()).unwrap();
    for method in ["INVITE", "BYE", "ACK", "CANCEL"] {
        assert_match(
            engine.screen_message(&sip_message(method, false, &[PRODUCT]), &listener(LISTENER)),
        );
    }
}

#[test]
fn json_initial_request_scope_is_rejected_outside_ingress() {
    const PACK: &str = r#"{"schema_version":1,"revision":26,"rules":[{
        "id":"route.fixture","stage":"authorization","initial_request_only":true,
        "condition":{"type":"require_route_permission"}
    }]}"#;
    let pack = PolicyPack::from_json(PACK.as_bytes()).unwrap();
    assert!(matches!(
        PolicyEngine::compile(pack),
        Err(PackError::InvalidScope { .. })
    ));
    let pack = PolicyPack::from_json(PACK.replacen("true", "false", 1).as_bytes()).unwrap();
    assert!(PolicyEngine::compile(pack).is_ok());
}
