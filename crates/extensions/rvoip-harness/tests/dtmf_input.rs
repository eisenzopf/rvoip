//! Caller DTMF reaches an in-process AI session that accepts it, and is
//! refused for one that does not.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rvoip_core::adapter::{AdapterEvent, ConnectionAdapter, EndReason, OriginateRequest};
use rvoip_core::capability::CapabilityDescriptor;
use rvoip_core::commands::MuteDirection;
use rvoip_core::connection::{Direction, Transport};
use rvoip_core::error::{Result, RvoipError};
use rvoip_core::ids::{ConnectionId, ParticipantId, SessionId};
use rvoip_harness::{
    DialogInputEvent, DialogInputKind, InProcessAiAdapter, InProcessAiConfig, InProcessAiMedia,
    InProcessAiSession, InProcessAiSessionFactory, InProcessAiSessionLifecycle,
    InProcessAiSessionRequest, InputSupport,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(5);

/// Reports every keypress it reads; reads none until `start` says so.
struct KeypadFactory {
    digits: mpsc::UnboundedSender<char>,
    start: Arc<tokio::sync::Semaphore>,
}

struct KeypadSession {
    digits: mpsc::UnboundedSender<char>,
    start: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl InProcessAiSessionFactory for KeypadFactory {
    async fn create(&self, _: InProcessAiSessionRequest) -> Result<Box<dyn InProcessAiSession>> {
        Ok(Box::new(KeypadSession {
            digits: self.digits.clone(),
            start: Arc::clone(&self.start),
        }))
    }
}

#[async_trait]
impl InProcessAiSession for KeypadSession {
    async fn run(
        self: Box<Self>,
        mut media: InProcessAiMedia,
        mut lifecycle: InProcessAiSessionLifecycle,
        cancellation: CancellationToken,
    ) -> Result<()> {
        let mut input = media.take_input().expect("session accepts DTMF");
        assert!(media.take_input().is_none(), "the receiver is taken once");
        let mut reading = false;
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Ok(()),
                request = lifecycle.recv() => {
                    let Some(request) = request else { return Ok(()) };
                    request.acknowledge();
                }
                permit = self.start.acquire(), if !reading => {
                    permit.expect("semaphore open").forget();
                    reading = true;
                }
                event = input.recv(), if reading => {
                    let Some(event) = event else { return Ok(()) };
                    let DialogInputEvent::Dtmf { digit, .. } = event else {
                        panic!("unexpected input kind");
                    };
                    let _ = self.digits.send(digit);
                }
                _ = media.recv() => {}
            }
        }
    }

    fn supports_input(&self, kind: DialogInputKind) -> bool {
        kind == DialogInputKind::Dtmf
    }
}

async fn originate(
    adapter: &Arc<InProcessAiAdapter>,
) -> (ConnectionId, mpsc::Receiver<AdapterEvent>) {
    let events = adapter.subscribe_events();
    let handle = adapter
        .originate(
            OriginateRequest::new(
                SessionId::new(),
                ParticipantId::new(),
                "keypad",
                Direction::Outbound,
                CapabilityDescriptor::default(),
            )
            .with_transport(Transport::InProcessAi),
        )
        .await
        .expect("prepare AI connection");
    (handle.connection.id, events)
}

async fn next_digit(digits: &mut mpsc::UnboundedReceiver<char>) -> char {
    tokio::time::timeout(DEADLINE, digits.recv())
        .await
        .expect("timed out waiting for a digit")
        .expect("session running")
}

fn keypad(
    started: bool,
) -> (
    Arc<InProcessAiAdapter>,
    mpsc::UnboundedReceiver<char>,
    Arc<tokio::sync::Semaphore>,
) {
    let (digits, received) = mpsc::unbounded_channel();
    let start = Arc::new(tokio::sync::Semaphore::new(usize::from(started)));
    let adapter = InProcessAiAdapter::new(
        InProcessAiConfig::default(),
        Arc::new(KeypadFactory {
            digits,
            start: Arc::clone(&start),
        }),
    )
    .expect("valid adapter");
    (adapter, received, start)
}

#[tokio::test]
async fn keypresses_arrive_once_in_order_and_only_while_input_is_open() {
    let (adapter, mut digits, _start) = keypad(true);
    let (id, _events) = originate(&adapter).await;
    assert_eq!(adapter.dtmf_input_support(&id), InputSupport::Supported);
    assert!(matches!(
        adapter.send_dtmf(id.clone(), "1", 100).await,
        Err(RvoipError::InvalidState(_))
    ));
    adapter.activate_outbound(id.clone()).await.unwrap();

    adapter.send_dtmf(id.clone(), "55#", 100).await.unwrap();
    adapter.send_dtmf(id.clone(), "d", 100).await.unwrap();
    for expected in ['5', '5', '#', 'D'] {
        assert_eq!(next_digit(&mut digits).await, expected);
    }

    // All or none: one bad character refuses the whole string.
    assert!(matches!(
        adapter.send_dtmf(id.clone(), "1x", 100).await,
        Err(RvoipError::AdmissionRejected(_))
    ));

    // Digits pressed while held or muted are discarded, not replayed.
    adapter.hold(id.clone()).await.unwrap();
    adapter.send_dtmf(id.clone(), "1", 100).await.unwrap();
    adapter.resume(id.clone()).await.unwrap();
    adapter.mute(id.clone(), MuteDirection::Send).await.unwrap();
    adapter.send_dtmf(id.clone(), "2", 100).await.unwrap();
    adapter
        .unmute(id.clone(), MuteDirection::Send)
        .await
        .unwrap();
    // Muting the AI's voice leaves its input open.
    adapter
        .mute(id.clone(), MuteDirection::Receive)
        .await
        .unwrap();
    adapter.send_dtmf(id.clone(), "3", 100).await.unwrap();
    assert_eq!(next_digit(&mut digits).await, '3');

    adapter.end(id.clone(), EndReason::Normal).await.unwrap();
    assert!(matches!(
        adapter.send_dtmf(id.clone(), "4", 100).await,
        Err(RvoipError::ConnectionNotFound(_))
    ));
    assert_eq!(adapter.dtmf_input_support(&id), InputSupport::Unknown);
    assert!(digits.try_recv().is_err());
}

#[tokio::test]
async fn a_busy_session_keeps_queued_keypresses_across_hold_and_the_queue_is_bounded() {
    let (adapter, mut digits, start) = keypad(false);
    let (id, _events) = originate(&adapter).await;
    adapter.activate_outbound(id.clone()).await.unwrap();

    adapter.send_dtmf(id.clone(), "12", 100).await.unwrap();
    // More than the queue holds: refused whole.
    assert!(matches!(
        adapter.send_dtmf(id.clone(), &"9".repeat(63), 100).await,
        Err(RvoipError::AdmissionRejected(_))
    ));
    adapter.hold(id.clone()).await.unwrap();
    start.add_permits(1);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(digits.try_recv().is_err(), "nothing crosses while held");
    adapter.resume(id.clone()).await.unwrap();
    assert_eq!(next_digit(&mut digits).await, '1');
    assert_eq!(next_digit(&mut digits).await, '2');

    adapter.end(id, EndReason::Normal).await.unwrap();
    assert!(digits.try_recv().is_err());
}

#[tokio::test]
async fn a_session_that_does_not_accept_dtmf_reports_it_as_unsupported() {
    let adapter = InProcessAiAdapter::echo(InProcessAiConfig::default()).unwrap();
    let (id, _events) = originate(&adapter).await;
    adapter.activate_outbound(id.clone()).await.unwrap();
    assert_eq!(adapter.dtmf_input_support(&id), InputSupport::Unsupported);
    assert!(matches!(
        adapter.send_dtmf(id.clone(), "1", 100).await,
        Err(RvoipError::NotImplemented(_))
    ));
    assert!(adapter.is_connection_live(&id));
    adapter.end(id, EndReason::Normal).await.unwrap();
}
