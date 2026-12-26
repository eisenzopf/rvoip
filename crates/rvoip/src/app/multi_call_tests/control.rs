//! Hold, keypresses, transfer and recording.

use super::*;
use rvoip_core::adapter::TransferStatus;

const TARGET: &str = "sip:sales@example.com";

async fn one_call() -> (RvoipApp, Arc<TestAdapter>, Call) {
    let (app, adapter) = start(builder()).await;
    let mut events = app.subscribe_events();
    adapter.call().await;
    let connection = next_accepted(&mut events).await;
    let call = the_call(&app, &connection);
    (app, adapter, call)
}

async fn press(adapter: &TestAdapter, call: &Call, digits: &str) {
    adapter
        .send(AdapterEvent::Dtmf {
            connection_id: call.connection_id().clone(),
            digits: digits.into(),
            duration_ms: 100,
        })
        .await;
}

async fn soon<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// Start a transfer and wait until the adapter has been asked for it.
async fn transferring(
    adapter: &TestAdapter,
    call: &Call,
) -> (
    tokio::task::JoinHandle<AppResult<TransferOutcome>>,
    TransferAttemptId,
) {
    adapter.transfer.lock().unwrap().take();
    let transfer = tokio::spawn({
        let call = call.clone();
        async move { call.transfer(TARGET).await }
    });
    eventually("the transfer is submitted", || {
        adapter.transfer.lock().unwrap().is_some()
    })
    .await;
    let attempt = adapter.transfer.lock().unwrap().clone().unwrap();
    (transfer, attempt)
}

async fn report(adapter: &TestAdapter, call: &Call, attempt: TransferAttemptId, status_code: u16) {
    let reason = String::new();
    adapter
        .send(AdapterEvent::TransferStatus {
            connection_id: call.connection_id().clone(),
            attempt_id: Some(attempt),
            status: match status_code {
                100..=199 => TransferStatus::Progress {
                    status_code,
                    reason,
                },
                200..=299 => TransferStatus::Completed {
                    status_code,
                    reason,
                },
                _ => TransferStatus::Failed {
                    status_code,
                    reason,
                },
            },
        })
        .await;
}

#[tokio::test]
async fn hold_resume_and_keys_reach_the_caller() {
    let (_app, adapter, call) = one_call().await;
    call.hold().await.expect("hold");
    call.resume().await.expect("resume");
    call.send_dtmf("12#").await.expect("send keys");
    assert_eq!(
        *adapter.controls.lock().unwrap(),
        ["hold", "resume", "keys 12#"]
    );
}

#[tokio::test]
async fn controls_are_refused_once_the_call_is_over() {
    let (_app, adapter, call) = one_call().await;
    adapter.hang_up(call.connection_id()).await;
    call.ended().await;
    assert!(matches!(call.hold().await, Err(AppError::CallEnded)));
    assert!(matches!(call.resume().await, Err(AppError::CallEnded)));
    assert!(matches!(
        call.send_dtmf("1").await,
        Err(AppError::CallEnded)
    ));
    assert!(matches!(
        call.transfer(TARGET).await,
        Err(AppError::CallEnded)
    ));
    assert!(matches!(
        call.start_recording("any").await,
        Err(AppError::CallEnded)
    ));
    assert!(adapter.controls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn keys_arrive_in_order_and_end_with_the_call() {
    let (_app, adapter, call) = one_call().await;
    press(&adapter, &call, "12").await;
    assert_eq!(soon("key", call.next_key()).await, Some('1'));
    assert_eq!(soon("key", call.next_key()).await, Some('2'));
    // Giving up loses nothing.
    let none = tokio::time::timeout(Duration::from_millis(20), call.next_key()).await;
    assert!(none.is_err(), "no key was pressed");

    press(&adapter, &call, "3").await;
    adapter.hang_up(call.connection_id()).await;
    call.ended().await;
    assert_eq!(soon("key", call.next_key()).await, Some('3'));
    assert_eq!(soon("the end", call.next_key()).await, None);
}

#[tokio::test]
async fn two_readers_share_the_keys() {
    let (_app, adapter, call) = one_call().await;
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let call = call.clone();
            tokio::spawn(async move { call.next_key().await })
        })
        .collect();
    tokio::task::yield_now().await;
    press(&adapter, &call, "12").await;
    let mut keys = Vec::new();
    for reader in readers {
        keys.push(soon("each reader gets a key", reader).await.unwrap());
    }
    keys.sort_unstable();
    assert_eq!(keys, [Some('1'), Some('2')]);
}

#[tokio::test]
async fn unread_keys_are_bounded() {
    let (_app, adapter, call) = one_call().await;
    press(&adapter, &call, &"5".repeat(1_000)).await;
    adapter.hang_up(call.connection_id()).await;
    call.ended().await;
    let mut kept = 0;
    while soon("key", call.next_key()).await.is_some() {
        kept += 1;
    }
    assert_eq!(kept, 256);
}

#[tokio::test]
async fn a_transfer_waits_for_its_final_result() {
    let (_app, adapter, call) = one_call().await;
    let (transfer, attempt) = transferring(&adapter, &call).await;
    // Progress and another attempt's result are not the answer.
    report(&adapter, &call, attempt.clone(), 180).await;
    report(&adapter, &call, TransferAttemptId::new(), 486).await;
    assert!(matches!(
        call.transfer(TARGET).await,
        Err(AppError::Policy(_))
    ));
    report(&adapter, &call, attempt, 200).await;
    let outcome = soon("the transfer ends", transfer).await.unwrap();
    assert_eq!(outcome.expect("transferred"), TransferOutcome::Completed);
}

#[tokio::test]
async fn a_failed_transfer_keeps_the_caller() {
    let (_app, adapter, call) = one_call().await;
    let (transfer, attempt) = transferring(&adapter, &call).await;
    report(&adapter, &call, attempt, 486).await;
    assert!(matches!(
        soon("the transfer ends", transfer).await.unwrap(),
        Err(AppError::TransferFailed { status_code: 486 })
    ));
    call.hold().await.expect("the caller is still here");
}

#[tokio::test]
async fn a_result_just_before_the_hangup_is_still_reported() {
    let (_app, adapter, call) = one_call().await;
    let (transfer, attempt) = transferring(&adapter, &call).await;
    report(&adapter, &call, attempt, 200).await;
    adapter.hang_up(call.connection_id()).await;
    let outcome = soon("the transfer ends", transfer).await.unwrap();
    assert_eq!(outcome.expect("transferred"), TransferOutcome::Completed);
}

#[tokio::test]
async fn a_caller_who_leaves_ends_the_wait() {
    let (_app, adapter, call) = one_call().await;
    let (transfer, _) = transferring(&adapter, &call).await;
    adapter.hang_up(call.connection_id()).await;
    let outcome = soon("the transfer ends", transfer).await.unwrap();
    assert_eq!(outcome.expect("left"), TransferOutcome::CallerLeft);
}

#[tokio::test]
async fn an_abandoned_transfer_does_not_block_the_next() {
    let (_app, adapter, call) = one_call().await;
    let (transfer, _) = transferring(&adapter, &call).await;
    transfer.abort();
    let _ = transfer.await;
    let (transfer, attempt) = transferring(&adapter, &call).await;
    report(&adapter, &call, attempt, 200).await;
    soon("the transfer ends", transfer)
        .await
        .unwrap()
        .expect("transferred");
}

#[tokio::test]
async fn recording_needs_a_registered_sink() {
    let (_app, _adapter, call) = one_call().await;
    assert!(matches!(
        call.start_recording("missing").await,
        Err(AppError::Core(_))
    ));
}

/// Keys, hold and a transfer against a real SIP phone.
#[tokio::test]
async fn a_sip_caller_can_press_keys_be_held_and_be_transferred() {
    let app = builder()
        .sip(sip_callers())
        .build()
        .await
        .expect("build SIP app");
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (phone, phone_addr) = sip_endpoint("caller").await;
    let mut phone_events = phone.events().await.expect("phone events");
    let leg = invite(&phone, phone_addr, gateway).await;
    let connection = next_accepted(&mut events).await;
    answered(&phone, &leg).await;
    let call = the_call(&app, &connection);

    for key in ['4', '#'] {
        phone.send_dtmf(&leg, key).await.expect("press a key");
        assert_eq!(soon("the key arrives", call.next_key()).await, Some(key));
    }

    call.hold().await.expect("hold");
    call.resume().await.expect("resume");

    let transfer = tokio::spawn({
        let call = call.clone();
        async move { call.transfer(TARGET).await }
    });
    let refer_to = soon("the phone gets the REFER", async {
        loop {
            match phone_events.next().await.expect("phone events stay open") {
                rvoip_sip::Event::ReferReceived { refer_to, .. } => return refer_to,
                _ => {}
            }
        }
    })
    .await;
    assert_eq!(refer_to, TARGET);
    phone.accept_refer(&leg).await.expect("accept the REFER");
    phone
        .send_refer_notify(&leg, 200, "OK")
        .await
        .expect("report success");
    let outcome = soon("the transfer ends", transfer).await.unwrap();
    assert_eq!(outcome.expect("transferred"), TransferOutcome::Completed);

    call.end(EndReason::Normal).await.expect("hang up");
    let _ = phone.shutdown_gracefully(None).await;
}
