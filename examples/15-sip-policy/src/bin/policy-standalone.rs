//! Use the policy engine in an application-owned SIP receive loop.

use rvoip_sip_core::{parse_message, Message};
use rvoip_sip_policy::{
    Action, AuthorizationContext, DecisionReason, IngressContext, ProvisionedTrunk, ResolvedRoute,
    RouteAccess, RouteFacts, RouteOperation, RoutePermission,
};
use sip_policy_examples::{
    policy_engine, LISTENER_ID, REVISION, ROUTE_RULE_ID, SCREENED_PRODUCT, SCREEN_RULE_ID,
};

fn options(user_agent: &str) -> Message {
    let wire = format!(
        "OPTIONS sip:service@example.invalid SIP/2.0\r\n\
         Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK-example\r\n\
         From: <sip:caller@example.invalid>;tag=example\r\n\
         To: <sip:service@example.invalid>\r\n\
         Call-ID: policy-standalone@example.invalid\r\n\
         CSeq: 1 OPTIONS\r\n\
         Max-Forwards: 70\r\n\
         User-Agent: {user_agent}\r\n\
         Content-Length: 0\r\n\r\n"
    );
    parse_message(wire.as_bytes()).expect("parse fixture SIP message")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let engine = policy_engine()?;
    let ingress = IngressContext::new(LISTENER_ID, "127.0.0.1:5060".parse()?);

    let reader = engine.begin_request();
    let screened = reader.screen_message(&options(SCREENED_PRODUCT), &ingress);
    assert_eq!(screened.action, Action::Discard);
    assert_eq!(screened.reason, DecisionReason::UserAgentProduct);
    assert_eq!(screened.rule_id.as_deref(), Some(SCREEN_RULE_ID));
    assert_eq!(screened.revision, Some(REVISION));

    let request = engine.begin_request();
    let screening = request.screen_message(&options("ExampleSoftphone/1.0"), &ingress);
    assert_eq!(screening.action, Action::Continue);

    // A router supplies the canonical route. Authentication and the grant
    // come from the application's verifier and trusted provisioning.
    let route = ResolvedRoute::new(
        "local-tenant",
        "outbound-service",
        RouteOperation::Relay,
        RouteAccess::Protected,
    );
    let anonymous = request.authorize_operations(
        &AuthorizationContext::new(None),
        &RouteFacts::new(Some(route), None),
        &[RouteOperation::Relay],
    );
    assert_eq!(anonymous.action, Action::Deny);
    assert_eq!(anonymous.reason, DecisionReason::MissingVerifiedPrincipal);
    assert_eq!(anonymous.rule_id.as_deref(), Some(ROUTE_RULE_ID));

    // Simulate an application verifier returning the identity of this
    // configured trunk after checking its credentials.
    let trunk = ProvisionedTrunk::new("example-issuer", "local-tenant", "example-trunk")?;
    let verified = trunk.verified_principal();
    let authorized = request.authorize_operations(
        &AuthorizationContext::new(Some(verified)),
        &RouteFacts::new(Some(route), Some(RoutePermission::new(verified, route))),
        &[RouteOperation::Relay],
    );
    assert_eq!(authorized.action, Action::Continue);
    assert_eq!(authorized.reason, DecisionReason::PermissionGranted);
    assert_eq!(authorized.revision, Some(REVISION));

    println!(
        "policy-standalone: discarded one request, denied anonymous relay, allowed verified relay"
    );
    Ok(())
}
