//! `CancelBuilder` after a provisional response (issue #554).
//!
//! A raw-UDP UAS answers the INVITE with 100 Trying and 180 Ringing, then
//! 200/487 once it sees the CANCEL. The UAC waits for `Ringing` and sends
//! the CANCEL through `UnifiedCoordinator::cancel`, so these tests cover:
//!
//! - `send()` is accepted from `Ringing` (it used to be accepted only in
//!   `Initiating`), and the call ends `Cancelled` as a hangup would;
//! - `with_sip_reason` puts the exact protocol and cause on the wire;
//! - `with_reason` keeps its documented `SIP ;cause=200` rendering.

mod support;

use std::sync::Arc;
use std::time::Duration;

use rvoip_sip::api::unified::{Config, UnifiedCoordinator};
use rvoip_sip::types::CallState;
use rvoip_sip::{CallId, SipReason};
use rvoip_sip_core::types::q850;

use support::free_port::coordinator_on_free_udp_port;
use support::{boot_ringing_uas, RingingUas};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_stack_size(8 * 1024 * 1024)
        .enable_all()
        .build()
        .expect("CANCEL builder runtime")
}

async fn ringing_call(name: &str) -> (Arc<UnifiedCoordinator>, RingingUas, CallId) {
    let uas = boot_ringing_uas(Duration::from_millis(20)).await;
    let (coord, uac_port) =
        coordinator_on_free_udp_port("UAC coordinator", |port| Config::local(name, port)).await;

    let call_id = coord
        .invite(
            Some(format!("sip:alice@127.0.0.1:{uac_port}")),
            format!("sip:bob@{}", uas.addr),
        )
        .send()
        .await
        .expect("invite().send()");

    wait_for_state(&coord, &call_id, |state| state == CallState::Ringing)
        .await
        .unwrap_or_else(|last| panic!("call never reached Ringing; last state {last:?}"));
    (coord, uas, call_id)
}

/// Poll until `accept` matches, returning the last state seen on timeout.
async fn wait_for_state(
    coord: &Arc<UnifiedCoordinator>,
    call_id: &CallId,
    accept: impl Fn(CallState) -> bool,
) -> Result<(), Option<CallState>> {
    let mut last = None;
    for _ in 0..250 {
        if let Ok(state) = coord.get_state(call_id).await {
            if accept(state) {
                return Ok(());
            }
            last = Some(state);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(last)
}

/// Wait until the call is `Cancelled` or already released.
async fn wait_for_cancelled(coord: &Arc<UnifiedCoordinator>, call_id: &CallId) {
    let mut last = None;
    for _ in 0..250 {
        match coord.get_state(call_id).await {
            Ok(CallState::Cancelled) | Err(_) => return,
            Ok(state) => last = Some(state),
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("call did not end Cancelled; last state {last:?}");
}

fn reason_lines(raw: &str) -> Vec<String> {
    raw.lines()
        .filter(|line| line.to_ascii_lowercase().starts_with("reason:"))
        .map(str::to_string)
        .collect()
}

#[test]
fn cancel_with_sip_reason_from_ringing_sends_exact_reason() {
    runtime().block_on(async {
        let _ = tracing_subscriber::fmt::try_init();
        let (coord, uas, call_id) = ringing_call("alice-cancel-q850").await;

        coord
            .cancel(&call_id)
            .with_sip_reason(SipReason::q850(
                q850::NORMAL_CLEARING,
                Some("Normal call clearing"),
            ))
            .send()
            .await
            .expect("CANCEL from Ringing must be accepted");

        let cancel = uas
            .wait_for(|r| r.method == "CANCEL", Duration::from_secs(5))
            .await
            .expect("UAS never saw the CANCEL");
        let reasons = reason_lines(&cancel.raw);
        assert_eq!(
            reasons.len(),
            1,
            "one Reason header; wire =\n{}",
            cancel.raw
        );
        let reason = &reasons[0];
        assert!(reason.contains("Q.850"), "protocol kept: {reason}");
        assert!(reason.contains("cause=16"), "cause kept: {reason}");
        assert!(
            reason.contains("Normal call clearing"),
            "text kept: {reason}"
        );
        assert!(!reason.contains("cause=200"), "no SIP cause 200: {reason}");

        wait_for_cancelled(&coord, &call_id).await;

        uas.shutdown();
        coord.shutdown();
    });
}

#[test]
fn cancel_with_reason_from_ringing_keeps_sip_cause_200() {
    runtime().block_on(async {
        let _ = tracing_subscriber::fmt::try_init();
        let (coord, uas, call_id) = ringing_call("alice-cancel-text").await;

        coord
            .cancel(&call_id)
            .with_reason("Call completed elsewhere")
            .send()
            .await
            .expect("CANCEL from Ringing must be accepted");

        let cancel = uas
            .wait_for(|r| r.method == "CANCEL", Duration::from_secs(5))
            .await
            .expect("UAS never saw the CANCEL");
        let reasons = reason_lines(&cancel.raw);
        assert_eq!(
            reasons.len(),
            1,
            "one Reason header; wire =\n{}",
            cancel.raw
        );
        let reason = &reasons[0];
        assert!(reason.contains("SIP"), "SIP protocol: {reason}");
        assert!(reason.contains("cause=200"), "SIP cause 200: {reason}");
        assert!(
            reason.contains("Call completed elsewhere"),
            "text kept: {reason}"
        );

        uas.shutdown();
        coord.shutdown();
    });
}
