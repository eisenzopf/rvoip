//! RFC 3326 Reason values the remote party sends on a BYE reach the
//! application as `DiagnosticEvent::RemoteReason`, including a carrier-style
//! header with several comma-separated values.

#[path = "support/mod.rs"]
mod support;

use std::time::Duration;

use rvoip_sip::api::headers::SipRequestOptions;
use rvoip_sip::{DiagnosticEvent, RemoteReasonSource, SipReason};
use rvoip_sip_core::types::q850;
use support::establish_call;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inbound_bye_reason_values_reach_the_diagnostic_stream() {
    let call = establish_call().await;
    let mut diagnostics = call.bob.coord.subscribe_diagnostics();

    call.alice
        .bye(&call.call_id)
        .with_raw_header(
            rvoip_sip::HeaderName::Reason,
            r#"SIP;cause=200;text="Call completed elsewhere", Q.850;cause=16;text="a; b, \"c\"""#,
        )
        .expect("stage Reason header")
        .send()
        .await
        .expect("send BYE");

    let details = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match diagnostics.recv().await {
                Ok(DiagnosticEvent::RemoteReason(details)) => return details,
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(error) => panic!("diagnostic stream closed: {error}"),
            }
        }
    })
    .await
    .expect("RemoteReason diagnostic");

    assert_eq!(details.source, RemoteReasonSource::Bye);
    assert_eq!(
        details.reasons,
        vec![
            SipReason::sip(200, "Call completed elsewhere"),
            SipReason::q850(q850::NORMAL_CLEARING, Some(r#"a; b, "c""#)),
        ]
    );
    assert!(details.reasons[1].is_q850());

    tokio::time::sleep(Duration::from_millis(200)).await;
    call.bob.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inbound_bye_without_reason_publishes_no_remote_reason() {
    let call = establish_call().await;
    let mut diagnostics = call.bob.coord.subscribe_diagnostics();
    let mut bob_events = call.bob_events;

    call.alice
        .bye(&call.call_id)
        .send()
        .await
        .expect("send BYE");

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match bob_events.next().await {
                Some(rvoip_sip::Event::CallEnded { .. }) => return,
                Some(_) => continue,
                None => panic!("bob event stream closed"),
            }
        }
    })
    .await
    .expect("bob observed CallEnded");

    loop {
        match diagnostics.try_recv() {
            Ok(DiagnosticEvent::RemoteReason(details)) => {
                panic!("unexpected RemoteReason {details:?}")
            }
            Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(_) => break,
        }
    }

    call.bob.shutdown().await;
}
