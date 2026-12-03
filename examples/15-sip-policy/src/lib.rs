//! The same versioned policy pack is compiled by all four examples.

#[cfg(feature = "edge")]
pub mod edge;

use std::sync::Arc;

use rvoip_sip_policy::{PackError, PolicyEngine, PolicyPack};

pub const LISTENER_ID: &str = "example-loopback";
pub const SCREENED_PRODUCT: &str = "ExampleScreenedClient";
pub const REVISION: u64 = 1;
pub const SCREEN_RULE_ID: &str = "example-early-screen";
pub const ROUTE_RULE_ID: &str = "example-route-permission";

pub fn policy_engine() -> Result<Arc<PolicyEngine>, PackError> {
    let pack = PolicyPack::from_json(include_bytes!("../policy-pack.json"))?;
    PolicyEngine::compile(pack).map(Arc::new)
}
