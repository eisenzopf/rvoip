//! Original opt-in baseline profiles for scanner observation and route permission.

use rvoip_sip_core::{HeaderName, Method, Request, TypedHeader};

use crate::{
    Action, Mode, PackError, PolicyEngine, PolicyPack, ReloadError, Rule, RuleCondition, RuleScope,
    Stage, MAX_SCREENED_HEADERS, SCHEMA_VERSION,
};

const MAX_TO_PARAMETERS: usize = 32;

const SCANNER_PRODUCTS: [(&str, &str, Action, u16); 3] = [
    (
        "baseline-friendly-scanner",
        "friendly-scanner",
        Action::Discard,
        1,
    ),
    ("baseline-pplsip", "pplsip", Action::Discard, 1),
    ("baseline-sipcli", "sipcli", Action::Continue, 0),
];

/// Create a scanner observation engine for one exact receiving listener.
///
/// The profile records exact decoded User-Agent products on untagged INVITE,
/// REGISTER, and OPTIONS requests. The initial mode is [`Mode::Observe`].
/// Use a separate engine from [`route_permissions`] when the application
/// evaluates both ingress screening and route authorization.
pub fn scanner_observation(
    revision: u64,
    listener_id: impl Into<String>,
) -> Result<PolicyEngine, ReloadError> {
    let scope = RuleScope::Listener {
        listener_id: listener_id.into(),
    };
    let rules = SCANNER_PRODUCTS
        .into_iter()
        .map(|(id, product, action, priority)| {
            Rule::new(
                id,
                Stage::Ingress,
                RuleCondition::UserAgentProduct {
                    product: product.into(),
                    version: None,
                },
            )
            .with_scope(scope.clone())
            .with_initial_request_scope()
            .with_priority(priority)
            .with_action(action)
        })
        .collect();
    let engine = PolicyEngine::default();
    engine.reload(
        PolicyPack::new(SCHEMA_VERSION, revision, rules),
        Mode::Observe,
    )?;
    Ok(engine)
}

/// Create an enforcing engine for exact application-owned route permissions.
///
/// Published inbound routes can continue. Every other complete route requires
/// a verified tenant principal and a grant for the exact route and operation.
/// Supply these facts at the application authorization boundary.
pub fn route_permissions(revision: u64) -> Result<PolicyEngine, PackError> {
    PolicyEngine::compile(PolicyPack::single(
        revision,
        Rule::new(
            "baseline-exact-route-permission",
            Stage::Authorization,
            RuleCondition::RequireRoutePermission,
        ),
    ))
}

pub(crate) fn in_initial_request_scope(request: &Request) -> bool {
    if !matches!(
        request.method,
        Method::Invite | Method::Register | Method::Options
    ) {
        return false;
    }
    if request.headers.len() > MAX_SCREENED_HEADERS {
        // Let the common header budget report InspectionLimit for an eligible method.
        return true;
    }

    let mut found_to = false;
    for header in &request.headers {
        match header {
            TypedHeader::To(to)
                if !found_to
                    && to.address().params.len() <= MAX_TO_PARAMETERS
                    && to.tag().is_none() =>
            {
                found_to = true;
            }
            TypedHeader::To(_) | TypedHeader::Other(HeaderName::To, _) => return false,
            _ => {}
        }
    }
    found_to
}
