//! Code written for 0.6.0 still builds and means the same: the names that 0.6.1
//! deprecated. Remove this file with them in 0.7.
#![allow(deprecated)]

use super::*;

struct OldDirectory;

#[async_trait::async_trait]
impl EmployeeDirectory for OldDirectory {
    async fn resolve(
        &self,
        employee: &str,
        _policy: &VoiceRoutingPolicy,
    ) -> Option<EmployeeContact> {
        Some(EmployeeContact::SipAor(format!("sip:{employee}@old.test")))
    }

    fn contact_added(&self, _employee: &str, _contact: EmployeeContact) {}
}

/// A `match` on the old variants needed no wildcard arm, and still needs none.
fn old_match(role: Role) -> &'static str {
    match role {
        Role::Customer => "customer",
        Role::Employee => "employee",
    }
}

/// Nor does one on the new names.
fn new_match(role: Role) -> &'static str {
    match role {
        Role::Caller => "customer",
        Role::User => "employee",
    }
}

#[test]
fn the_old_and_new_names_are_the_same_values() {
    assert_eq!(Role::Customer, Role::Caller);
    assert_eq!(Role::Employee, Role::User);
    assert_eq!(RejectCause::Employee, RejectCause::User);
    for role in [Role::Caller, Role::User] {
        assert_eq!(old_match(role), new_match(role));
    }
}

#[tokio::test]
async fn an_app_written_for_0_6_0_still_builds_and_resolves() {
    let app = RvoipApp::builder()
        .webrtc(
            WebRtcConfig::ws("127.0.0.1:0")
                .allow(Role::Customer, [Capability::Text, Capability::Voice]),
        )
        .employees(EmployeePolicy::named(["alice"]))
        .customers(CustomerPolicy::webrtc_only())
        .employee_ring_timeout(Duration::from_secs(7))
        .directory(OldDirectory)
        .build()
        .await
        .expect("build with the old names");
    assert!(app.state.users.allows("alice") && !app.state.users.allows("bob"));
    assert!(app.state.callers.allows(Transport::WebRtc));
    assert_eq!(app.state.user_ring_timeout, Duration::from_secs(7));
    app.register_employee_connection("alice", Transport::WebRtc, ConnectionId::new())
        .await
        .expect("register");
    // The old directory is asked; without SIP its answer cannot be resolved.
    assert!(app.resolve_employee_voice_contact("alice").await.is_err());
}

/// Never run: it only has to compile.
#[allow(dead_code)]
async fn old_call_methods(call: Call) -> AppResult<()> {
    let _: Option<String> = call.assigned_employee();
    let leg = call.connect_employee("alice").await?;
    let _: &str = leg.employee();
    let _: (&ConnectionId, &ConnectionId) = (leg.customer_connection(), leg.employee_connection());
    Ok(())
}
