//! An INVITE or OPTIONS that cannot be dispatched reports its method and a
//! typed, redaction-safe reason through the public API instead of a
//! flattened internal error.

#[path = "support/free_port.rs"]
mod free_port;

use std::time::Duration;

use free_port::coordinator_on_free_udp_port;
use rvoip_sip::{Config, RequestDispatchReason, SessionError};
use rvoip_sip_core::Method;
use tokio::time::timeout;

const UNRESOLVABLE_HOST: &str = "request-dispatch-reason.invalid";

fn assert_redacted(error: &SessionError) {
    for rendered in [error.to_string(), format!("{error:?}")] {
        assert!(
            !rendered.contains(UNRESOLVABLE_HOST),
            "dispatch errors must not carry addresses: {rendered}"
        );
    }
}

#[tokio::test]
async fn unresolvable_invite_target_reports_destination_unresolved() {
    let (coordinator, _port) =
        coordinator_on_free_udp_port("start calling coordinator", |port| {
            Config::local("invite-dispatch-reason", port)
        })
        .await;

    let error = timeout(
        Duration::from_secs(30),
        coordinator
            .invite(None, format!("sip:bob@{UNRESOLVABLE_HOST}"))
            .send(),
    )
    .await
    .expect("INVITE to an unresolvable host did not fail in time")
    .expect_err("INVITE to an unresolvable host must fail");

    assert_eq!(
        error.request_dispatch_reason(),
        Some((Method::Invite, RequestDispatchReason::DestinationUnresolved)),
        "unexpected error: {error:?}"
    );
    assert!(
        matches!(error, SessionError::InviteNotSent(_)),
        "an unresolvable target never reaches the wire: {error:?}"
    );
    assert_eq!(error.register_dispatch_reason(), None);
    assert_redacted(&error);
    assert!(
        coordinator.list_sessions().await.is_empty(),
        "a not-sent INVITE must release its session"
    );

    coordinator.shutdown();
}

#[tokio::test]
async fn unresolvable_options_target_reports_destination_unresolved() {
    let (coordinator, _port) =
        coordinator_on_free_udp_port("start probing coordinator", |port| {
            Config::local("options-dispatch-reason", port)
        })
        .await;

    let error = timeout(
        Duration::from_secs(30),
        coordinator
            .options(format!("sip:{UNRESOLVABLE_HOST}"))
            .send(),
    )
    .await
    .expect("OPTIONS to an unresolvable host did not fail in time")
    .expect_err("OPTIONS to an unresolvable host must fail");

    assert_eq!(
        error.request_dispatch_reason(),
        Some((Method::Options, RequestDispatchReason::DestinationUnresolved)),
        "unexpected error: {error:?}"
    );
    assert!(
        matches!(error, SessionError::DialogError(_)),
        "the dispatch failure must not be re-wrapped: {error:?}"
    );
    assert_redacted(&error);

    coordinator.shutdown();
}
