//! `EndpointIncomingCall::state` reads the exact session that delivered an
//! unanswered offer: it reports a live state while the caller rings, and a
//! final state or `None` once the caller cancels.

#[path = "support/free_port.rs"]
mod free_port;

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use free_port::{probe_udp_port, retry_address_in_use};
use rvoip_sip::{CallState, Config, Endpoint, UnifiedCoordinator};
use tokio::time::{sleep, timeout};

const STEP_TIMEOUT: Duration = Duration::from_secs(10);

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

#[tokio::test]
async fn incoming_offer_state_follows_caller_cancel() {
    let (mut callee, callee_port) = retry_address_in_use("listen on callee", || {
        let callee_port = probe_udp_port();
        async move {
            let callee = Endpoint::builder()
                .name("callee")
                .bind_addr(loopback(callee_port))
                .signaling_only_media(4100)
                .build()
                .await?;
            Ok((callee, callee_port))
        }
    })
    .await;
    let caller = retry_address_in_use("listen on caller", || async {
        UnifiedCoordinator::new(
            Config::local("caller", probe_udp_port()).with_signaling_only_media(4102),
        )
        .await
    })
    .await;

    let target = format!("sip:callee@{}", loopback(callee_port));
    let call_id = timeout(STEP_TIMEOUT, caller.invite(None, target).send())
        .await
        .expect("INVITE send timed out")
        .expect("INVITE send");

    let incoming = timeout(STEP_TIMEOUT, callee.wait_for_incoming())
        .await
        .expect("callee did not receive the offer")
        .expect("callee incoming call");

    let ringing = incoming
        .state()
        .expect("an unanswered offer reports its session state");
    assert!(
        !ringing.is_final() && !matches!(ringing, CallState::Cancelling | CallState::Terminating),
        "an unanswered offer is still live: {ringing:?}"
    );

    // Let the provisional response reach the caller before it cancels.
    sleep(Duration::from_millis(200)).await;
    timeout(STEP_TIMEOUT, caller.hangup(&call_id))
        .await
        .expect("CANCEL timed out")
        .expect("caller hangs up the ringing call");

    let after_cancel = timeout(STEP_TIMEOUT, async {
        loop {
            match incoming.state() {
                None => return None,
                Some(state)
                    if state.is_final()
                        || matches!(state, CallState::Cancelling | CallState::Terminating) =>
                {
                    return Some(state)
                }
                Some(_) => sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .expect("the offer never observed the caller's CANCEL");
    if let Some(state) = after_cancel {
        assert!(
            matches!(
                state,
                CallState::Cancelled
                    | CallState::Cancelling
                    | CallState::Terminating
                    | CallState::Terminated
                    | CallState::Failed(_)
            ),
            "unexpected state after CANCEL: {state:?}"
        );
    }

    // Once the cancelled session is retired the offer reports nothing.
    timeout(STEP_TIMEOUT, async {
        while incoming.state().is_some() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the cancelled session was never retired");

    drop(incoming);
    caller.shutdown();
    callee.shutdown().await.ok();
}
