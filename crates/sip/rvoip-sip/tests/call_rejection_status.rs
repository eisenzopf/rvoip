//! A rejected outgoing call reports its final SIP status through
//! `SessionError::call_rejection`, from `Endpoint::call_and_wait` and from a
//! `UnifiedCoordinator` session wait, while the error text stays redacted and
//! never carries the peer's reason phrase.

#[path = "support/free_port.rs"]
mod free_port;

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use free_port::{probe_udp_port, retry_address_in_use};
use rvoip_sip::{Config, Endpoint, SessionError, UnifiedCoordinator};
use tokio::time::timeout;

const STEP_TIMEOUT: Duration = Duration::from_secs(10);

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

/// A reason phrase unique to this process, so a leak cannot match by chance.
fn custom_reason() -> String {
    format!("Lab Says No {:016x}", rand::random::<u64>())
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

fn assert_redacted(error: &SessionError, reason: &str) {
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains(reason), "peer reason leaked: {text}");
        assert!(text.contains("redacted(bytes="), "not redacted: {text}");
    }
}

#[tokio::test]
async fn endpoint_call_and_wait_reports_the_rejection_status() {
    let (mut callee, callee_port) = endpoint("callee", 4200).await;
    let (caller, _) = endpoint("caller", 4202).await;
    let target = format!("sip:callee@{}", loopback(callee_port));
    let custom = custom_reason();

    for (status, reason, standard) in [
        (486, "Busy Here".to_string(), Some("Busy Here")),
        (603, "Decline".to_string(), Some("Decline")),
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
        assert_eq!(rejection.status, status);
        assert_eq!(rejection.standard_reason_phrase(), standard);
        assert_redacted(&error, &custom);
        assert!(!format!("{rejection:?} {rejection}").contains(&custom));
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
    assert_eq!(rejection.status, 486);
    assert_eq!(rejection.standard_reason_phrase(), Some("Busy Here"));
    assert_redacted(&error, &reason);

    caller.shutdown();
    callee.shutdown().await.ok();
}
