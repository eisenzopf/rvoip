//! `EndpointBuilder::trace_passthrough_for_development` yields a verbatim
//! SIP trace end to end: the transport's redactor does not rewrite it.

#[path = "support/free_port.rs"]
mod free_port;

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use free_port::{probe_udp_port, retry_address_in_use};
use rvoip_sip::{Config, Endpoint, EndpointEvent, SipTraceDirection, UnifiedCoordinator};
use tokio::time::timeout;

const STEP_TIMEOUT: Duration = Duration::from_secs(5);
const TARGET_USER: &str = "lab-target-4155550100";

async fn bounded<T>(step: &str, future: impl std::future::Future<Output = T>) -> T {
    timeout(STEP_TIMEOUT, future)
        .await
        .unwrap_or_else(|_| panic!("{step} timed out"))
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

#[tokio::test]
async fn builder_trace_passthrough_emits_unredacted_trace() {
    let (callee, callee_port) = retry_address_in_use("listen on callee", || {
        let callee_port = probe_udp_port();
        async move {
            let callee = Endpoint::builder()
                .name("callee")
                .bind_addr(loopback(callee_port))
                .signaling_only_media(4000)
                .trace_passthrough_for_development()
                .build()
                .await?;
            Ok((callee, callee_port))
        }
    })
    .await;
    let caller = retry_address_in_use("listen on caller", || async {
        UnifiedCoordinator::new(
            Config::local("caller", probe_udp_port()).with_signaling_only_media(4002),
        )
        .await
    })
    .await;

    let mut events = callee.events().await.expect("subscribe before sending");
    let target = format!("sip:{TARGET_USER}@{}", loopback(callee_port));
    let options = bounded("OPTIONS/200", caller.options(&target).send())
        .await
        .expect("OPTIONS response");
    assert_eq!(options.status_code, 200);

    let trace = bounded("observe inbound OPTIONS trace", async {
        loop {
            let event = events
                .next()
                .await
                .expect("endpoint event delivery")
                .expect("endpoint event stream open");
            if let EndpointEvent::SipTrace(trace) = event {
                if trace.direction == SipTraceDirection::Inbound
                    && trace.start_line.starts_with("OPTIONS ")
                {
                    return trace;
                }
            }
        }
    })
    .await;

    assert!(!trace.redacted, "trace was redacted: {}", trace.start_line);
    assert!(
        trace.start_line.starts_with("OPTIONS ") && trace.start_line.contains(TARGET_USER),
        "request target missing from verbatim start line: {}",
        trace.start_line
    );
    assert!(
        trace.raw_message.contains(TARGET_USER),
        "request target missing from verbatim trace:\n{}",
        trace.raw_message
    );
    assert!(
        !trace.raw_message.contains("<redacted"),
        "verbatim trace contains a redaction marker:\n{}",
        trace.raw_message
    );
    assert_eq!(trace.sip_call_id.as_deref(), Some(options.call_id.as_str()));

    bounded("stop callee", callee.shutdown())
        .await
        .expect("callee shutdown");
    bounded(
        "stop caller",
        caller.shutdown_gracefully(Some(STEP_TIMEOUT)),
    )
    .await
    .expect("caller shutdown");
}
