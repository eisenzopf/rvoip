//! SIP_API_DESIGN_2 §10 verification #28 — OPTIONS timeout honors
//! `OptionsBuilder::with_timeout(Duration)`.
//!
//! Aims an OPTIONS at a black-hole address (no listener) with a short
//! per-request timeout. The dialog-core transaction layer must time
//! out within the configured duration and bubble a `SessionError`
//! up to the caller.

use std::time::{Duration, Instant};

use rvoip_sip::api::unified::Config;
use rvoip_sip::{RequestDispatchReason, SessionError};
use rvoip_sip_core::Method;

#[path = "support/free_port.rs"]
mod free_port;

// A port nothing is listening on. Loopback IP keeps DNS resolution
// instant; we want the timer to be exercised, not name resolution.
const BLACKHOLE_PORT: u16 = 17091;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn options_with_timeout_returns_within_configured_duration() {
    let _ = tracing_subscriber::fmt::try_init();

    let (coord, _) = free_port::coordinator_on_free_udp_port("coordinator", |port| {
        Config::local("opt-timeout", port)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let started = Instant::now();
    let result = coord
        .options(format!("sip:nobody@127.0.0.1:{BLACKHOLE_PORT}"))
        .with_timeout(Duration::from_millis(600))
        .send()
        .await;
    let elapsed = started.elapsed();

    // Dialog-core crosses the adapter boundary as a DialogError carrying a
    // typed dispatch reason. Read it through the typed accessor rather than
    // requiring the public Display representation to expose lower-layer
    // diagnostics.
    let err = result.expect_err("OPTIONS to a black-hole address must not return Ok");
    let detail = match &err {
        SessionError::DialogError(detail) => detail,
        other => panic!("expected typed dialog timeout, got {other:?}"),
    };
    assert_eq!(
        err.request_dispatch_reason(),
        Some((Method::Options, RequestDispatchReason::Timeout)),
        "unexpected error: {err:?}"
    );

    let display = err.to_string();
    assert!(display.contains("redacted(bytes="));
    assert!(!display.contains(detail.as_str()));
    assert!(!display.contains("reason=timeout"));

    // The whole call must complete within ~timeout + small slack
    // budget. Without the per-request timeout, dialog-core defaults
    // to 8 seconds (see `send_options_out_of_dialog_with_options`),
    // which would blow this assertion.
    assert!(
        elapsed < Duration::from_secs(3),
        "with_timeout(600ms) must not stall for 8s default; elapsed = {elapsed:?}"
    );
    assert!(
        elapsed >= Duration::from_millis(500),
        "must not return earlier than the configured timeout; elapsed = {elapsed:?}"
    );
}
