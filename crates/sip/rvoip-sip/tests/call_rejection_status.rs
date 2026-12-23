//! A rejected outgoing call comes back as `SessionError::CallRejected` from
//! every public wait that can see it: `Endpoint::call_and_wait`, the
//! `SessionHandle` waits and the `StreamPeer` waits. The error shows the
//! status code and its standard phrase, never the reason phrase the far end
//! sent.

#[path = "support/free_port.rs"]
mod free_port;

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use free_port::{probe_udp_port, retry_address_in_use};
use rvoip_sip::{Config, Endpoint, SessionError, StreamPeer, UnifiedCoordinator};
use tokio::time::timeout;

const STEP_TIMEOUT: Duration = Duration::from_secs(10);

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

/// A reason phrase unique to this process, so a leak cannot match by chance.
fn custom_reason() -> String {
    format!("Lab Says No {:016x}", rand::random::<u64>())
}

/// A far-end reason phrase that must never reach an error's text.
fn hostile_reason() -> String {
    format!(
        "<sip:attacker@evil.example> %0d%0a Injected {:016x}",
        rand::random::<u64>()
    )
}

async fn endpoint(name: &str, media_port: u16) -> (Endpoint, u16) {
    retry_address_in_use("listen on endpoint", || {
        let port = probe_udp_port();
        let name = name.to_string();
        async move {
            let endpoint = Endpoint::builder()
                .name(name)
                .bind_addr(loopback(port))
                .signaling_only_media(media_port)
                .build()
                .await?;
            Ok((endpoint, port))
        }
    })
    .await
}

/// `error` is the typed rejection for `status`, and neither its `Display`
/// nor its `Debug` carries the far end's `reason`.
fn assert_rejected(error: &SessionError, status: u16, reason: &str) {
    let SessionError::CallRejected { rejection, .. } = error else {
        panic!("a {status} rejection is not CallRejected: {error:?}");
    };
    assert_eq!(rejection.status, status);
    assert_eq!(error.call_rejection(), Some(*rejection));
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains(reason), "peer reason leaked: {text}");
        assert!(!text.contains("evil.example"), "peer reason leaked: {text}");
        assert!(text.contains(&status.to_string()), "status missing: {text}");
    }
    assert_eq!(
        error.to_string(),
        format!(
            "call rejected: {status} {}",
            rejection.standard_reason_phrase().unwrap_or("")
        )
        .trim_end()
    );
}

#[tokio::test]
async fn endpoint_call_and_wait_reports_the_rejection_status() {
    let (mut callee, callee_port) = endpoint("callee", 4200).await;
    let (caller, _) = endpoint("caller", 4202).await;
    let target = format!("sip:callee@{}", loopback(callee_port));
    let custom = custom_reason();
    let hostile = hostile_reason();

    for (status, reason, standard) in [
        (486, hostile.clone(), Some("Busy Here")),
        (603, hostile.clone(), Some("Decline")),
        (480, custom.clone(), Some("Temporarily Unavailable")),
        (499, custom.clone(), None),
    ] {
        let (outcome, rejected) = tokio::join!(
            timeout(
                STEP_TIMEOUT,
                caller.call_and_wait(&target, Some(STEP_TIMEOUT))
            ),
            async {
                let incoming = timeout(STEP_TIMEOUT, callee.wait_for_incoming())
                    .await
                    .expect("callee did not receive the offer")
                    .expect("callee incoming call");
                incoming.reject(status, &reason).await
            }
        );
        rejected.expect("callee rejects");
        let error = match outcome.expect("call_and_wait timed out") {
            Ok(_) => panic!("a {status} rejection must not answer"),
            Err(error) => error,
        };

        let rejection = error
            .call_rejection()
            .unwrap_or_else(|| panic!("{status} is readable from {error:?}"));
        assert_eq!(rejection.standard_reason_phrase(), standard);
        assert_rejected(&error, status, &reason);
        assert!(!format!("{rejection:?} {rejection}").contains(&reason));
    }

    caller.shutdown().await.ok();
    callee.shutdown().await.ok();
}

#[tokio::test]
async fn coordinator_session_wait_reports_the_rejection_status() {
    let (mut callee, callee_port) = endpoint("callee", 4210).await;
    let caller = retry_address_in_use("listen on caller", || async {
        UnifiedCoordinator::new(
            Config::local("caller", probe_udp_port()).with_signaling_only_media(4212),
        )
        .await
    })
    .await;
    let target = format!("sip:callee@{}", loopback(callee_port));
    let reason = custom_reason();

    let call_id = timeout(STEP_TIMEOUT, caller.invite(None, target).send())
        .await
        .expect("INVITE send timed out")
        .expect("INVITE send");
    let incoming = timeout(STEP_TIMEOUT, callee.wait_for_incoming())
        .await
        .expect("callee did not receive the offer")
        .expect("callee incoming call");
    incoming.reject(486, &reason).await.expect("callee rejects");

    let outcome = timeout(
        STEP_TIMEOUT,
        caller
            .session(&call_id)
            .wait_for_answered(Some(STEP_TIMEOUT)),
    )
    .await
    .expect("wait_for_answered timed out");
    let Err(error) = outcome else {
        panic!("a 486 rejection must not answer");
    };

    let rejection = error.call_rejection().expect("486 is readable");
    assert_eq!(rejection.standard_reason_phrase(), Some("Busy Here"));
    assert_rejected(&error, 486, &reason);

    caller.shutdown();
    callee.shutdown().await.ok();
}

/// The `SessionHandle` waits that can see a rejection.
#[derive(Clone, Copy, Debug)]
enum HandleWait {
    Answered,
    Progress,
    NegotiatedMedia,
    MediaSecurity,
}

#[tokio::test]
async fn every_session_handle_wait_reports_486_and_603_as_call_rejected() {
    let (mut callee, callee_port) = endpoint("callee", 4220).await;
    let caller = retry_address_in_use("listen on caller", || async {
        UnifiedCoordinator::new(
            Config::local("caller", probe_udp_port()).with_signaling_only_media(4222),
        )
        .await
    })
    .await;
    let target = format!("sip:callee@{}", loopback(callee_port));

    for wait in [
        HandleWait::Answered,
        HandleWait::Progress,
        HandleWait::NegotiatedMedia,
        HandleWait::MediaSecurity,
    ] {
        for status in [486, 603] {
            let reason = hostile_reason();
            let call_id = timeout(STEP_TIMEOUT, caller.invite(None, target.clone()).send())
                .await
                .expect("INVITE send timed out")
                .expect("INVITE send");
            let incoming = timeout(STEP_TIMEOUT, callee.wait_for_incoming())
                .await
                .expect("callee did not receive the offer")
                .expect("callee incoming call");
            incoming
                .reject(status, &reason)
                .await
                .expect("callee rejects");

            let session = caller.session(&call_id);
            let within = Some(STEP_TIMEOUT);
            let error = match wait {
                HandleWait::Answered => session.wait_for_answered(within).await.err(),
                HandleWait::Progress => session.wait_for_progress(|_| false, within).await.err(),
                HandleWait::NegotiatedMedia => {
                    session.wait_for_negotiated_media(within).await.err()
                }
                HandleWait::MediaSecurity => session.wait_for_media_security(within).await.err(),
            }
            .unwrap_or_else(|| panic!("{wait:?} must fail on a {status}"));
            assert_rejected(&error, status, &reason);
        }
    }

    caller.shutdown();
    callee.shutdown().await.ok();
}

#[tokio::test]
async fn stream_peer_waits_report_486_and_603_as_call_rejected() {
    let (mut callee, callee_port) = endpoint("callee", 4230).await;
    let mut caller = retry_address_in_use("listen on caller", || async {
        StreamPeer::with_config(
            Config::local("caller", probe_udp_port()).with_signaling_only_media(4232),
        )
        .await
    })
    .await;
    let target = format!("sip:callee@{}", loopback(callee_port));

    for progress in [false, true] {
        for status in [486, 603] {
            let reason = hostile_reason();
            let call_id = timeout(STEP_TIMEOUT, caller.invite(target.clone()).send())
                .await
                .expect("INVITE send timed out")
                .expect("INVITE send");
            let incoming = timeout(STEP_TIMEOUT, callee.wait_for_incoming())
                .await
                .expect("callee did not receive the offer")
                .expect("callee incoming call");
            incoming
                .reject(status, &reason)
                .await
                .expect("callee rejects");

            let error = if progress {
                timeout(STEP_TIMEOUT, caller.wait_for_progress(&call_id, |_| false))
                    .await
                    .expect("wait_for_progress timed out")
                    .err()
            } else {
                timeout(STEP_TIMEOUT, caller.wait_for_answered(&call_id))
                    .await
                    .expect("wait_for_answered timed out")
                    .err()
            }
            .unwrap_or_else(|| panic!("the wait must fail on a {status}"));
            assert_rejected(&error, status, &reason);
        }
    }

    caller.shutdown().await.ok();
    callee.shutdown().await.ok();
}
