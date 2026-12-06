//! Application-profile handler concurrency on one connection.
//!
//! `application_handler_concurrency = 1` (default) keeps the historical inline
//! behaviour; above 1 the handler runs on its own task so a cancellation
//! command is dispatched while a long-running command is still pending, with a
//! single reply per request and bounded in-flight work.
use async_trait::async_trait;
use rvoip_auth_core::{bearer_stub, AuthenticatedPrincipal, BearerAuthError, BearerValidator};
use rvoip_core::identity::IdentityAssurance;
use rvoip_uctp::{
    application::{ApplicationContext, ApplicationError, ApplicationHandler},
    envelope::UctpEnvelope,
    payloads::auth,
    state::{UctpCoordinator, UctpCoordinatorCaps, ENVELOPE_CHANNEL_CAP},
    types::MessageType,
};
use serde_json::json;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;

const PROFILE: &str = "example/control-v1";

/// Blocks every call until the test adds a permit; records how many calls
/// started and the per-connection cancellation token.
struct BlockingHandler {
    calls: AtomicUsize,
    release: Semaphore,
    closed: Mutex<Option<CancellationToken>>,
    /// Set once the in-flight `handle` future has been dropped.
    dropped: Arc<AtomicBool>,
}

/// Flags the owning `handle` future as dropped, so a test can observe that the
/// task really ended rather than only that the connection closed.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl BlockingHandler {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            release: Semaphore::new(0),
            closed: Mutex::new(None),
            dropped: Arc::new(AtomicBool::new(false)),
        })
    }

    fn release_one(&self) {
        self.release.add_permits(1);
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ApplicationHandler for BlockingHandler {
    fn profile(&self) -> &'static str {
        PROFILE
    }

    async fn handle(
        &self,
        context: ApplicationContext,
        request: UctpEnvelope,
    ) -> Result<UctpEnvelope, ApplicationError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.closed.lock().unwrap() = Some(context.closed);
        let _drop_flag = DropFlag(self.dropped.clone());
        // Wait until the test releases this call.
        let _ = self.release.acquire().await;
        Ok(UctpEnvelope::new(
            MessageType::Ack,
            json!({ "echo": request.id }),
        ))
    }
}

struct NeverCompletes {
    calls: AtomicUsize,
}

#[async_trait]
impl ApplicationHandler for NeverCompletes {
    fn profile(&self) -> &'static str {
        PROFILE
    }

    async fn handle(
        &self,
        _context: ApplicationContext,
        _request: UctpEnvelope,
    ) -> Result<UctpEnvelope, ApplicationError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }
}

fn coordinator_with(
    handler: Arc<dyn ApplicationHandler>,
    caps: UctpCoordinatorCaps,
) -> (
    Arc<UctpCoordinator>,
    mpsc::Sender<UctpEnvelope>,
    mpsc::Receiver<UctpEnvelope>,
) {
    let (input, in_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (output, out_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let (events, _events_rx) = mpsc::channel(ENVELOPE_CHANNEL_CAP);
    let coordinator = UctpCoordinator::start_full_with_caps(
        "websocket",
        in_rx,
        output,
        events,
        bearer_stub(),
        Arc::new(rvoip_uctp::state::default_v0_descriptor()),
        rvoip_uctp::state::rejecting_handler(),
        caps,
    );
    coordinator.set_application_handler(handler);
    (coordinator, input, out_rx)
}

async fn receive(output: &mut mpsc::Receiver<UctpEnvelope>) -> UctpEnvelope {
    tokio::time::timeout(Duration::from_secs(3), output.recv())
        .await
        .expect("reply within 3 s")
        .expect("output open")
}

async fn authenticate(
    input: &mpsc::Sender<UctpEnvelope>,
    output: &mut mpsc::Receiver<UctpEnvelope>,
) {
    input
        .send(UctpEnvelope::new(
            MessageType::AuthHello,
            serde_json::to_value(auth::AuthHello {
                device: auth::Device {
                    id: "dev_concurrency".into(),
                    kind: "desktop".into(),
                    platform: "test".into(),
                    sdk_version: "test/1".into(),
                },
                auth_methods: vec!["bearer".into()],
                capabilities: json!({}),
            })
            .unwrap(),
        ))
        .await
        .unwrap();
    let challenge = receive(output).await;
    assert_eq!(challenge.msg_type, MessageType::AuthChallenge);
    let mut response = UctpEnvelope::new(
        MessageType::AuthResponse,
        serde_json::to_value(auth::AuthResponse {
            method: "bearer".into(),
            credential: "test-token".into(),
            actor_token: None,
        })
        .unwrap(),
    );
    response.in_reply_to = Some(challenge.id);
    input.send(response).await.unwrap();
    assert_eq!(receive(output).await.msg_type, MessageType::AuthSession);
}

fn command() -> UctpEnvelope {
    let mut request = UctpEnvelope::new(
        MessageType::MessageSend,
        json!({
            "profile": PROFILE, "to": ["part_recipient"], "medium": "sms", "body": "fixture"
        }),
    );
    request.cid = Some("conv_concurrency".into());
    request.sid = Some("sess_concurrency".into());
    request.connid = Some("conn_concurrency".into());
    request
}

async fn wait_calls(handler: &Arc<BlockingHandler>, expected: usize) {
    for _ in 0..300 {
        if handler.calls() >= expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "handler started {} calls, expected {expected}",
        handler.calls()
    );
}

fn caps_with(concurrency: usize) -> UctpCoordinatorCaps {
    let mut caps = UctpCoordinatorCaps::default();
    caps.application_handler_concurrency = concurrency;
    caps
}

#[tokio::test]
async fn concurrency_one_keeps_the_inline_ordering() {
    let handler = BlockingHandler::new();
    let (coordinator, input, mut output) =
        coordinator_with(handler.clone(), UctpCoordinatorCaps::default());
    authenticate(&input, &mut output).await;

    let first = command();
    let second = command();
    input.send(first.clone()).await.unwrap();
    wait_calls(&handler, 1).await;

    // The default caps run the handler inline: the second request cannot start
    // while the first is pending.
    input.send(second.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        handler.calls(),
        1,
        "inline handler must not run concurrently"
    );

    handler.release_one();
    let reply = receive(&mut output).await;
    assert_eq!(reply.in_reply_to.as_deref(), Some(first.id.as_str()));
    wait_calls(&handler, 2).await;
    handler.release_one();
    let reply = receive(&mut output).await;
    assert_eq!(reply.in_reply_to.as_deref(), Some(second.id.as_str()));
    coordinator.shutdown().await;
}

#[tokio::test]
async fn concurrency_above_one_dispatches_a_second_request_while_the_first_pends() {
    let handler = BlockingHandler::new();
    let (coordinator, input, mut output) = coordinator_with(handler.clone(), caps_with(2));
    authenticate(&input, &mut output).await;

    let first = command();
    let second = command();
    input.send(first.clone()).await.unwrap();
    wait_calls(&handler, 1).await;
    input.send(second.clone()).await.unwrap();
    // Both handlers run at once, before any reply.
    wait_calls(&handler, 2).await;

    handler.release_one();
    handler.release_one();
    let mut replied: Vec<String> = Vec::new();
    for _ in 0..2 {
        let reply = receive(&mut output).await;
        assert_eq!(reply.msg_type, MessageType::Ack);
        assert_eq!(
            (&reply.cid, &reply.sid, &reply.connid),
            (&first.cid, &first.sid, &first.connid),
            "reply correlation is preserved for concurrent calls"
        );
        replied.push(reply.in_reply_to.clone().expect("in_reply_to"));
    }
    replied.sort();
    let mut expected = vec![first.id.clone(), second.id.clone()];
    expected.sort();
    assert_eq!(replied, expected, "one reply per request");
    coordinator.shutdown().await;
}

#[tokio::test]
async fn saturated_concurrency_refuses_instead_of_queueing() {
    let handler = BlockingHandler::new();
    let (coordinator, input, mut output) = coordinator_with(handler.clone(), caps_with(2));
    authenticate(&input, &mut output).await;

    input.send(command()).await.unwrap();
    wait_calls(&handler, 1).await;
    input.send(command()).await.unwrap();
    wait_calls(&handler, 2).await;

    // Every slot is taken: the third request is refused explicitly, not queued
    // behind the long-running handlers.
    let third = command();
    input.send(third.clone()).await.unwrap();
    let refused = receive(&mut output).await;
    assert_eq!(refused.msg_type, MessageType::Error);
    assert_eq!(refused.payload["code"], 429);
    assert_eq!(refused.payload["reason"], "application-handler-busy");
    assert_eq!(refused.in_reply_to.as_deref(), Some(third.id.as_str()));

    handler.release_one();
    handler.release_one();
    for _ in 0..2 {
        assert_eq!(receive(&mut output).await.msg_type, MessageType::Ack);
    }
    coordinator.shutdown().await;
}

#[tokio::test]
async fn a_stalled_handler_times_out_without_wedging_the_driver() {
    let handler = Arc::new(NeverCompletes {
        calls: AtomicUsize::new(0),
    });
    let mut caps = caps_with(2);
    caps.application_handler_timeout = Duration::from_millis(200);
    let (coordinator, input, mut output) = coordinator_with(handler.clone(), caps);
    authenticate(&input, &mut output).await;

    let request = command();
    input.send(request.clone()).await.unwrap();
    let timed_out = receive(&mut output).await;
    assert_eq!(timed_out.msg_type, MessageType::Error);
    assert_eq!(timed_out.payload["code"], 504);
    assert_eq!(timed_out.payload["reason"], "application-handler-timeout");
    assert_eq!(timed_out.in_reply_to.as_deref(), Some(request.id.as_str()));
    assert_eq!(handler.calls.load(Ordering::SeqCst), 1);

    // The driver is still free: legacy signaling is serviced.
    let mut legacy = UctpEnvelope::new(
        MessageType::MessageSend,
        json!({"to":["part_recipient"], "medium":"sms", "body":"fixture"}),
    );
    legacy.connid = Some("conn_concurrency".into());
    input.send(legacy.clone()).await.unwrap();
    let after = receive(&mut output).await;
    assert_eq!(after.in_reply_to.as_deref(), Some(legacy.id.as_str()));
    coordinator.shutdown().await;
}

#[tokio::test]
async fn connection_close_cancels_the_in_flight_handler() {
    let handler = BlockingHandler::new();
    let (coordinator, input, mut output) = coordinator_with(handler.clone(), caps_with(2));
    authenticate(&input, &mut output).await;
    input.send(command()).await.unwrap();
    wait_calls(&handler, 1).await;
    let closed = handler
        .closed
        .lock()
        .unwrap()
        .clone()
        .expect("context token");

    coordinator.shutdown().await;
    assert!(
        closed.is_cancelled(),
        "an in-flight concurrent handler must observe the connection closing"
    );
    // The handler ignores `closed`, so only the coordinator can end its task.
    for _ in 0..300 {
        if handler.dropped.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the in-flight handler task must end when the connection closes");
}

/// Panics on every call.
struct PanicHandler;

#[async_trait]
impl ApplicationHandler for PanicHandler {
    fn profile(&self) -> &'static str {
        PROFILE
    }

    async fn handle(
        &self,
        _context: ApplicationContext,
        _request: UctpEnvelope,
    ) -> Result<UctpEnvelope, ApplicationError> {
        panic!("handler panic under test")
    }
}

#[tokio::test]
async fn a_panicking_handler_gets_an_error_reply_and_keeps_the_connection() {
    let (coordinator, input, mut output) = coordinator_with(Arc::new(PanicHandler), caps_with(2));
    authenticate(&input, &mut output).await;

    // The panic is answered, not left pending, and the driver survives it: a
    // second request on the same connection gets its own reply too.
    for _ in 0..2 {
        let request = command();
        input.send(request.clone()).await.unwrap();
        let reply = receive(&mut output).await;
        assert_eq!(reply.msg_type, MessageType::Error);
        assert_eq!(reply.payload["code"], 500);
        assert_eq!(reply.payload["reason"], "application-handler-panic");
        assert_eq!(reply.in_reply_to.as_deref(), Some(request.id.as_str()));
    }
    coordinator.shutdown().await;
}

/// A validator that grants the application scope, mirroring `bearer_stub`.
struct _ScopeMarker;
#[async_trait]
impl BearerValidator for _ScopeMarker {
    async fn validate(&self, token: &str) -> Result<IdentityAssurance, BearerAuthError> {
        Ok(self.validate_principal(token).await?.assurance)
    }
    async fn validate_principal(
        &self,
        token: &str,
    ) -> Result<AuthenticatedPrincipal, BearerAuthError> {
        bearer_stub().validate_principal(token).await
    }
}
