//! A REGISTER that cannot be dispatched reports a typed, redaction-safe
//! reason through the public registration API instead of a flattened
//! internal error.

#[path = "support/free_port.rs"]
mod free_port;

use std::time::Duration;

use free_port::coordinator_on_free_udp_port;
use rvoip_sip::{Config, RegisterDispatchReason, SessionError};
use tokio::time::timeout;

const UNRESOLVABLE_HOST: &str = "registrar-dispatch-reason.invalid";

fn test_password() -> &'static str {
    static PASSWORD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PASSWORD.get_or_init(|| format!("pw-{:016x}", rand::random::<u64>()))
}

#[tokio::test]
async fn unresolvable_registrar_reports_destination_unresolved() {
    let (coordinator, _port) =
        coordinator_on_free_udp_port("start registering coordinator", |port| {
            Config::local("register-dispatch-reason", port)
        })
        .await;

    let registrar = format!("sip:{UNRESOLVABLE_HOST}");
    let error = timeout(
        Duration::from_secs(30),
        coordinator
            .register(registrar, "alice", test_password())
            .send(),
    )
    .await
    .expect("REGISTER to an unresolvable registrar did not fail in time")
    .expect_err("REGISTER to an unresolvable registrar must fail");

    assert_eq!(
        error.register_dispatch_reason(),
        Some(RegisterDispatchReason::DestinationUnresolved),
        "unexpected error: {error:?}"
    );
    assert!(
        matches!(error, SessionError::DialogError(_)),
        "the dispatch failure must not be re-wrapped: {error:?}"
    );
    for rendered in [error.to_string(), format!("{error:?}")] {
        assert!(
            !rendered.contains(UNRESOLVABLE_HOST),
            "dispatch errors must not carry addresses: {rendered}"
        );
    }

    coordinator.shutdown();
}
