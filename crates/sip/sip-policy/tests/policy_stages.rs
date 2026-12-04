use std::time::Instant;

use rvoip_sip_core::types::headers::{HeaderAccess, HeaderName};
use rvoip_sip_core::{parse_message, Message};
use rvoip_sip_policy::{
    Action, AuthorizationContext, Decision, DecisionReason, IngressContext, Mode, PackError,
    PolicyEngine, PolicyPack, ResolvedRoute, RouteAccess, RouteFacts, RouteOperation,
    RoutePermission, Rule, RuleCondition, Stage, TransactionContext, TransactionMatch,
    VerifiedPrincipal,
};

const RULE_ID: &str = "route.require-permission";
const REVISION: u64 = 17;
const TENANT: &str = "fixture-tenant";
const DESTINATION: &str = "fixture-private";

fn asserted_identity_invite() -> Message {
    let message = parse_message(
        concat!(
            "INVITE sip:private@example.invalid SIP/2.0\r\n",
            "Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-policy-test\r\n",
            "From: <sip:alpha@example.invalid>;tag=policy-test\r\n",
            "To: <sip:private@example.invalid>\r\n",
            "Call-ID: policy-stage-test@example.invalid\r\n",
            "CSeq: 1 INVITE\r\n",
            "Max-Forwards: 70\r\n",
            "Contact: <sip:alpha@127.0.0.1:5060>\r\n",
            "P-Asserted-Identity: <sip:alpha@example.invalid>\r\n",
            "Content-Length: 0\r\n\r\n",
        )
        .as_bytes(),
    )
    .expect("parse synthetic INVITE");
    assert!(message
        .raw_header_value(&HeaderName::PAssertedIdentity)
        .expect("fixture carries asserted identity")
        .contains("sip:alpha@example.invalid"));
    message
}

fn permission_pack(stage: Stage) -> PolicyPack {
    PolicyPack::single(
        REVISION,
        Rule::new(RULE_ID, stage, RuleCondition::RequireRoutePermission),
    )
}

fn policy() -> PolicyEngine {
    PolicyEngine::compile(permission_pack(Stage::Authorization))
        .expect("route permission rules belong at authorization")
}

fn assert_authorization(decision: Decision, action: Action, reason: DecisionReason) {
    assert_eq!(decision.stage, Stage::Authorization);
    assert_eq!(decision.action, action);
    assert_eq!(decision.reason, reason);
    assert_eq!(decision.rule_id.as_deref(), Some(RULE_ID));
    assert_eq!(decision.mode, Mode::Enforce);
    assert_eq!(decision.revision, Some(REVISION));
}

#[test]
fn rejects_route_permission_condition_before_authorization() {
    for stage in [Stage::Ingress, Stage::Transaction] {
        let Err(PackError::Stage(error)) = PolicyEngine::compile(permission_pack(stage)) else {
            panic!("a permission rule must require authorization facts");
        };
        assert_eq!(error.rule_id.as_ref(), RULE_ID);
        assert_eq!(error.stage, stage);
        assert_eq!(error.required_stage, Stage::Authorization);
    }
}

#[test]
fn an_asserted_identity_does_not_authorize_a_protected_route() {
    let message = asserted_identity_invite();
    let local_wire = IngressContext::new("inbound", "127.0.0.1:5060".parse().unwrap());
    let engine = policy();

    let transaction = TransactionContext::new(&local_wire, TransactionMatch::New);
    for (stage, decision) in [
        (Stage::Ingress, engine.screen_message(&message, &local_wire)),
        (Stage::Transaction, engine.admit_transaction(&transaction)),
    ] {
        assert_eq!(decision.stage, stage);
        assert_eq!(decision.action, Action::Continue);
        assert_eq!(decision.reason, DecisionReason::NoMatchingRule);
        assert_eq!(decision.rule_id, None);
        assert_eq!(decision.mode, Mode::Enforce);
        assert_eq!(decision.revision, Some(REVISION));
    }

    let anonymous = AuthorizationContext::new(None);
    let route = ResolvedRoute::new(
        TENANT,
        DESTINATION,
        RouteOperation::Inbound,
        RouteAccess::Protected,
    );
    let grant = RoutePermission::new(
        VerifiedPrincipal::new("fixture-issuer", TENANT, "sip:alpha@example.invalid"),
        route,
    );
    assert_authorization(
        engine.authorize(&anonymous, &RouteFacts::new(Some(route), Some(grant))),
        Action::Deny,
        DecisionReason::MissingVerifiedPrincipal,
    );
}

#[test]
fn protected_authorization_requires_a_resolved_route_and_permission() {
    let now = Instant::now();
    let engine =
        PolicyEngine::compile_with_clock(permission_pack(Stage::Authorization), move || now)
            .expect("compile authorization rules with a fixture clock");
    let principal = VerifiedPrincipal::new("fixture-issuer", TENANT, "fixture-alpha");
    let authorization = AuthorizationContext::new(Some(principal));
    let route = ResolvedRoute::new(
        TENANT,
        DESTINATION,
        RouteOperation::Relay,
        RouteAccess::Protected,
    );

    let unresolved = engine.authorize(&authorization, &RouteFacts::new(None, None));
    assert_eq!(unresolved.evaluated_at, now);
    assert_authorization(unresolved, Action::Deny, DecisionReason::MissingRoute);
    assert_authorization(
        engine.authorize(&authorization, &RouteFacts::new(Some(route), None)),
        Action::Deny,
        DecisionReason::MissingPermission,
    );
}

#[test]
fn a_grant_applies_only_to_its_verified_principal_and_route() {
    let engine = policy();
    let principal = VerifiedPrincipal::new("fixture-issuer", TENANT, "fixture-alpha");
    let route = ResolvedRoute::new(
        TENANT,
        DESTINATION,
        RouteOperation::Relay,
        RouteAccess::Protected,
    );
    let grant = RoutePermission::new(principal, route);

    assert_authorization(
        engine.authorize(
            &AuthorizationContext::new(Some(principal)),
            &RouteFacts::new(Some(route), Some(grant)),
        ),
        Action::Continue,
        DecisionReason::PermissionGranted,
    );

    let other_principal = VerifiedPrincipal::new("fixture-issuer", TENANT, "fixture-beta");
    let other_issuer = VerifiedPrincipal::new("fixture-other-issuer", TENANT, "fixture-alpha");
    let other_tenant =
        VerifiedPrincipal::new("fixture-issuer", "fixture-other-tenant", "fixture-alpha");
    let other_destination = ResolvedRoute::new(
        TENANT,
        "fixture-other-target",
        RouteOperation::Relay,
        RouteAccess::Protected,
    );
    let other_operation = ResolvedRoute::new(
        TENANT,
        DESTINATION,
        RouteOperation::Transfer,
        RouteAccess::Protected,
    );
    let other_tenant_route = ResolvedRoute::new(
        "fixture-other-tenant",
        DESTINATION,
        RouteOperation::Relay,
        RouteAccess::Protected,
    );
    for (verified, selected_route) in [
        (other_principal, route),
        (other_issuer, route),
        (other_tenant, route),
        (principal, other_destination),
        (principal, other_operation),
        (principal, other_tenant_route),
    ] {
        assert_authorization(
            engine.authorize(
                &AuthorizationContext::new(Some(verified)),
                &RouteFacts::new(Some(selected_route), Some(grant)),
            ),
            Action::Deny,
            DecisionReason::PermissionMismatch,
        );
    }
}

#[test]
fn incomplete_principal_or_route_facts_cannot_be_granted() {
    let engine = policy();
    let principal = VerifiedPrincipal::new("fixture-issuer", TENANT, "fixture-alpha");
    let route = ResolvedRoute::new(
        TENANT,
        DESTINATION,
        RouteOperation::Relay,
        RouteAccess::Protected,
    );
    for incomplete in [
        VerifiedPrincipal::new("", TENANT, "fixture-alpha"),
        VerifiedPrincipal::new("fixture-issuer", "", "fixture-alpha"),
        VerifiedPrincipal::new("fixture-issuer", TENANT, ""),
    ] {
        let grant = RoutePermission::new(incomplete, route);
        assert_authorization(
            engine.authorize(
                &AuthorizationContext::new(Some(incomplete)),
                &RouteFacts::new(Some(route), Some(grant)),
            ),
            Action::Deny,
            DecisionReason::MissingVerifiedPrincipal,
        );
    }
    for (tenant, destination) in [("", DESTINATION), (TENANT, "")] {
        let incomplete = ResolvedRoute::new(
            tenant,
            destination,
            RouteOperation::Relay,
            RouteAccess::Protected,
        );
        let grant = RoutePermission::new(principal, incomplete);
        assert_authorization(
            engine.authorize(
                &AuthorizationContext::new(Some(principal)),
                &RouteFacts::new(Some(incomplete), Some(grant)),
            ),
            Action::Deny,
            DecisionReason::MissingRoute,
        );
    }
}

#[test]
fn protected_routes_reject_an_explicit_cross_tenant_grant() {
    let principal = VerifiedPrincipal::new("fixture-issuer", TENANT, "fixture-alpha");
    let route = ResolvedRoute::new(
        "fixture-other-tenant",
        DESTINATION,
        RouteOperation::Relay,
        RouteAccess::Protected,
    );
    let grant = RoutePermission::new(principal, route);

    assert_authorization(
        policy().authorize(
            &AuthorizationContext::new(Some(principal)),
            &RouteFacts::new(Some(route), Some(grant)),
        ),
        Action::Deny,
        DecisionReason::PermissionMismatch,
    );
}

#[test]
fn only_an_explicitly_public_inbound_route_accepts_anonymous_requests() {
    let engine = policy();
    let anonymous = AuthorizationContext::new(None);
    let inbound = ResolvedRoute::new(
        TENANT,
        "fixture-public",
        RouteOperation::Inbound,
        RouteAccess::Public,
    );
    assert_authorization(
        engine.authorize(&anonymous, &RouteFacts::new(Some(inbound), None)),
        Action::Continue,
        DecisionReason::PublicInbound,
    );
    for operation in [
        RouteOperation::Register,
        RouteOperation::Relay,
        RouteOperation::Transfer,
        RouteOperation::Redirect,
    ] {
        let route = ResolvedRoute::new(TENANT, "fixture-public", operation, RouteAccess::Public);
        assert_authorization(
            engine.authorize(&anonymous, &RouteFacts::new(Some(route), None)),
            Action::Deny,
            DecisionReason::MissingVerifiedPrincipal,
        );
    }
}

#[test]
fn disabled_policy_leaves_existing_ingress_and_authorization_in_control() {
    let message = asserted_identity_invite();
    let ingress = IngressContext::new("inbound", "127.0.0.1:5060".parse().unwrap());
    let engine = PolicyEngine::default();
    let transaction = TransactionContext::new(&ingress, TransactionMatch::New);

    for (stage, decision) in [
        (Stage::Ingress, engine.screen_message(&message, &ingress)),
        (Stage::Transaction, engine.admit_transaction(&transaction)),
        (
            Stage::Authorization,
            engine.authorize(
                &AuthorizationContext::new(None),
                &RouteFacts::new(None, None),
            ),
        ),
    ] {
        assert_eq!(decision.stage, stage);
        assert_eq!(decision.action, Action::Continue);
        assert_eq!(decision.reason, DecisionReason::PolicyDisabled);
        assert_eq!(decision.rule_id, None);
        assert_eq!(decision.mode, Mode::Disabled);
        assert_eq!(decision.revision, None);
    }
}

#[test]
fn route_classification_must_match_the_actual_operation() {
    let engine = policy();
    let anonymous = AuthorizationContext::new(None);
    let published = ResolvedRoute::new(
        TENANT,
        DESTINATION,
        RouteOperation::Inbound,
        RouteAccess::Public,
    );
    let facts = RouteFacts::new(Some(published), None);
    let snapshot = engine.begin_request();
    assert_authorization(
        snapshot.authorize_operations(&anonymous, &facts, &[RouteOperation::Inbound]),
        Action::Continue,
        DecisionReason::PublicInbound,
    );
    assert_authorization(
        snapshot.authorize_operations(&anonymous, &facts, &[RouteOperation::Redirect]),
        Action::Deny,
        DecisionReason::RouteOperationMismatch,
    );

    engine.set_mode(Mode::Observe).unwrap();
    let observed = engine.begin_request().authorize_operations(
        &anonymous,
        &facts,
        &[RouteOperation::Transfer],
    );
    assert_eq!(observed.action, Action::Continue);
    assert_eq!(observed.would_action, Some(Action::Deny));
    assert_eq!(observed.reason, DecisionReason::RouteOperationMismatch);
}
