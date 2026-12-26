//! Many callers on one app: isolation, admission, cleanup and limits.

mod agent;
mod conference;
mod control;
mod dial;

use super::*;
use std::sync::atomic::AtomicUsize;

use rvoip_core::adapter::OriginateRequest;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, AdapterLifecycleCapabilities, AdapterLifecycleSink,
    AdapterLifecycleSinkSlot, ConnectionHandle, EndReason, RejectReason, SignatureHeaders,
    TransferAttemptId, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, NegotiatedCodecs};
use rvoip_core::connection::{
    Connection, ConnectionState, Direction, Transport as CoreTransport, TransportHandle,
};
use rvoip_core::error::{Result as CoreResult, RvoipError};
use rvoip_core::ids::{ParticipantId, SessionId};
use rvoip_core::message::Message;
use rvoip_core::store::MessageFilter;
use rvoip_core::stream::MediaStream;

/// A SIP-shaped adapter driven by the test. It ends a connection the way the
/// real ones do: `end` returns, and `Ended` follows as an event. Like every
/// adapter the app registers, it meets core's fail-closed inbound contract:
/// its liveness is authoritative and it never drops a terminal event.
struct TestAdapter {
    lifecycle: AdapterLifecycleSinkSlot,
    events: mpsc::Sender<AdapterEvent>,
    inbound: StdMutex<Option<mpsc::Receiver<AdapterEvent>>>,
    live: StdMutex<HashSet<ConnectionId>>,
    rejected: StdMutex<Vec<(ConnectionId, RejectReason)>>,
    accepted: StdMutex<Vec<ConnectionId>>,
    sent: StdMutex<Vec<(ConnectionId, String)>>,
    refuse_accept: AtomicBool,
    /// The controls the app used, in order.
    controls: StdMutex<Vec<String>>,
    transfer: StdMutex<Option<TransferAttemptId>>,
}

impl TestAdapter {
    fn new() -> Arc<Self> {
        let (events, inbound) = mpsc::channel(64);
        Arc::new(Self {
            lifecycle: AdapterLifecycleSinkSlot::default(),
            events,
            inbound: StdMutex::new(Some(inbound)),
            live: StdMutex::default(),
            rejected: StdMutex::default(),
            accepted: StdMutex::default(),
            sent: StdMutex::default(),
            refuse_accept: AtomicBool::new(false),
            controls: StdMutex::default(),
            transfer: StdMutex::default(),
        })
    }

    async fn call(&self) -> ConnectionId {
        let id = ConnectionId::new();
        self.live.lock().unwrap().insert(id.clone());
        self.send(AdapterEvent::InboundConnection {
            connection: Connection {
                id: id.clone(),
                session_id: SessionId::new(),
                participant_id: ParticipantId::new(),
                transport: CoreTransport::Sip,
                direction: Direction::Inbound,
                state: ConnectionState::Connecting,
                capabilities: CapabilityDescriptor::default(),
                negotiated_codecs: NegotiatedCodecs::default(),
                streams: vec![],
                messaging_enabled: true,
                transport_handle: TransportHandle(Arc::new(())),
                opened_at: chrono::Utc::now(),
                closed_at: None,
            },
        })
        .await;
        id
    }

    async fn message(&self, id: &ConnectionId, text: &str) {
        self.send(AdapterEvent::Message {
            connection_id: id.clone(),
            text: text.into(),
        })
        .await;
    }

    /// The end goes through the event queue, behind everything sent
    /// before it. Once core has stopped reading that queue, it goes through
    /// the lifecycle sink, as the fail-closed contract requires.
    async fn hang_up(&self, id: &ConnectionId) {
        if self.live.lock().unwrap().remove(id) {
            let ended = AdapterEvent::Ended {
                connection_id: id.clone(),
                reason: EndReason::Normal,
            };
            if let Err(mpsc::error::SendError(ended)) = self.events.send(ended).await {
                assert!(
                    self.lifecycle.deliver_terminal(ended).await,
                    "core takes the end"
                );
            }
        }
    }

    async fn send(&self, event: AdapterEvent) {
        self.events.send(event).await.expect("adapter event");
    }

    fn sent_to(&self, id: &ConnectionId) -> Vec<String> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(to, _)| to == id)
            .map(|(_, text)| text.clone())
            .collect()
    }

    fn is_live(&self, id: &ConnectionId) -> bool {
        self.live.lock().unwrap().contains(id)
    }
}

#[async_trait::async_trait]
impl ConnectionAdapter for TestAdapter {
    fn transport(&self) -> CoreTransport {
        CoreTransport::Sip
    }
    fn kind(&self) -> AdapterKind {
        AdapterKind::Interop
    }
    fn lifecycle_capabilities(&self) -> AdapterLifecycleCapabilities {
        AdapterLifecycleCapabilities::FAIL_CLOSED_INBOUND
    }
    fn install_lifecycle_sink(&self, sink: Arc<dyn AdapterLifecycleSink>) -> CoreResult<()> {
        self.lifecycle
            .install(sink)
            .map_err(|_| RvoipError::InvalidState("test lifecycle sink already installed"))
    }
    fn is_connection_live(&self, id: &ConnectionId) -> bool {
        self.is_live(id)
    }
    async fn originate(&self, _: OriginateRequest) -> CoreResult<ConnectionHandle> {
        Err(RvoipError::NotImplemented("originate"))
    }
    async fn accept(&self, id: ConnectionId) -> CoreResult<()> {
        if self.refuse_accept.load(Ordering::SeqCst) {
            return Err(RvoipError::InvalidState("test refuses to accept"));
        }
        self.accepted.lock().unwrap().push(id);
        Ok(())
    }
    async fn reject(&self, id: ConnectionId, reason: RejectReason) -> CoreResult<()> {
        self.rejected.lock().unwrap().push((id.clone(), reason));
        self.hang_up(&id).await;
        Ok(())
    }
    async fn end(&self, id: ConnectionId, _: EndReason) -> CoreResult<()> {
        self.hang_up(&id).await;
        Ok(())
    }
    async fn hold(&self, _: ConnectionId) -> CoreResult<()> {
        self.controls.lock().unwrap().push("hold".into());
        Ok(())
    }
    async fn resume(&self, _: ConnectionId) -> CoreResult<()> {
        self.controls.lock().unwrap().push("resume".into());
        Ok(())
    }
    async fn transfer_with_attempt(
        &self,
        _: ConnectionId,
        attempt: TransferAttemptId,
        target: TransferTarget,
    ) -> CoreResult<()> {
        let TransferTarget::Uri(target) = target else {
            return Err(RvoipError::NotImplemented("only URIs"));
        };
        *self.transfer.lock().unwrap() = Some(attempt);
        self.controls
            .lock()
            .unwrap()
            .push(format!("transfer {target}"));
        Ok(())
    }
    async fn transfer(&self, _: ConnectionId, _: TransferTarget) -> CoreResult<()> {
        Ok(())
    }
    async fn streams(&self, _: ConnectionId) -> CoreResult<Vec<Arc<dyn MediaStream>>> {
        Ok(vec![])
    }
    async fn send_message(&self, id: ConnectionId, message: Message) -> CoreResult<()> {
        let text = String::from_utf8_lossy(&message.body).into_owned();
        self.sent.lock().unwrap().push((id, text));
        Ok(())
    }
    async fn send_dtmf(&self, _: ConnectionId, keys: &str, _: u32) -> CoreResult<()> {
        self.controls.lock().unwrap().push(format!("keys {keys}"));
        Ok(())
    }
    async fn renegotiate_media(
        &self,
        _: ConnectionId,
        _: CapabilityDescriptor,
    ) -> CoreResult<NegotiatedCodecs> {
        Ok(NegotiatedCodecs::default())
    }
    fn subscribe_events(&self) -> mpsc::Receiver<AdapterEvent> {
        self.inbound.lock().unwrap().take().expect("one subscriber")
    }
    fn capabilities(&self) -> CapabilityDescriptor {
        CapabilityDescriptor::default()
    }
    async fn verify_request_signature(
        &self,
        _: ConnectionId,
        _: SignatureHeaders,
    ) -> CoreResult<IdentityAssurance> {
        Ok(IdentityAssurance::Anonymous)
    }
}

fn builder() -> RvoipAppBuilder {
    RvoipApp::builder()
        .callers(CallerPolicy::sip_only())
        .users(UserPolicy::named(["agent"]))
        .router(AssignmentPolicy::fixed("agent"))
}

async fn start(builder: RvoipAppBuilder) -> (RvoipApp, Arc<TestAdapter>) {
    let app = builder.build().await.expect("build app");
    let adapter = TestAdapter::new();
    app.orchestrator()
        .register(adapter.clone())
        .expect("register test adapter");
    (app, adapter)
}

async fn next_accepted(events: &mut broadcast::Receiver<AppEvent>) -> ConnectionId {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Ok(AppEvent {
                    kind: AppEventKind::CallAccepted { connection_id, .. },
                    ..
                }) => return connection_id,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("app event stream closed"),
            }
        }
    })
    .await
    .expect("the caller was not accepted")
}

async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn sip_endpoint(name: &str) -> (Arc<UnifiedCoordinator>, SocketAddr) {
    let addr =
        resolve_udp_bind_addr("127.0.0.1:0".parse().expect("loopback")).expect("allocate SIP port");
    let endpoint = UnifiedCoordinator::new(LowSipConfig::on(name, addr.ip(), addr.port()))
        .await
        .expect("start SIP endpoint");
    (endpoint, addr)
}

async fn invite(
    caller: &Arc<UnifiedCoordinator>,
    caller_addr: SocketAddr,
    gateway: SocketAddr,
) -> rvoip_sip::SessionId {
    caller
        .invite(
            Some(format!("sip:caller@{caller_addr}")),
            format!("sip:agent@{gateway}"),
        )
        .send()
        .await
        .expect("send INVITE")
}

async fn answered(caller: &Arc<UnifiedCoordinator>, call: &rvoip_sip::SessionId) {
    caller
        .session(call)
        .wait_for_answered(Some(Duration::from_secs(10)))
        .await
        .expect("call answered");
}

/// Generated, so that no credential is written in the source.
fn registrar_password() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Alice, registered with the gateway. She answers every call, or declines.
async fn user(
    gateway: SocketAddr,
    password: &str,
    answers: bool,
) -> (Arc<UnifiedCoordinator>, tokio::task::JoinHandle<()>) {
    let (alice, _) = sip_endpoint("alice").await;
    let registration = alice
        .register(format!("sip:{gateway}"), "alice", password)
        .with_from_uri("sip:alice@test.local")
        .with_expires(300)
        .send()
        .await
        .expect("send REGISTER");
    tokio::time::timeout(Duration::from_secs(10), async {
        while !alice.is_registered(&registration).await.unwrap_or(false) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("alice registers");
    let answering = Arc::clone(&alice);
    let answer = tokio::spawn(async move {
        while let Some(call) = answering.get_incoming_call().await {
            let _ = if answers {
                answering.accept_call(&call.session_id).await
            } else {
                answering
                    .reject(&call.session_id)
                    .with_status(603)
                    .send()
                    .await
            };
        }
    });
    (alice, answer)
}

fn sip_callers() -> SipConfig {
    SipConfig::bind("127.0.0.1:0")
        .domain("test.local")
        .allow(Role::Caller, [Capability::Voice])
}

// ---------------------------------------------------------------------------
// Regressions: both fail on 0.5.11.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_second_caller_is_accepted_after_the_first_hangs_up() {
    let app = builder()
        .sip(sip_callers())
        .build()
        .await
        .expect("build SIP app");
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (caller, caller_addr) = sip_endpoint("caller").await;

    let first = invite(&caller, caller_addr, gateway).await;
    let first_connection = next_accepted(&mut events).await;
    answered(&caller, &first).await;
    caller.bye(&first).send().await.expect("first caller BYE");
    let core = app.orchestrator();
    eventually("the first caller's connection ends", || {
        core.connection_transport(&first_connection).is_err()
    })
    .await;

    let second = invite(&caller, caller_addr, gateway).await;
    let second_connection = next_accepted(&mut events).await;
    assert_ne!(second_connection, first_connection);
    answered(&caller, &second).await;

    let _ = caller.bye(&second).send().await;
    let _ = caller.shutdown_gracefully(None).await;
}

#[tokio::test]
async fn messages_beyond_the_first_history_page_reach_the_handler() {
    const MESSAGES: usize = 120;
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let handler_seen = Arc::clone(&seen);
    let (app, adapter) = start(builder().on_message(move |_, message| {
        handler_seen.lock().unwrap().push(message.text);
        async { Ok(()) }
    }))
    .await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    next_accepted(&mut events).await;

    for n in 0..MESSAGES {
        adapter.message(&caller, &format!("message {n}")).await;
    }
    eventually("every message reaches the handler", || {
        seen.lock().unwrap().len() == MESSAGES
    })
    .await;
    let expected: Vec<String> = (0..MESSAGES).map(|n| format!("message {n}")).collect();
    assert_eq!(*seen.lock().unwrap(), expected);
}

// --- everything below uses the 0.6 API ---

/// Every slot, registry row and core row that calls took has been returned.
async fn assert_nothing_held(app: &RvoipApp, limit: usize) {
    let core = app.orchestrator();
    eventually("calls leave the app", || app.call_count() == 0).await;
    eventually("core releases the calls", || {
        core.live_conversation_ids().is_empty() && core.connection_id_budget_usage().0 == 0
    })
    .await;
    eventually("every slot is free", || {
        app.state.call_slots.available_permits() == limit
    })
    .await;
    assert!(app.calls().is_empty());
}

fn the_call(app: &RvoipApp, connection: &ConnectionId) -> Call {
    app.calls()
        .into_iter()
        .find(|call| call.connection_id() == connection)
        .expect("the caller has a live call")
}

async fn stored_messages(app: &RvoipApp, conversation: &ConversationId) -> usize {
    app.orchestrator()
        .list_messages(
            conversation.clone(),
            MessageFilter {
                page_size: Some(1_000),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("list messages")
        .messages
        .len()
}

/// Wait until core has taken in this many messages. Core ignores what an
/// adapter still had queued for a connection that has already ended, so a test
/// about messages before a hangup has to see them arrive first.
async fn messages_arrive(app: &RvoipApp, call: &Call, count: usize) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while stored_messages(app, call.conversation_id()).await < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("core stores the messages");
}

#[tokio::test]
async fn each_caller_gets_its_own_call_and_only_its_own_replies() {
    let (app, adapter) = start(builder().on_message(|call, message| async move {
        call.send_text(format!("echo {}", message.text)).await
    }))
    .await;
    let mut events = app.subscribe_events();
    let first = adapter.call().await;
    next_accepted(&mut events).await;
    let second = adapter.call().await;
    next_accepted(&mut events).await;

    let (a, b) = (the_call(&app, &first), the_call(&app, &second));
    assert_ne!(a.id(), b.id());
    assert_ne!(a.conversation_id(), b.conversation_id());
    assert_ne!(a.session_id(), b.session_id());
    assert_eq!(app.call_count(), 2);
    assert_eq!(a.state(), CallState::Active);
    assert_eq!(a.caller().transport(), Transport::Sip);
    assert_eq!(
        app.call(a.id()).expect("lookup by id").connection_id(),
        &first
    );

    adapter.message(&first, "from first").await;
    adapter.message(&second, "from second").await;
    eventually("both replies arrive", || {
        adapter.sent.lock().unwrap().len() == 2
    })
    .await;
    assert_eq!(adapter.sent_to(&first), ["echo from first"]);
    assert_eq!(adapter.sent_to(&second), ["echo from second"]);

    adapter.hang_up(&first).await;
    assert!(matches!(a.ended().await, CallEndReason::CallerLeft(_)));
    adapter.message(&second, "still here").await;
    eventually("the other call goes on", || {
        adapter.sent_to(&second).len() == 2
    })
    .await;
    assert_eq!(b.state(), CallState::Active);
}

#[tokio::test]
async fn a_thousand_calls_leave_nothing_behind() {
    let (app, adapter) = start(
        builder()
            .max_calls(4)
            .on_message(|call, _| async move { call.send_text("hello").await }),
    )
    .await;
    let mut events = app.subscribe_events();
    let mut last = None;
    for _ in 0..1_000 {
        let caller = adapter.call().await;
        assert_eq!(next_accepted(&mut events).await, caller);
        let call = the_call(&app, &caller);
        adapter.message(&caller, "hi").await;
        adapter.hang_up(&caller).await;
        call.ended().await;
        last = Some(call);
        // Four slots: the loop also proves that they come back.
        eventually("a slot is free", || app.call_count() < 4).await;
    }
    assert_nothing_held(&app, 4).await;
    let last = last.expect("a call");
    assert!(app.orchestrator().session(last.session_id()).is_none());
    assert_eq!(stored_messages(&app, last.conversation_id()).await, 0);
    assert!(adapter.rejected.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_call_limit_refuses_callers_until_a_slot_is_free() {
    let (app, adapter) = start(builder().max_calls(1)).await;
    let mut events = app.subscribe_events();
    let first = adapter.call().await;
    next_accepted(&mut events).await;

    let refused = adapter.call().await;
    eventually("the second caller is refused", || {
        !adapter.is_live(&refused)
    })
    .await;
    assert!(matches!(
        adapter.rejected.lock().unwrap().as_slice(),
        [(id, RejectReason::ServiceUnavailable { .. })] if *id == refused
    ));
    assert_eq!(app.call_count(), 1);

    the_call(&app, &first)
        .end(EndReason::Normal)
        .await
        .expect("end the first call");
    let third = adapter.call().await;
    assert_eq!(next_accepted(&mut events).await, third);
    adapter.hang_up(&third).await;
    assert_nothing_held(&app, 1).await;
}

#[tokio::test]
async fn zero_calls_is_not_a_limit() {
    assert!(matches!(
        builder().max_calls(0).build().await,
        Err(AppError::Policy(_))
    ));
}

#[tokio::test]
async fn a_caller_that_cannot_be_accepted_is_rejected_and_released() {
    let (app, adapter) = start(builder().max_calls(1)).await;
    adapter.refuse_accept.store(true, Ordering::SeqCst);
    let caller = adapter.call().await;
    eventually("the caller is turned away", || !adapter.is_live(&caller)).await;
    assert_nothing_held(&app, 1).await;

    adapter.refuse_accept.store(false, Ordering::SeqCst);
    let mut events = app.subscribe_events();
    let next = adapter.call().await;
    loop {
        if next_accepted(&mut events).await == next {
            break;
        }
    }
}

#[tokio::test]
async fn a_caller_on_a_forbidden_transport_is_rejected() {
    let (app, adapter) = start(
        RvoipApp::builder()
            .callers(CallerPolicy::webrtc_only())
            .users(UserPolicy::named(["agent"])),
    )
    .await;
    let caller = adapter.call().await;
    eventually("the caller is rejected", || !adapter.is_live(&caller)).await;
    assert!(matches!(
        adapter.rejected.lock().unwrap().as_slice(),
        [(_, RejectReason::Forbidden)]
    ));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

#[tokio::test]
async fn a_caller_that_cancels_first_leaves_nothing_behind() {
    let (app, adapter) = start(builder().max_calls(8)).await;
    for _ in 0..50 {
        let caller = adapter.call().await;
        adapter.hang_up(&caller).await;
    }
    eventually("core forgets the callers", || {
        app.orchestrator().connection_id_budget_usage().0 == 0
    })
    .await;
    assert_nothing_held(&app, 8).await;
}

#[tokio::test]
async fn ending_a_call_hangs_up_and_is_final() {
    let (app, adapter) = start(builder()).await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &caller);
    call.send_text("welcome").await.expect("send while live");

    call.end(EndReason::Normal).await.expect("end");
    assert!(!adapter.is_live(&caller));
    assert_eq!(call.state(), CallState::Ended);
    assert!(matches!(call.ended().await, CallEndReason::EndedByApp(_)));
    assert!(app.call(call.id()).is_none());
    call.end(EndReason::Normal)
        .await
        .expect("ending twice is fine");
    assert!(matches!(
        call.send_text("too late").await,
        Err(AppError::CallEnded)
    ));
    assert!(matches!(
        call.connect_user("agent").await,
        Err(AppError::CallEnded)
    ));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    assert_eq!(stored_messages(&app, call.conversation_id()).await, 0);
}

/// Ending a core Session hangs up its calls, and the app reports SessionEnded.
#[tokio::test]
async fn ending_the_session_directly_ends_the_call() {
    let (app, adapter) = start(builder()).await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &caller);
    app.orchestrator()
        .end_session(call.session_id().clone(), EndReason::Normal)
        .await
        .expect("end session");
    assert!(matches!(call.ended().await, CallEndReason::SessionEnded));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    assert!(!adapter.is_live(&caller));
}

#[tokio::test]
async fn a_panicking_call_task_still_hangs_up_and_releases() {
    let (app, adapter) = start(builder().max_calls(1)).await;
    let mut events = app.subscribe_events();
    app.state.panic_after_accept.store(true, Ordering::SeqCst);
    let caller = adapter.call().await;
    assert_eq!(next_accepted(&mut events).await, caller);
    eventually("the caller is hung up", || !adapter.is_live(&caller)).await;
    assert_nothing_held(&app, 1).await;

    app.state.panic_after_accept.store(false, Ordering::SeqCst);
    let next = adapter.call().await;
    assert_eq!(next_accepted(&mut events).await, next);
}

#[tokio::test]
async fn draining_refuses_new_callers_and_keeps_current_ones() {
    let (app, adapter) = start(builder()).await;
    let mut events = app.subscribe_events();
    let current = adapter.call().await;
    next_accepted(&mut events).await;

    app.state.draining.store(true, Ordering::Release);
    let late = adapter.call().await;
    eventually("the late caller is refused", || !adapter.is_live(&late)).await;
    assert!(matches!(
        adapter.rejected.lock().unwrap().as_slice(),
        [(_, RejectReason::ServiceUnavailable { .. })]
    ));
    assert_eq!(the_call(&app, &current).state(), CallState::Active);
}

#[tokio::test]
async fn shutdown_ends_every_call() {
    let (app, adapter) = start(builder()).await;
    let mut events = app.subscribe_events();
    let mut callers = Vec::new();
    for _ in 0..10 {
        callers.push(adapter.call().await);
        next_accepted(&mut events).await;
    }
    let outcome = app.drain_for_shutdown(Duration::from_secs(10)).await;
    assert_eq!(outcome.sessions_ended, 10);
    assert_eq!(outcome.calls_remaining, 0);
    assert_eq!(app.call_count(), 0);
    assert!(callers.iter().all(|caller| !adapter.is_live(caller)));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

/// The app's event stream drops events when it falls behind. A hangup or a
/// message in the gap must not leak a call or go unread.
#[tokio::test]
async fn lost_events_do_not_leak_a_call_or_lose_a_message() {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let handler_seen = Arc::clone(&seen);
    let (app, adapter) = start(builder().on_message(move |_, message| {
        handler_seen.lock().unwrap().push(message.text);
        async { Ok(()) }
    }))
    .await;
    let mut events = app.subscribe_events();
    let leaver = adapter.call().await;
    next_accepted(&mut events).await;
    let stayer = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &leaver);
    adapter.message(&stayer, "one").await;
    eventually("the first message is handled", || {
        seen.lock().unwrap().len() == 1
    })
    .await;

    // Hold the event loop, then overflow its queue.
    let held = app.state.hold_events.lock().await;
    adapter.hang_up(&leaver).await;
    adapter.message(&stayer, "two").await;
    let core = app.orchestrator();
    let stayer_conversation = the_call(&app, &stayer).conversation_id().clone();
    eventually("core forgets the caller", || {
        core.connection_transport(&leaver).is_err()
    })
    .await;
    while stored_messages(&app, &stayer_conversation).await < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for _ in 0..5_000 {
        core.record_usage(
            TenantId::new(),
            rvoip_core::events::UsageKind::SessionSeconds,
            1,
        );
    }
    assert_eq!(*seen.lock().unwrap(), ["one"]);
    drop(held);

    assert!(matches!(call.ended().await, CallEndReason::CallerLeft(_)));
    eventually("the missed message is handled", || {
        *seen.lock().unwrap() == ["one", "two"]
    })
    .await;
    eventually("only the other call is left", || app.call_count() == 1).await;
    // Calls lost nothing, so the app still takes new ones. The gap is reported
    // for whoever reads the app's own events.
    let health = app.ingress_health();
    assert!(health.admits_new_work);
    assert!(health.observational_loss);
}

// --- core's admission gate and operational events ---

/// More callers at once than core's event broadcast holds (1,024) and than
/// the gate admits. Each one is answered or refused; none is left ringing.
#[tokio::test]
async fn a_burst_larger_than_the_broadcast_is_answered_or_refused() {
    const CALLERS: usize = 1_400;
    let (app, adapter) = start(builder()).await;
    let mut callers = Vec::with_capacity(CALLERS);
    for _ in 0..CALLERS {
        callers.push(adapter.call().await);
    }
    let decided =
        || adapter.accepted.lock().unwrap().len() + adapter.rejected.lock().unwrap().len();
    eventually("every caller is answered or refused", || {
        decided() == CALLERS
    })
    .await;

    let accepted: HashSet<ConnectionId> =
        adapter.accepted.lock().unwrap().iter().cloned().collect();
    let refused: HashSet<ConnectionId> = adapter
        .rejected
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    assert_eq!(accepted.len() + refused.len(), CALLERS, "one decision each");
    assert!(callers
        .iter()
        .all(|caller| accepted.contains(caller) != refused.contains(caller)));
    assert!(accepted.len() <= DEFAULT_MAX_CALLS);
    assert!(refused.len() >= CALLERS - DEFAULT_MAX_CALLS);
    assert!(refused.iter().all(|caller| !adapter.is_live(caller)));
    eventually("every answered caller has a call", || {
        app.call_count() == accepted.len()
    })
    .await;

    for caller in &accepted {
        adapter.hang_up(caller).await;
    }
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    assert_eq!(
        app.orchestrator().operational_event_stream_health(),
        OperationalEventStreamHealth::Healthy
    );
}

/// The gate needs nothing from the caller: an ordinary SIP call with plain
/// RTP, the way carriers send them, still connects.
#[tokio::test]
async fn a_plain_rtp_sip_call_still_connects() {
    let app = builder()
        .sip(sip_callers())
        .build()
        .await
        .expect("build SIP app");
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let addr =
        resolve_udp_bind_addr("127.0.0.1:0".parse().expect("loopback")).expect("allocate SIP port");
    let mut config = LowSipConfig::on("carrier", addr.ip(), addr.port());
    config.offer_srtp = false;
    let carrier = UnifiedCoordinator::new(config)
        .await
        .expect("start SIP endpoint");

    let leg = invite(&carrier, addr, gateway).await;
    let connection = next_accepted(&mut events).await;
    answered(&carrier, &leg).await;
    let call = the_call(&app, &connection);
    assert_eq!(call.state(), CallState::Active);
    assert_eq!(call.caller().transport(), Transport::Sip);

    carrier.bye(&leg).send().await.expect("BYE");
    assert!(matches!(call.ended().await, CallEndReason::CallerLeft(_)));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    let _ = carrier.shutdown_gracefully(None).await;
}

/// A thousand calls whose handlers never finish and never read. Hangups still
/// reach every call at once: core's operational events never wait for a
/// handler.
#[tokio::test]
async fn stuck_handlers_never_hold_up_hangups() {
    const CALLS: usize = 1_000;
    let (app, adapter) = start(
        builder()
            .hangup_grace(Duration::from_millis(200))
            .on_call(|_| async { std::future::pending::<AppResult<()>>().await }),
    )
    .await;
    let mut callers = Vec::with_capacity(CALLS);
    for _ in 0..CALLS {
        callers.push(adapter.call().await);
    }
    eventually("every call is up", || app.call_count() == CALLS).await;
    let calls: Vec<Call> = app.calls();
    for caller in &callers {
        for n in 0..3 {
            adapter.message(caller, &format!("unread {n}")).await;
        }
    }

    let started = tokio::time::Instant::now();
    for caller in &callers {
        adapter.hang_up(caller).await;
    }
    tokio::time::timeout(Duration::from_secs(20), async {
        for call in &calls {
            assert!(matches!(call.ended().await, CallEndReason::CallerLeft(_)));
        }
    })
    .await
    .expect("every call learns of its hangup");
    let signalled = started.elapsed();
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    let seen = &app.state.operational_seen;
    eprintln!(
        "stuck handlers: {CALLS} hangups signalled in {signalled:?}, {} operational events, \
         peak delay {} us",
        seen.events.load(Ordering::Relaxed),
        seen.peak_delay_us.load(Ordering::Relaxed),
    );
    assert_eq!(
        app.orchestrator().operational_event_stream_health(),
        OperationalEventStreamHealth::Healthy
    );
}

// --- users ---

/// An app whose SIP callers can be connected to alice, a registered SIP
/// user. Bob is a user too, but has no phone.
fn alice_builder(password: &str) -> RvoipAppBuilder {
    RvoipApp::builder()
        .callers(CallerPolicy::sip_only())
        .sip(
            sip_callers()
                .allow(Role::User, [Capability::Voice])
                .registrar_users([("alice", password)]),
        )
        .users(UserPolicy::named(["alice", "bob"]))
        .router(AssignmentPolicy::fixed("alice"))
}

/// Alice, registered, answering every call and reporting each one.
async fn answering_alice(
    gateway: SocketAddr,
    password: &str,
) -> (
    Arc<UnifiedCoordinator>,
    tokio::task::JoinHandle<()>,
    mpsc::UnboundedReceiver<rvoip_sip::SessionId>,
) {
    let (alice, answer) = user(gateway, password, false).await;
    // Replace the helper's answering loop with one that reports the calls.
    answer.abort();
    let _ = answer.await;
    let (answered_tx, answered_rx) = mpsc::unbounded_channel();
    let answering = Arc::clone(&alice);
    let answer = tokio::spawn(async move {
        while let Some(call) = answering.get_incoming_call().await {
            if answering.accept_call(&call.session_id).await.is_ok() {
                let _ = answered_tx.send(call.session_id);
            }
        }
    });
    (alice, answer, answered_rx)
}

/// A SIP caller, accepted and answered, and their call.
async fn sip_caller(
    app: &RvoipApp,
    events: &mut broadcast::Receiver<AppEvent>,
) -> (Arc<UnifiedCoordinator>, rvoip_sip::SessionId, Call) {
    let gateway = app.addresses().sip.expect("SIP listener");
    let (caller, caller_addr) = sip_endpoint("caller").await;
    let leg = invite(&caller, caller_addr, gateway).await;
    let connection = next_accepted(events).await;
    answered(&caller, &leg).await;
    let call = the_call(app, &connection);
    (caller, leg, call)
}

/// Wait for alice's phone to ring, and watch it.
async fn alice_rings(alice: &Arc<UnifiedCoordinator>) -> rvoip_sip::EventReceiver {
    let ringing = tokio::time::timeout(Duration::from_secs(10), alice.get_incoming_call())
        .await
        .expect("alice's phone rings")
        .expect("incoming call");
    alice
        .session(&ringing.session_id)
        .events()
        .await
        .expect("watch alice's phone")
}

async fn ringing_stops(phone: &mut rvoip_sip::EventReceiver) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match phone.next().await.expect("alice's phone events") {
                rvoip_sip::Event::CallCancelled { .. } => break,
                rvoip_sip::Event::CallAnswered { .. } => panic!("nobody answered"),
                _ => {}
            }
        }
    })
    .await
    .expect("alice's phone gets a CANCEL");
}

#[tokio::test]
async fn an_user_who_never_answers_stops_ringing() {
    let password = registrar_password();
    let app = alice_builder(&password)
        .user_ring_timeout(Duration::from_secs(1))
        .build()
        .await
        .expect("build SIP app");
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (alice, answer) = user(gateway, &password, true).await;
    // She is at her phone, and lets it ring.
    answer.abort();
    let _ = answer.await;
    let (caller, leg, call) = sip_caller(&app, &mut events).await;

    let connecting = tokio::spawn({
        let call = call.clone();
        async move { call.connect_user("alice").await }
    });
    let mut phone = alice_rings(&alice).await;
    let outcome = connecting.await.expect("connect task");
    assert!(
        matches!(&outcome, Err(AppError::EmployeeUnavailable { employee, reason })
            if employee == "alice" && reason.contains("no answer")),
        "{outcome:?}"
    );
    ringing_stops(&mut phone).await;
    assert_eq!(call.state(), CallState::Active);
    eventually("the leg is forgotten", || app.state.legs.is_empty()).await;

    caller.bye(&leg).send().await.expect("caller BYE");
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    let _ = caller.shutdown_gracefully(None).await;
    let _ = alice.shutdown_gracefully(None).await;
}

#[tokio::test]
async fn giving_up_on_connect_user_stops_the_ringing() {
    let password = registrar_password();
    let app = alice_builder(&password)
        .build()
        .await
        .expect("build SIP app");
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (alice, answer) = user(gateway, &password, true).await;
    answer.abort();
    let _ = answer.await;
    let (caller, leg, call) = sip_caller(&app, &mut events).await;

    let connecting = tokio::spawn({
        let call = call.clone();
        async move { call.connect_user("alice").await }
    });
    let mut phone = alice_rings(&alice).await;
    connecting.abort();
    let _ = connecting.await;
    ringing_stops(&mut phone).await;
    eventually("the hang-up is done", || {
        app.state.leg_cleanups.running() == 0 && app.state.legs.is_empty()
    })
    .await;
    assert_eq!(call.state(), CallState::Active);
    let drained = app.drain(Duration::from_secs(10)).await;
    assert!(drained.completed);

    caller.bye(&leg).send().await.expect("caller BYE");
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    let _ = caller.shutdown_gracefully(None).await;
    let _ = alice.shutdown_gracefully(None).await;
}

/// The caller stays when the user leaves, and the handler decides. The
/// answer is read from core's lossless stream, so a stalled broadcast does
/// not delay it.
#[tokio::test]
async fn the_caller_stays_when_the_user_hangs_up() {
    let password = registrar_password();
    let app = alice_builder(&password)
        .build()
        .await
        .expect("build SIP app");
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (alice, answer, mut alice_calls) = answering_alice(gateway, &password).await;
    let (caller, leg, call) = sip_caller(&app, &mut events).await;

    let held = app.state.hold_events.lock().await;
    let first = tokio::time::timeout(Duration::from_secs(15), call.connect_user("alice"))
        .await
        .expect("connecting does not wait for the broadcast")
        .expect("reach alice");
    drop(held);
    assert_eq!(first.user(), "alice");
    assert!(matches!(
        call.connect_user("bob").await,
        Err(AppError::Policy(_))
    ));
    assert!(matches!(
        call.connect_user("carol").await,
        Err(AppError::Policy(_))
    ));

    let alice_leg = alice_calls.recv().await.expect("alice answered");
    alice.bye(&alice_leg).send().await.expect("alice BYE");
    assert!(matches!(first.ended().await, LegEndReason::EmployeeLeft(_)));
    assert_eq!(call.state(), CallState::Active);
    assert!(app
        .orchestrator()
        .connection_transport(call.connection_id())
        .is_ok());

    let second = call.connect_user("alice").await.expect("reach alice again");
    assert_ne!(second.user_connection(), first.user_connection());
    second.hang_up().await.expect("hang up alice");
    assert!(matches!(second.ended().await, LegEndReason::HungUp));
    assert_eq!(call.state(), CallState::Active);

    caller.bye(&leg).send().await.expect("caller BYE");
    assert!(matches!(call.ended().await, CallEndReason::CallerLeft(_)));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    assert!(app.state.legs.is_empty());

    // Each connected leg reported its end once, after it was established.
    let mut established = 0;
    let mut left = Vec::new();
    while let Ok(event) = events.try_recv() {
        if event.call_id != *call.id() {
            continue;
        }
        match event.kind {
            AppEventKind::CallEstablished { .. } => established += 1,
            AppEventKind::EmployeeLeft { employee, reason } => {
                assert_eq!(employee, "alice");
                assert_eq!(left.len() + 1, established, "established first");
                left.push(reason);
            }
            _ => {}
        }
    }
    assert!(matches!(
        left.as_slice(),
        [LegEndReason::EmployeeLeft(_), LegEndReason::HungUp]
    ));
    answer.abort();
    let _ = caller.shutdown_gracefully(None).await;
    let _ = alice.shutdown_gracefully(None).await;
}

#[tokio::test]
async fn ending_the_session_ends_the_user_leg_with_the_call() {
    let password = registrar_password();
    let app = alice_builder(&password)
        .build()
        .await
        .expect("build SIP app");
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (alice, answer, _alice_calls) = answering_alice(gateway, &password).await;
    let (caller, _leg, call) = sip_caller(&app, &mut events).await;

    let leg = call.connect_user("alice").await.expect("reach alice");
    app.orchestrator()
        .end_session(call.session_id().clone(), EndReason::Normal)
        .await
        .expect("end session");
    assert!(matches!(call.ended().await, CallEndReason::SessionEnded));
    assert!(matches!(leg.ended().await, LegEndReason::CallEnded));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    assert!(app.state.legs.is_empty());
    answer.abort();
    let _ = caller.shutdown_gracefully(None).await;
    let _ = alice.shutdown_gracefully(None).await;
}

/// Store `text` as if the caller had written it, and wake the call's reader.
async fn caller_writes(app: &RvoipApp, call: &Call, text: &str) {
    let message = Message {
        id: rvoip_core::ids::MessageId::new(),
        conversation_id: call.conversation_id().clone(),
        origin: rvoip_core::message::MessageOrigin::Connection(call.connection_id().clone()),
        from_participant: ParticipantId::new(),
        to: rvoip_core::message::MessageRecipients::Participants(vec![]),
        direction: Direction::Inbound,
        content_type: rvoip_core::message::ContentType::Text,
        body: bytes::Bytes::from(text.to_string()),
        attachments: vec![],
        in_reply_to: None,
        timestamp: chrono::Utc::now(),
    };
    app.orchestrator()
        .send_message_to_conversation(call.conversation_id().clone(), message)
        .await
        .expect("store the caller's message");
    call.signal_message();
}

/// With the built-in handler, a voice caller has nobody left once the
/// user hangs up, so the call ends.
#[tokio::test]
async fn the_built_in_handler_ends_a_voice_call_when_the_user_leaves() {
    let password = registrar_password();
    let app = alice_builder(&password)
        .build()
        .await
        .expect("build SIP app");
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (alice, answer, mut alice_calls) = answering_alice(gateway, &password).await;
    let (caller, _leg, call) = sip_caller(&app, &mut events).await;

    caller_writes(&app, &call, "CALL_ASSIGNED_EMPLOYEE").await;
    assert!(matches!(
        escalation_outcome(&mut events).await,
        AppEventKind::CallEstablished { .. }
    ));
    let alice_leg = alice_calls.recv().await.expect("alice answered");
    alice.bye(&alice_leg).send().await.expect("alice BYE");
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(10), call.ended())
            .await
            .expect("the call ends"),
        CallEndReason::EndedByApp(_)
    ));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    answer.abort();
    let _ = caller.shutdown_gracefully(None).await;
    let _ = alice.shutdown_gracefully(None).await;
}

/// Bob works from a browser. While he is on one call he is busy for the next,
/// and once he disconnects he can no longer be reached there. Bridging two
/// browsers decodes their Opus, so this needs the `opus` feature.
#[cfg(feature = "opus")]
#[tokio::test]
async fn an_user_on_a_connection_is_on_one_call_at_a_time() {
    let password = registrar_password();
    let app = RvoipApp::builder()
        .callers(CallerPolicy::webrtc_only())
        .webrtc(
            WebRtcConfig::ws("127.0.0.1:0")
                .allow(Role::Caller, [Capability::Text, Capability::Voice]),
        )
        .sip(
            SipConfig::bind("127.0.0.1:0")
                .domain("test.local")
                .allow(Role::User, [Capability::Voice])
                .registrar_users([("alice", password.as_str())]),
        )
        .users(UserPolicy::named(["alice", "bob"]))
        .router(AssignmentPolicy::fixed("alice"))
        .voice_routing(VoiceRoutingPolicy::prefer([Transport::WebRtc]))
        .build()
        .await
        .expect("build chat app");
    let first = ChatCaller::connect(&app).await;
    let second = ChatCaller::connect(&app).await;
    let bob = ChatCaller::connect(&app).await;
    app.register_user_connection("bob", Transport::WebRtc, bob.connection.clone())
        .await
        .expect("bob is at his desk");
    let first_call = the_call(&app, &first.connection);
    let second_call = the_call(&app, &second.connection);

    let leg = first_call.connect_user("bob").await.expect("bridge bob");
    assert_eq!(leg.user_connection(), &bob.connection);
    assert!(matches!(
        second_call.connect_user("bob").await,
        Err(AppError::EmployeeBusy(name)) if name == "bob"
    ));

    first_call
        .end(EndReason::Normal)
        .await
        .expect("end the first call");
    assert!(matches!(leg.ended().await, LegEndReason::CallEnded));
    // Bob was only unbridged.
    assert!(app
        .orchestrator()
        .connection_transport(&bob.connection)
        .is_ok());
    let again = second_call
        .connect_user("bob")
        .await
        .expect("bob is free again");

    let _ = bob.peer.close().await;
    assert!(matches!(again.ended().await, LegEndReason::EmployeeLeft(_)));
    assert_eq!(second_call.state(), CallState::Active);
    // Bob's connection leaves the directory. (His SIP address stays, which
    // this app's routing policy does not use.)
    let policy = &app.state.voice_routing;
    eventually_async(|| async { app.state.directory.resolve("bob", policy).await.is_none() }).await;
    assert!(matches!(
        second_call.connect_user("bob").await,
        Err(AppError::NoVoiceContact(_))
    ));

    second_call
        .end(EndReason::Normal)
        .await
        .expect("end the second call");
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    assert!(app.state.legs.is_empty());
    let _ = first.peer.close().await;
    let _ = second.peer.close().await;
}

// --- tenants ---

#[tokio::test]
async fn a_blank_tenant_is_refused() {
    assert!(matches!(
        builder().tenant("  ").build().await,
        Err(AppError::Policy(_))
    ));
}

/// Calls belong to the app's tenant. A tenant without quotas is limited only
/// by the call limit.
#[tokio::test]
async fn a_tenant_without_quotas_is_unlimited() {
    const CALLS: usize = 300;
    let (app, adapter) = start(builder().tenant("acme")).await;
    let mut callers = Vec::with_capacity(CALLS);
    for _ in 0..CALLS {
        callers.push(adapter.call().await);
    }
    eventually("every caller is accepted", || app.call_count() == CALLS).await;
    assert!(adapter.rejected.lock().unwrap().is_empty());
    let acme = TenantId::from_string("acme");
    for call in app.calls() {
        let conversation = app
            .orchestrator()
            .conversation(call.conversation_id())
            .expect("the call's conversation");
        assert_eq!(conversation.read().unwrap().tenant_id, acme);
    }
    for caller in &callers {
        adapter.hang_up(caller).await;
    }
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

#[tokio::test]
async fn a_caller_over_the_tenant_quota_is_refused_with_503() {
    let (app, adapter) = start(builder().tenant("acme")).await;
    app.orchestrator()
        .set_tenant_quotas(
            TenantId::from_string("acme"),
            rvoip_core::config::TenantQuotas::default().with_max_concurrent_sessions(1),
        )
        .expect("set quotas");
    let mut events = app.subscribe_events();
    let first = adapter.call().await;
    assert_eq!(next_accepted(&mut events).await, first);

    let refused = adapter.call().await;
    eventually("the second caller is refused", || {
        !adapter.is_live(&refused)
    })
    .await;
    assert!(matches!(
        adapter.rejected.lock().unwrap().as_slice(),
        [(id, RejectReason::ServiceUnavailable { .. })] if *id == refused
    ));
    assert_eq!(app.call_count(), 1);

    adapter.hang_up(&first).await;
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    let third = adapter.call().await;
    assert_eq!(next_accepted(&mut events).await, third);
    adapter.hang_up(&third).await;
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

// --- the application's handler ---

/// Longer than any test runs: whoever waits this long fails.
const NEVER: Duration = Duration::from_secs(600);

#[tokio::test]
async fn a_call_ends_when_its_handler_returns() {
    let (app, adapter) = start(builder().hangup_grace(NEVER).on_call(|call| async move {
        assert_eq!(call.state(), CallState::Active);
        while let Some(message) = call.next_message().await {
            if message.text == "bye" {
                break;
            }
            call.send_text(format!("echo {}", message.text)).await?;
        }
        Ok(())
    }))
    .await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    next_accepted(&mut events).await;
    let other = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &caller);

    adapter.message(&caller, "hello").await;
    adapter.message(&caller, "bye").await;
    assert!(matches!(
        call.ended().await,
        CallEndReason::EndedByApp(EndReason::Normal)
    ));
    eventually("the call leaves", || app.call_count() == 1).await;
    assert!(!adapter.is_live(&caller));
    assert!(adapter.is_live(&other));
    assert_eq!(adapter.sent_to(&caller), ["echo hello"]);

    adapter.message(&other, "bye").await;
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

#[tokio::test]
async fn a_handler_that_fails_or_panics_ends_only_its_own_call() {
    let (app, adapter) = start(builder().on_call(|call| async move {
        while let Some(message) = call.next_message().await {
            match message.text.as_str() {
                "fail" => return Err(AppError::Policy("requested by the test".into())),
                "panic" => panic!("requested by the test"),
                _ => call.send_text("fine").await?,
            }
        }
        Ok(())
    }))
    .await;
    let mut events = app.subscribe_events();
    let bystander = adapter.call().await;
    next_accepted(&mut events).await;

    for trouble in ["fail", "panic"] {
        let caller = adapter.call().await;
        next_accepted(&mut events).await;
        let call = the_call(&app, &caller);
        adapter.message(&caller, trouble).await;
        assert!(matches!(call.ended().await, CallEndReason::HandlerFailed));
        eventually("the call leaves", || app.call_count() == 1).await;
        assert!(!adapter.is_live(&caller));
    }

    adapter.message(&bystander, "still there?").await;
    eventually("the other call goes on", || {
        adapter.sent_to(&bystander) == ["fine"]
    })
    .await;
    adapter.hang_up(&bystander).await;
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

/// A failed message leaves the call up, as before. A panic used to stop the
/// whole app.
#[tokio::test]
async fn a_message_callback_that_panics_ends_only_its_own_call() {
    let (app, adapter) = start(builder().on_message(|call, message| async move {
        match message.text.as_str() {
            "fail" => Err(AppError::Policy("requested by the test".into())),
            "panic" => panic!("requested by the test"),
            _ => call.send_text("fine").await,
        }
    }))
    .await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    next_accepted(&mut events).await;
    let bystander = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &caller);

    adapter.message(&caller, "fail").await;
    adapter.message(&caller, "hello").await;
    eventually("the call survives the error", || {
        adapter.sent_to(&caller) == ["fine"]
    })
    .await;
    adapter.message(&caller, "panic").await;
    assert!(matches!(call.ended().await, CallEndReason::HandlerFailed));

    adapter.message(&bystander, "hello").await;
    eventually("the other call goes on", || {
        adapter.sent_to(&bystander) == ["fine"]
    })
    .await;
    let next = adapter.call().await;
    assert_eq!(next_accepted(&mut events).await, next);
}

#[tokio::test]
async fn a_handler_that_never_finishes_delays_nobody_else() {
    let (app, adapter) = start(
        builder()
            .hangup_grace(Duration::from_millis(100))
            .on_message(|call, message| async move {
                if message.text == "hang" {
                    std::future::pending::<()>().await;
                }
                call.send_text("fine").await
            }),
    )
    .await;
    let mut events = app.subscribe_events();
    let stuck = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &stuck);
    adapter.message(&stuck, "hang").await;
    adapter.message(&stuck, "never read").await;

    for _ in 0..20 {
        let caller = adapter.call().await;
        assert_eq!(next_accepted(&mut events).await, caller);
        adapter.message(&caller, "hello").await;
        eventually("other callers are answered", || {
            adapter.sent_to(&caller) == ["fine"]
        })
        .await;
        adapter.hang_up(&caller).await;
    }
    eventually("other calls come and go", || app.call_count() == 1).await;

    adapter.hang_up(&stuck).await;
    assert!(matches!(call.ended().await, CallEndReason::CallerLeft(_)));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    assert!(adapter.sent_to(&stuck).is_empty());
}

/// More messages than one history page and than any queue, sent before the
/// handler reads the first, and a hangup before it reads the last.
#[tokio::test]
async fn a_slow_handler_gets_every_message_and_then_none() {
    const MESSAGES: usize = 150;
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let seen = Arc::new(StdMutex::new(None));
    let (handler_gate, handler_seen) = (Arc::clone(&gate), Arc::clone(&seen));
    let (app, adapter) = start(builder().hangup_grace(NEVER).on_call(move |call| {
        let (gate, seen) = (Arc::clone(&handler_gate), Arc::clone(&handler_seen));
        async move {
            let _ready = gate.acquire().await.expect("gate");
            let mut texts = Vec::new();
            while let Some(message) = call.next_message().await {
                texts.push(message.text);
            }
            assert!(call.next_message().await.is_none());
            *seen.lock().unwrap() = Some(texts);
            Ok(())
        }
    }))
    .await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &caller);
    let expected: Vec<String> = (0..MESSAGES).map(|n| format!("message {n}")).collect();
    for text in &expected {
        adapter.message(&caller, text).await;
    }
    messages_arrive(&app, &call, MESSAGES).await;
    adapter.hang_up(&caller).await;
    call.ended().await;
    gate.add_permits(1);

    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    assert_eq!(seen.lock().unwrap().as_ref(), Some(&expected));
}

#[tokio::test]
async fn giving_up_on_next_message_loses_nothing() {
    const MESSAGES: usize = 120;
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let handler_seen = Arc::clone(&seen);
    let (app, adapter) = start(builder().on_call(move |call| {
        let seen = Arc::clone(&handler_seen);
        async move {
            loop {
                // Polled once or twice, then dropped.
                tokio::select! {
                    biased;
                    message = call.next_message() => match message {
                        Some(message) => seen.lock().unwrap().push(message.text),
                        None => return Ok(()),
                    },
                    _ = tokio::task::yield_now() => {}
                }
            }
        }
    }))
    .await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &caller);
    let expected: Vec<String> = (0..MESSAGES).map(|n| format!("message {n}")).collect();
    for text in &expected {
        adapter.message(&caller, text).await;
    }
    messages_arrive(&app, &call, MESSAGES).await;
    adapter.hang_up(&caller).await;
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    assert_eq!(*seen.lock().unwrap(), expected);
}

#[tokio::test]
async fn a_handler_may_finish_after_the_hangup_but_not_forever() {
    struct Dropped(Arc<AtomicUsize>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let saved = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let (handler_saved, handler_dropped) = (Arc::clone(&saved), Arc::clone(&dropped));
    let (app, adapter) = start(builder().hangup_grace(Duration::from_millis(500)).on_call(
        move |call| {
            let saved = Arc::clone(&handler_saved);
            let dropped = Dropped(Arc::clone(&handler_dropped));
            async move {
                let _dropped = dropped;
                call.ended().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                saved.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(NEVER).await;
                saved.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        },
    ))
    .await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &caller);
    adapter.hang_up(&caller).await;
    call.ended().await;
    eventually("the handler saves its result", || {
        saved.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(call.state(), CallState::Ending);
    assert_eq!(dropped.load(Ordering::SeqCst), 0);
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    assert_eq!(saved.load(Ordering::SeqCst), 1);
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}

/// `Call::end` waits for the call to leave, and the call waits for its
/// handler, so the handler itself must not wait there.
#[tokio::test]
async fn a_handler_can_end_its_own_call() {
    let after = Arc::new(AtomicUsize::new(0));
    let handler_after = Arc::clone(&after);
    let (app, adapter) = start(builder().hangup_grace(NEVER).on_message(move |call, _| {
        let after = Arc::clone(&handler_after);
        async move {
            call.end(EndReason::Normal).await?;
            after.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }))
    .await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &caller);
    adapter.message(&caller, "goodbye").await;
    assert!(matches!(call.ended().await, CallEndReason::EndedByApp(_)));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    assert!(!adapter.is_live(&caller));
    assert_eq!(after.load(Ordering::SeqCst), 1);
}

/// The caller is not kept on the line while the handler winds down.
#[tokio::test]
async fn ending_a_call_hangs_up_before_its_handler_is_done() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let handler_gate = Arc::clone(&gate);
    let (app, adapter) = start(builder().hangup_grace(NEVER).on_call(move |_| {
        let gate = Arc::clone(&handler_gate);
        async move {
            let _done = gate.acquire().await.expect("gate");
            Ok(())
        }
    }))
    .await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &caller);
    let ending = tokio::spawn({
        let call = call.clone();
        async move { call.end(EndReason::Normal).await }
    });
    eventually("the caller is hung up", || !adapter.is_live(&caller)).await;
    assert_eq!(call.state(), CallState::Ending);
    assert_eq!(app.call_count(), 1);
    assert!(!ending.is_finished());

    gate.add_permits(1);
    ending.await.expect("join").expect("end the call");
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

#[tokio::test]
async fn an_app_has_one_kind_of_handler() {
    let both = builder()
        .on_call(|_| async { Ok(()) })
        .on_message(|_, _| async { Ok(()) })
        .build()
        .await;
    assert!(matches!(both, Err(AppError::Policy(_))));
}

// --- bounded lifecycles with the real adapters ---

#[tokio::test]
async fn sip_calls_are_fully_released_and_the_limit_answers_503() {
    let app = builder()
        .sip(sip_callers())
        .max_calls(2)
        .build()
        .await
        .expect("build SIP app");
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (caller, caller_addr) = sip_endpoint("caller").await;

    for round in 0..5 {
        let mut live = Vec::new();
        for _ in 0..2 {
            let call = invite(&caller, caller_addr, gateway).await;
            next_accepted(&mut events).await;
            answered(&caller, &call).await;
            live.push(call);
        }
        assert_eq!(app.call_count(), 2);
        if round == 0 {
            let mut caller_events = caller.events().await.expect("caller events");
            let refused = invite(&caller, caller_addr, gateway).await;
            let status = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    match caller_events.next().await {
                        Some(rvoip_sip::Event::CallFailed {
                            call_id,
                            status_code,
                            ..
                        }) if call_id == refused => return status_code,
                        Some(_) => {}
                        None => panic!("caller event stream closed"),
                    }
                }
            })
            .await
            .expect("the third caller gets a final response");
            assert_eq!(status, 503);
        }
        for call in live {
            caller.bye(&call).send().await.expect("BYE");
        }
        assert_nothing_held(&app, 2).await;
    }
    let _ = caller.shutdown_gracefully(None).await;
}

/// The outbound half of bounded mode: the user's leg is originated into
/// the call's Session, and is ended with the caller's.
#[tokio::test]
async fn a_sip_user_leg_belongs_to_its_call_and_ends_with_it() {
    let password = registrar_password();
    let app = RvoipApp::builder()
        .callers(CallerPolicy::sip_only())
        .sip(
            sip_callers()
                .allow(Role::User, [Capability::Voice])
                .registrar_users([("alice", password.as_str())]),
        )
        .users(UserPolicy::named(["alice"]))
        .router(AssignmentPolicy::fixed("alice"))
        .build()
        .await
        .expect("build SIP app");
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");

    let (alice, answer) = user(gateway, &password, true).await;

    let (caller, caller_addr) = sip_endpoint("caller").await;
    for _ in 0..2 {
        let leg = invite(&caller, caller_addr, gateway).await;
        let connection = next_accepted(&mut events).await;
        answered(&caller, &leg).await;
        let call = the_call(&app, &connection);
        let bridge = call.connect_user("alice").await.expect("reach alice");
        assert_eq!(bridge.caller_connection(), &connection);
        assert_eq!(bridge.user(), "alice");
        let core = app.orchestrator();
        assert_eq!(
            core.session_of(bridge.user_connection()).as_ref(),
            Some(call.session_id())
        );
        assert_eq!(
            call.connect_user("alice")
                .await
                .expect("ask again")
                .user_connection(),
            bridge.user_connection()
        );

        caller.bye(&leg).send().await.expect("caller BYE");
        assert!(matches!(call.ended().await, CallEndReason::CallerLeft(_)));
        assert!(matches!(bridge.ended().await, LegEndReason::CallEnded));
        assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
        assert!(core.connection_transport(bridge.user_connection()).is_err());
    }

    answer.abort();
    let _ = caller.shutdown_gracefully(None).await;
    let _ = alice.shutdown_gracefully(None).await;
}

#[tokio::test]
async fn webrtc_calls_are_fully_released() {
    use rvoip_webrtc::peer::{PeerRole, RvoipPeerConnection};

    let app = RvoipApp::builder()
        .callers(CallerPolicy::webrtc_only())
        .webrtc(WebRtcConfig::ws("127.0.0.1:0").allow(Role::Caller, [Capability::Voice]))
        .users(UserPolicy::named(["agent"]))
        .build()
        .await
        .expect("build WebRTC app");
    let mut events = app.subscribe_events();
    let adapter = app.webrtc_adapter().expect("WebRTC adapter");

    for _ in 0..3 {
        let mut config = LowWebRtcConfig::loopback();
        config.trickle_ice = false;
        let peer = RvoipPeerConnection::new(&config, PeerRole::Offerer)
            .await
            .expect("create WebRTC caller");
        let offer = peer.create_offer_and_gather().await.expect("create offer");
        let offered = adapter
            .apply_remote_offer(&offer)
            .await
            .expect("apply offer");
        let answer = adapter.local_sdp(&offered).expect("answer");
        peer.set_remote_answer(&answer).await.expect("apply answer");
        assert_eq!(next_accepted(&mut events).await, offered);

        the_call(&app, &offered)
            .end(EndReason::Normal)
            .await
            .expect("end the call");
        assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
        let _ = peer.close().await;
    }
}

/// A caller with a real peer connection, and the one DataChannel it chats on.
struct ChatCaller {
    peer: Arc<rvoip_webrtc::peer::RvoipPeerConnection>,
    chat: rvoip_webrtc::peer::RvoipDataChannel,
    connection: ConnectionId,
}

impl ChatCaller {
    const LABEL: &'static str = "rvoip-messages";

    async fn connect(app: &RvoipApp) -> Self {
        use rvoip_webrtc::data_message::options_for_reliability;
        use rvoip_webrtc::peer::{PeerRole, RvoipPeerConnection};

        let mut config = LowWebRtcConfig::loopback();
        config.trickle_ice = false;
        let peer = RvoipPeerConnection::new(&config, PeerRole::Offerer)
            .await
            .expect("create WebRTC caller");
        let chat = peer
            .create_data_channel_typed(
                Self::LABEL,
                options_for_reliability(&rvoip_core::DataReliability::ReliableOrdered)
                    .expect("chat channel options"),
            )
            .await
            .expect("create chat channel");
        let offer = peer.create_offer_and_gather().await.expect("create offer");
        let adapter = app.webrtc_adapter().expect("WebRTC adapter");
        let connection = adapter
            .apply_remote_offer(&offer)
            .await
            .expect("apply offer");
        let answer = adapter.local_sdp(&connection).expect("answer");
        peer.set_remote_answer(&answer).await.expect("apply answer");
        peer.wait_connected(Duration::from_secs(10))
            .await
            .expect("WebRTC connects");
        RvoipPeerConnection::wait_data_channel_open(chat.inner(), Duration::from_secs(10))
            .await
            .expect("chat channel opens");
        Self {
            peer,
            chat,
            connection,
        }
    }

    async fn say(&self, text: &str) {
        use rvoip_webrtc::data_message::{encode_data_message, EncodedDataMessage};
        let message = rvoip_core::DataMessage::reliable(
            Self::LABEL,
            "text/plain; charset=utf-8",
            text.as_bytes().to_vec(),
        );
        match encode_data_message(&message).expect("encode chat") {
            EncodedDataMessage::Text(frame) => self.chat.send_text(&frame).await,
            EncodedDataMessage::Binary(_) => panic!("text is sent as a string frame"),
        }
        .expect("send chat");
    }

    async fn hear(&self) -> String {
        let frame = rvoip_webrtc::peer::RvoipPeerConnection::recv_data_channel_text(
            self.chat.inner(),
            Duration::from_secs(10),
        )
        .await
        .expect("a reply arrives on the caller's own channel");
        let message = rvoip_webrtc::data_message::decode_data_message(
            Self::LABEL,
            rvoip_webrtc::data_message::DATA_MESSAGE_SUBPROTOCOL,
            rvoip_core::DataReliability::ReliableOrdered,
            frame.as_bytes(),
            true,
        )
        .expect("decode chat");
        String::from_utf8(message.bytes.to_vec()).expect("UTF-8 chat")
    }
}

/// An app that echoes chat, and calls alice over SIP on `CALL_ALICE`.
async fn chat_app(password: &str) -> RvoipApp {
    RvoipApp::builder()
        .callers(CallerPolicy::webrtc_only())
        .webrtc(
            WebRtcConfig::ws("127.0.0.1:0")
                .allow(Role::Caller, [Capability::Text, Capability::Voice])
                .escalation_command("CALL_ALICE"),
        )
        .sip(
            SipConfig::bind("127.0.0.1:0")
                .domain("test.local")
                .allow(Role::User, [Capability::Voice])
                .registrar_users([("alice", password)]),
        )
        .users(UserPolicy::named(["alice"]))
        .router(AssignmentPolicy::fixed("alice"))
        .on_message(|call, message| async move {
            call.send_text(format!("echo {}", message.text)).await
        })
        .build()
        .await
        .expect("build chat app")
}

/// The outcome of the escalation that the app was asked for.
async fn escalation_outcome(events: &mut broadcast::Receiver<AppEvent>) -> AppEventKind {
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut requested = false;
        loop {
            match events.recv().await.map(|event| event.kind) {
                Ok(AppEventKind::EscalationRequested { .. }) => requested = true,
                Ok(
                    kind @ (AppEventKind::CallEstablished { .. } | AppEventKind::CallFailed { .. }),
                ) => {
                    assert!(requested, "an outcome follows its request");
                    break kind;
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("app event stream closed"),
            }
        }
    })
    .await
    .expect("the escalation has an outcome")
}

#[tokio::test]
async fn chat_and_the_escalation_command_work_over_a_real_data_channel() {
    let app = chat_app(&registrar_password()).await;
    let mut events = app.subscribe_events();
    let caller = ChatCaller::connect(&app).await;

    for text in ["hello", "h\u{e9}llo again"] {
        caller.say(text).await;
        assert_eq!(caller.hear().await, format!("echo {text}"));
    }

    // Nobody has registered as alice, so the command is handled and fails.
    caller.say("CALL_ALICE").await;
    assert!(matches!(
        escalation_outcome(&mut events).await,
        AppEventKind::CallFailed { .. }
    ));
    let reply = caller.hear().await;
    assert!(
        reply.starts_with("Voice escalation failed for alice"),
        "{reply}"
    );

    the_call(&app, &caller.connection)
        .end(EndReason::Normal)
        .await
        .expect("end the call");
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    let _ = caller.peer.close().await;
}

/// WebRTC callers speak Opus and SIP users G.711, so this bridge needs
/// the `opus` feature.
#[cfg(feature = "opus")]
#[tokio::test]
async fn a_chat_caller_is_bridged_to_a_sip_user_on_command() {
    let password = registrar_password();
    let app = chat_app(&password).await;
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (alice, answer, mut alice_calls) = answering_alice(gateway, &password).await;
    let caller = ChatCaller::connect(&app).await;

    caller.say("CALL_ALICE").await;
    match escalation_outcome(&mut events).await {
        AppEventKind::CallEstablished { leg, .. } => {
            assert_eq!(leg.caller_connection(), &caller.connection);
        }
        other => panic!("escalation failed: {other:?}"),
    }
    assert!(caller.hear().await.starts_with("Voice bridge established"));
    let alice_leg = alice_calls.recv().await.expect("alice answered");
    alice.bye(&alice_leg).send().await.expect("alice BYE");
    // A chat caller can still write, so the call goes on.
    assert_eq!(caller.hear().await, "The other person has left the call.");
    assert_eq!(
        the_call(&app, &caller.connection).state(),
        CallState::Active
    );

    the_call(&app, &caller.connection)
        .end(EndReason::Normal)
        .await
        .expect("end the call");
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    answer.abort();
    let _ = caller.peer.close().await;
    let _ = alice.shutdown_gracefully(None).await;
}

/// This used to leave the app without any event.
#[tokio::test]
async fn an_user_who_declines_is_reported_as_a_failed_escalation() {
    let password = registrar_password();
    let app = chat_app(&password).await;
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (alice, answer) = user(gateway, &password, false).await;
    let caller = ChatCaller::connect(&app).await;

    caller.say("CALL_ALICE").await;
    assert!(matches!(
        escalation_outcome(&mut events).await,
        AppEventKind::CallFailed { .. }
    ));
    assert!(caller
        .hear()
        .await
        .starts_with("Voice escalation failed for alice"));

    answer.abort();
    let _ = caller.peer.close().await;
    let _ = alice.shutdown_gracefully(None).await;
}

/// The handler works on a real SIP call, and the phone of a user who is
/// still ringing stops when the caller leaves.
#[tokio::test]
async fn a_ringing_user_is_released_when_the_caller_leaves() {
    let password = registrar_password();
    let outcome = Arc::new(StdMutex::new(None));
    let handler_outcome = Arc::clone(&outcome);
    let app = RvoipApp::builder()
        .callers(CallerPolicy::sip_only())
        .sip(
            sip_callers()
                .allow(Role::User, [Capability::Voice])
                .registrar_users([("alice", password.as_str())]),
        )
        .users(UserPolicy::named(["alice"]))
        .hangup_grace(NEVER)
        .on_call(move |call| {
            let outcome = Arc::clone(&handler_outcome);
            async move {
                let reached = call.connect_user("alice").await;
                *outcome.lock().unwrap() = Some(reached.map(|_| ()));
                Ok(())
            }
        })
        .build()
        .await
        .expect("build SIP app");
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (alice, answer) = user(gateway, &password, true).await;
    // She is at her phone, and lets it ring.
    answer.abort();
    let _ = answer.await;
    let (caller, caller_addr) = sip_endpoint("caller").await;
    let leg = invite(&caller, caller_addr, gateway).await;
    answered(&caller, &leg).await;
    let ringing = tokio::time::timeout(Duration::from_secs(10), alice.get_incoming_call())
        .await
        .expect("alice's phone rings")
        .expect("incoming call");
    let mut phone = alice
        .session(&ringing.session_id)
        .events()
        .await
        .expect("watch alice's phone");

    caller.bye(&leg).send().await.expect("caller BYE");
    let failed = escalation_outcome(&mut events).await;
    assert!(matches!(failed, AppEventKind::CallFailed { .. }));
    let outcome = outcome.lock().unwrap().take();
    assert!(
        matches!(outcome, Some(Err(AppError::CallEnded))),
        "{outcome:?}"
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match phone.next().await.expect("alice's phone events") {
                rvoip_sip::Event::CallCancelled { .. } => break,
                rvoip_sip::Event::CallAnswered { .. } => panic!("nobody answered"),
                _ => {}
            }
        }
    })
    .await
    .expect("alice's phone gets a CANCEL");
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;

    let _ = caller.shutdown_gracefully(None).await;
    let _ = alice.shutdown_gracefully(None).await;
}

#[tokio::test]
async fn a_sip_caller_gets_a_bye_when_the_handler_returns() {
    let app = builder()
        .sip(sip_callers())
        .on_call(|_| async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Ok(())
        })
        .build()
        .await
        .expect("build SIP app");
    let gateway = app.addresses().sip.expect("SIP listener");
    let (caller, caller_addr) = sip_endpoint("caller").await;
    let leg = invite(&caller, caller_addr, gateway).await;
    answered(&caller, &leg).await;
    caller
        .session(&leg)
        .wait_for_end(Some(Duration::from_secs(10)))
        .await
        .expect("the app hangs up");
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    let _ = caller.shutdown_gracefully(None).await;
}

/// The same attachment as the Vapi example, with a real WebRTC caller and a
/// local server in Vapi's place. The caller speaks Opus, so core can only
/// bridge the two when it is built with that codec.
#[cfg(feature = "vapi")]
#[tokio::test]
async fn a_webrtc_caller_reaches_a_vapi_agent_only_with_opus() {
    use axum::extract::ws::{WebSocket, WebSocketUpgrade};
    use rvoip_vapi::{
        VapiAdapter, VapiApiKey, VapiAssistant, VapiAudioFormat, VapiCallOptions, VapiConfig,
        VapiExistingCall,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind agent");
    let agent_addr = listener.local_addr().expect("agent address");
    let agent = tokio::spawn(async move {
        let listen = |upgrade: WebSocketUpgrade| async {
            upgrade.on_upgrade(|mut socket: WebSocket| async move {
                while let Some(Ok(_)) = socket.recv().await {}
            })
        };
        let routes = Router::new().route("/transport", get(listen));
        axum::serve(listener, routes).await.expect("serve agent");
    });
    let key = VapiApiKey::new(registrar_password()).expect("generated key");
    let vapi = VapiAdapter::new(VapiConfig::new(key).with_loopback_test_transport())
        .expect("Vapi adapter");
    let existing = VapiExistingCall::new(
        VapiCallOptions::new(VapiAssistant::saved("assistant"))
            .with_audio_format(VapiAudioFormat::PcmS16Le16Khz),
        "existing-call".into(),
        format!("ws://{agent_addr}/transport")
            .parse()
            .expect("agent URL"),
    )
    .expect("existing call");

    let app = chat_app(&registrar_password()).await;
    let core = app.orchestrator();
    let caller = ChatCaller::connect(&app).await;
    let codec = app
        .webrtc_adapter()
        .expect("WebRTC adapter")
        .streams(caller.connection.clone())
        .await
        .expect("caller streams")
        .first()
        .expect("caller audio")
        .codec();
    assert!(codec.name.eq_ignore_ascii_case("opus"), "{codec:?}");
    eventually("the caller is admitted", || app.call_count() == 1).await;
    let call = the_call(&app, &caller.connection);
    eventually("the call is active", || call.state() == CallState::Active).await;

    let attached = vapi
        .attach_existing_agent(&core, caller.connection.clone(), existing)
        .await;
    if cfg!(feature = "opus") {
        let agent_call = attached.expect("bridge the caller to the agent");
        assert!(core
            .media_graph_snapshot(agent_call.vapi_connection_id())
            .await
            .is_some());
    } else {
        let error = attached.err().expect("no codec for the caller's audio");
        assert!(
            matches!(error, RvoipError::UnsupportedCodec(_)),
            "{error:?}"
        );
    }

    call.end(EndReason::Normal).await.expect("end the call");
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    agent.abort();
    let _ = caller.peer.close().await;
}

// --- measurement ---

/// A thousand SIP callers, each bridged to a user, with audio on every
/// leg. Prints how many operational events core produced, how late the app
/// read them and how many lifecycle tasks core held. Run it on one CPU to
/// check the default sizing:
///
/// `taskset -c 0 cargo test -p rvoip --features app --lib -- --ignored \
///  a_thousand_bridged_calls_on_the_operational_stream --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement: 1,000 bridged SIP calls, needs a raised open-file limit"]
async fn a_thousand_bridged_calls_on_the_operational_stream() {
    const CALLS: usize = 1_000;
    const STEADY: Duration = Duration::from_secs(15);
    let password = registrar_password();
    let app = RvoipApp::builder()
        .callers(CallerPolicy::sip_only())
        .sip(
            sip_callers()
                .allow(Role::User, [Capability::Voice])
                .registrar_users([("alice", password.as_str())]),
        )
        .users(UserPolicy::named(["alice"]))
        .router(AssignmentPolicy::fixed("alice"))
        .max_calls(CALLS)
        .build()
        .await
        .expect("build SIP app");
    let core = app.orchestrator();
    let gateway = app.addresses().sip.expect("SIP listener");

    // Alice answers every call and remembers it, so audio can be sent on it.
    let (alice, _) = sip_endpoint("alice").await;
    let registration = alice
        .register(format!("sip:{gateway}"), "alice", &password)
        .with_from_uri("sip:alice@test.local")
        .with_expires(300)
        .send()
        .await
        .expect("send REGISTER");
    eventually_async(|| async { alice.is_registered(&registration).await.unwrap_or(false) }).await;
    let alice_legs = Arc::new(StdMutex::new(Vec::new()));
    let answering = Arc::clone(&alice);
    let legs = Arc::clone(&alice_legs);
    let answer = tokio::spawn(async move {
        while let Some(call) = answering.get_incoming_call().await {
            let answering = Arc::clone(&answering);
            let legs = Arc::clone(&legs);
            tokio::spawn(async move {
                if answering.accept_call(&call.session_id).await.is_ok() {
                    legs.lock().unwrap().push(call.session_id);
                }
            });
        }
    });

    let (caller, caller_addr) = sip_endpoint("caller").await;
    let setup = tokio::time::Instant::now();
    // Fifty calls being set up at a time, as a carrier trunk would send them.
    let dialing_slots = Arc::new(Semaphore::new(50));
    let mut dialing = tokio::task::JoinSet::new();
    for _ in 0..CALLS {
        let caller = Arc::clone(&caller);
        let slots = Arc::clone(&dialing_slots);
        dialing.spawn(async move {
            let _slot = slots.acquire_owned().await.expect("dialing slot");
            let leg = invite(&caller, caller_addr, gateway).await;
            caller
                .session(&leg)
                .wait_for_answered(Some(Duration::from_secs(60)))
                .await
                .map(|_| leg)
                .map_err(|error| error.to_string())
        });
    }
    let (caller_legs, unanswered): (Vec<_>, Vec<_>) = dialing
        .join_all()
        .await
        .into_iter()
        .partition(Result::is_ok);
    let caller_legs: Vec<_> = caller_legs.into_iter().filter_map(Result::ok).collect();
    let unanswered: Vec<String> = unanswered.into_iter().filter_map(Result::err).collect();
    assert!(
        unanswered.is_empty(),
        "{} calls unanswered after {:?}, {} up in the app; first: {:?}",
        unanswered.len(),
        setup.elapsed(),
        app.call_count(),
        unanswered.first()
    );
    tokio::time::timeout(Duration::from_secs(60), async {
        while app.call_count() < CALLS {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("every call is up");
    let mut bridging = tokio::task::JoinSet::new();
    for call in app.calls() {
        let slots = Arc::clone(&dialing_slots);
        bridging.spawn(async move {
            let _slot = slots.acquire_owned().await.expect("dialing slot");
            call.connect_user("alice").await.map(|_| ())
        });
    }
    let bridged = bridging
        .join_all()
        .await
        .into_iter()
        .filter(Result::is_ok)
        .count();
    let setup_took = setup.elapsed();
    assert_eq!(bridged, CALLS, "every call reaches alice");

    // 20 ms of silence on every leg, every 100 ms: enough for core to see
    // media on every connection each second.
    let pumping = Arc::new(AtomicBool::new(true));
    let mut pumps = Vec::new();
    for (endpoint, legs) in [
        (Arc::clone(&caller), caller_legs.clone()),
        (Arc::clone(&alice), alice_legs.lock().unwrap().clone()),
    ] {
        let pumping = Arc::clone(&pumping);
        pumps.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(100));
            let mut timestamp = 0_u32;
            while pumping.load(Ordering::Relaxed) {
                tick.tick().await;
                for leg in &legs {
                    let frame = rvoip_sip::AudioFrame::new(vec![0_i16; 160], 8_000, 1, timestamp);
                    let _ = endpoint.send_audio(leg, frame).await;
                }
                timestamp = timestamp.wrapping_add(160);
            }
        }));
    }

    let seen = &app.state.operational_seen;
    let before = seen.media_activity.load(Ordering::Relaxed);
    seen.peak_delay_us.store(0, Ordering::Relaxed);
    let mut peak_tasks = 0;
    let steady = tokio::time::Instant::now();
    while steady.elapsed() < STEADY {
        peak_tasks = peak_tasks.max(core.connection_lifecycle_task_count());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let activity = seen.media_activity.load(Ordering::Relaxed) - before;
    let peak_delay_us = seen.peak_delay_us.load(Ordering::Relaxed);
    pumping.store(false, Ordering::Relaxed);
    for pump in pumps {
        let _ = pump.await;
    }
    assert_eq!(app.call_count(), CALLS);
    assert_eq!(
        core.operational_event_stream_health(),
        OperationalEventStreamHealth::Healthy
    );

    let teardown = tokio::time::Instant::now();
    let mut hanging_up = tokio::task::JoinSet::new();
    for leg in caller_legs {
        let caller = Arc::clone(&caller);
        hanging_up.spawn(async move { caller.bye(&leg).send().await.is_ok() });
    }
    hanging_up.join_all().await;
    assert_nothing_held(&app, CALLS).await;
    let teardown_took = teardown.elapsed();

    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let setups = (256 * cpus).max(CALLS + SPARE_CONNECTIONS);
    eprintln!(
        "MEASURE cpus={cpus} calls={CALLS} setup={setup_took:?} \
         media_activity_per_s={:.0} peak_operational_delay_ms={:.1} \
         peak_lifecycle_tasks={peak_tasks} lifecycle_task_capacity={} \
         operational_capacity={} teardown={teardown_took:?}",
        activity as f64 / STEADY.as_secs_f64(),
        peak_delay_us as f64 / 1_000.0,
        (setups * 4).max(64),
        CALLS * CONNECTIONS_PER_CALL + SPARE_CONNECTIONS,
    );
    assert!(peak_tasks < (setups * 4).max(64));

    answer.abort();
    let _ = caller.shutdown_gracefully(None).await;
    let _ = alice.shutdown_gracefully(None).await;
}

async fn eventually_async<F, Fut>(mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    tokio::time::timeout(Duration::from_secs(20), async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("condition holds in time");
}

// ---------------------------------------------------------------------------
// Routing, assignment and the user directory.
// ---------------------------------------------------------------------------

/// What the scripted router does with the next caller.
enum Plan {
    Decide(CallDecision),
    Hang,
    Panic,
}

/// A router that follows a script, one step per caller, in the order the
/// callers reach it.
struct ScriptedRouter {
    plan: StdMutex<std::collections::VecDeque<Plan>>,
    asked: AtomicUsize,
}

impl ScriptedRouter {
    fn new(plan: impl IntoIterator<Item = Plan>) -> Arc<Self> {
        Arc::new(Self {
            plan: StdMutex::new(plan.into_iter().collect()),
            asked: AtomicUsize::new(0),
        })
    }
}

#[async_trait::async_trait]
impl CallRouter for Arc<ScriptedRouter> {
    async fn route(&self, call: &IncomingCall) -> CallDecision {
        assert_eq!(call.caller().transport(), Transport::Sip);
        assert_eq!(call.tenant(), &TenantId::from_string(DEFAULT_TENANT));
        self.asked.fetch_add(1, Ordering::SeqCst);
        let plan = self
            .plan
            .lock()
            .unwrap()
            .pop_front()
            .expect("a planned step");
        match plan {
            Plan::Decide(decision) => decision,
            Plan::Hang => std::future::pending().await,
            Plan::Panic => panic!("requested by the test"),
        }
    }
}

/// The SIP status a refusal maps to, for the reasons the app uses.
fn status(reason: &RejectReason) -> u16 {
    match reason {
        RejectReason::Busy => 486,
        RejectReason::NotFound => 404,
        RejectReason::Forbidden => 403,
        RejectReason::ServiceUnavailable {
            retry_after_secs: None,
        } => 503,
        _ => 0,
    }
}

fn refusal(adapter: &TestAdapter, caller: &ConnectionId) -> Option<u16> {
    adapter
        .rejected
        .lock()
        .unwrap()
        .iter()
        .find(|(id, _)| id == caller)
        .map(|(_, reason)| status(reason))
}

/// Start a caller and wait until the app has taken it or turned it away.
/// Returns the refusal's SIP status, if it was refused.
async fn decided(app: &RvoipApp, adapter: &TestAdapter) -> (ConnectionId, Option<u16>) {
    let caller = adapter.call().await;
    eventually("the router's decision is applied", || {
        !adapter.is_live(&caller)
            || app
                .calls()
                .iter()
                .any(|call| call.connection_id() == &caller)
    })
    .await;
    let rejected = refusal(adapter, &caller);
    (caller, rejected)
}

#[tokio::test]
async fn the_router_decides_who_is_taken_and_who_they_are_assigned_to() {
    let router = ScriptedRouter::new([
        Plan::Decide(CallDecision::assign_to("agent")),
        Plan::Decide(CallDecision::accept()),
        Plan::Decide(CallDecision::Reject(super::RejectReason::Busy)),
        Plan::Decide(CallDecision::Reject(super::RejectReason::Unavailable)),
        Plan::Decide(CallDecision::Reject(super::RejectReason::Forbidden)),
        Plan::Decide(CallDecision::Reject(super::RejectReason::NotFound)),
        // Not a user the app allows.
        Plan::Decide(CallDecision::assign_to("mallory")),
    ]);
    let (app, adapter) = start(
        RvoipApp::builder()
            .callers(CallerPolicy::sip_only())
            .users(UserPolicy::named(["agent"]))
            .router(Arc::clone(&router)),
    )
    .await;
    let mut events = app.subscribe_events();

    let (assigned, rejected) = decided(&app, &adapter).await;
    assert_eq!(rejected, None);
    let call = the_call(&app, &assigned);
    assert_eq!(call.assigned_user().as_deref(), Some("agent"));
    let (unassigned, rejected) = decided(&app, &adapter).await;
    assert_eq!(rejected, None);
    assert_eq!(the_call(&app, &unassigned).assigned_user(), None);

    for expected in [486, 503, 403, 404, 503] {
        let (_, rejected) = decided(&app, &adapter).await;
        assert_eq!(rejected, Some(expected));
    }
    assert_eq!(router.asked.load(Ordering::SeqCst), 7);
    assert_eq!(app.call_count(), 2);

    // Each call announces its start, and its assignment when it has one.
    let mut started = Vec::new();
    let mut changed = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while started.len() < 2 || changed.is_empty() {
            match events.recv().await.expect("app events").kind {
                AppEventKind::ConversationStarted {
                    assigned_employee, ..
                } => started.push(assigned_employee),
                AppEventKind::AssignmentChanged {
                    assigned_employee, ..
                } => changed.push(assigned_employee),
                _ => {}
            }
        }
    })
    .await
    .expect("both calls are announced");
    started.sort();
    assert_eq!(started, [None, Some("agent".to_string())]);
    assert_eq!(changed, ["agent"]);

    adapter.hang_up(&assigned).await;
    adapter.hang_up(&unassigned).await;
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

#[tokio::test]
async fn a_slow_or_panicking_router_turns_only_its_caller_away() {
    let router = ScriptedRouter::new([
        Plan::Hang,
        Plan::Decide(CallDecision::accept()),
        Plan::Panic,
        Plan::Decide(CallDecision::accept()),
    ]);
    let (app, adapter) = start(
        RvoipApp::builder()
            .callers(CallerPolicy::sip_only())
            .max_calls(2)
            .router_timeout(Duration::from_secs(2))
            .router(Arc::clone(&router)),
    )
    .await;
    let unavailable = Some(503);

    // The first caller's router never answers. The next caller is taken
    // while it waits.
    let stuck = adapter.call().await;
    eventually("the router is asked", || {
        router.asked.load(Ordering::SeqCst) == 1
    })
    .await;
    let (taken, rejected) = decided(&app, &adapter).await;
    assert_eq!(rejected, None);
    assert!(adapter.is_live(&stuck), "still waiting for the router");
    eventually("the stuck caller is turned away", || {
        !adapter.is_live(&stuck)
    })
    .await;
    assert_eq!(refusal(&adapter, &stuck), unavailable);

    let (_, rejected) = decided(&app, &adapter).await;
    assert_eq!(rejected, unavailable, "a panicking router");

    // Neither returned caller kept a slot: with a limit of two and one call
    // up, one more is still taken.
    let (last, rejected) = decided(&app, &adapter).await;
    assert_eq!(rejected, None);
    adapter.hang_up(&taken).await;
    adapter.hang_up(&last).await;
    assert_nothing_held(&app, 2).await;
}

#[tokio::test]
async fn an_unassigned_call_can_be_assigned_later() {
    let (app, adapter) = start(
        RvoipApp::builder()
            .callers(CallerPolicy::sip_only())
            .users(UserPolicy::named(["agent"])),
    )
    .await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &caller);
    assert_eq!(call.assigned_user(), None);

    adapter.message(&caller, "CALL_ASSIGNED_EMPLOYEE").await;
    eventually("the caller hears nobody is assigned", || {
        adapter.sent_to(&caller) == ["Nobody is available."]
    })
    .await;
    assert_eq!(call.state(), CallState::Active);

    assert!(matches!(call.assign("mallory"), Err(AppError::Policy(_))));
    assert_eq!(call.assigned_user(), None);
    call.assign("agent").expect("assign");
    assert_eq!(call.assigned_user().as_deref(), Some("agent"));
    let changed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(AppEventKind::AssignmentChanged {
                conversation_id,
                assigned_employee,
            }) = events.recv().await.map(|event| event.kind)
            {
                return (conversation_id, assigned_employee);
            }
        }
    })
    .await
    .expect("AssignmentChanged");
    assert_eq!(&changed.0, call.conversation_id());
    assert_eq!(changed.1, "agent");

    // Now the command tries the assigned user, who has no contact.
    adapter.message(&caller, "CALL_ASSIGNED_EMPLOYEE").await;
    eventually("the caller hears the escalation failed", || {
        adapter.sent_to(&caller).len() == 2
    })
    .await;
    assert!(adapter.sent_to(&caller)[1].starts_with("Voice escalation failed for agent"));

    adapter.hang_up(&caller).await;
    call.ended().await;
    assert!(matches!(call.assign("agent"), Err(AppError::CallEnded)));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

#[tokio::test]
async fn a_fixed_assignment_must_name_an_allowed_user() {
    let refused = RvoipApp::builder()
        .callers(CallerPolicy::sip_only())
        .users(UserPolicy::named(["agent"]))
        .router(AssignmentPolicy::fixed("mallory"))
        .build()
        .await;
    assert!(matches!(refused, Err(AppError::Policy(_))));
}

/// A directory that keeps nothing and records what the app tells it.
#[derive(Default)]
struct RecordingDirectory {
    asked: StdMutex<Vec<(String, Vec<Transport>)>>,
    added: StdMutex<Vec<(String, UserContact)>>,
    ended: StdMutex<Vec<ConnectionId>>,
}

#[async_trait::async_trait]
impl UserDirectory for Arc<RecordingDirectory> {
    async fn resolve(&self, user: &str, policy: &VoiceRoutingPolicy) -> Option<UserContact> {
        self.asked
            .lock()
            .unwrap()
            .push((user.to_string(), policy.transports().to_vec()));
        None
    }

    fn contact_added(&self, user: &str, contact: UserContact) {
        self.added.lock().unwrap().push((user.to_string(), contact));
    }

    fn connection_ended(&self, connection_id: &ConnectionId) {
        self.ended.lock().unwrap().push(connection_id.clone());
    }
}

#[tokio::test]
async fn a_custom_directory_is_asked_and_told() {
    let directory = Arc::new(RecordingDirectory::default());
    let (app, adapter) = start(builder().directory(Arc::clone(&directory))).await;
    let mut events = app.subscribe_events();

    let user_connection = ConnectionId::new();
    app.register_user_connection("agent", Transport::WebRtc, user_connection.clone())
        .await
        .expect("register");
    assert_eq!(
        *directory.added.lock().unwrap(),
        [(
            "agent".to_string(),
            UserContact::ActiveConnection {
                transport: Transport::WebRtc,
                connection_id: user_connection,
            }
        )]
    );

    let caller = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &caller);
    assert!(matches!(
        call.connect_user("agent").await,
        Err(AppError::NoVoiceContact(_))
    ));
    assert_eq!(
        *directory.asked.lock().unwrap(),
        [(
            "agent".to_string(),
            VoiceRoutingPolicy::default().transports().to_vec()
        )]
    );

    adapter.hang_up(&caller).await;
    eventually("the directory hears the caller left", || {
        directory.ended.lock().unwrap().contains(&caller)
    })
    .await;
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

// ---------------------------------------------------------------------------
// Events, drains and calls adopted from an authoritative owner.
// ---------------------------------------------------------------------------

/// The events for one call, oldest first, until it ends.
async fn events_until_ended(
    events: &mut broadcast::Receiver<AppEvent>,
    call_id: CallId,
) -> Vec<AppEvent> {
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut seen = Vec::new();
        loop {
            let event = events.recv().await.expect("app events");
            if event.call_id != call_id {
                continue;
            }
            let ended = matches!(event.kind, AppEventKind::CallEnded { .. });
            seen.push(event);
            if ended {
                return seen;
            }
        }
    })
    .await
    .expect("the call ends")
}

#[tokio::test]
async fn every_event_names_its_call_and_the_last_is_call_ended() {
    let (app, adapter) = start(builder()).await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &caller);
    let call_id = *call.id();
    let mut events = app.subscribe_events();
    tokio::time::sleep(Duration::from_millis(50)).await;
    adapter.hang_up(&caller).await;

    let seen = events_until_ended(&mut events, call_id).await;
    let last = seen.last().expect("an event");
    match &last.kind {
        AppEventKind::CallEnded { reason, duration } => {
            assert!(matches!(reason, CallEndReason::CallerLeft(_)), "{reason:?}");
            assert!(*duration >= Duration::from_millis(50));
        }
        other => panic!("not CallEnded: {other:?}"),
    }
    // By then the app has let go of the call.
    assert!(app.call(&call_id).is_none());
    assert!(seen.windows(2).all(|pair| pair[0].at <= pair[1].at));
}

#[tokio::test]
async fn the_first_events_of_a_call_say_it_was_accepted_and_assigned() {
    let (app, adapter) = start(builder()).await;
    let mut events = app.subscribe_events();
    let caller = adapter.call().await;
    let mut kinds = Vec::new();
    let call_id = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = events.recv().await.expect("app events");
            let done = matches!(event.kind, AppEventKind::AssignmentChanged { .. });
            kinds.push(event.kind);
            if done {
                return event.call_id;
            }
        }
    })
    .await
    .expect("the call is announced");
    assert!(matches!(
        kinds.as_slice(),
        [
            AppEventKind::CallAccepted { connection_id, transport: Transport::Sip },
            AppEventKind::ConversationStarted { assigned_employee: Some(_), .. },
            AppEventKind::AssignmentChanged { .. },
        ] if *connection_id == caller
    ));
    assert_eq!(the_call(&app, &caller).id(), &call_id);
    adapter.hang_up(&caller).await;
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

/// The next `CallRejected`: its connection and cause.
async fn next_rejected(events: &mut broadcast::Receiver<AppEvent>) -> (ConnectionId, RejectCause) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let AppEventKind::CallRejected {
                connection_id,
                cause,
            } = events.recv().await.expect("app events").kind
            {
                return (connection_id, cause);
            }
        }
    })
    .await
    .expect("a caller is rejected")
}

#[tokio::test]
async fn a_rejected_caller_is_reported_with_its_cause() {
    let (app, adapter) = start(builder().max_calls(1)).await;
    let mut events = app.subscribe_events();
    let first = adapter.call().await;
    next_accepted(&mut events).await;

    let over = adapter.call().await;
    assert_eq!(
        next_rejected(&mut events).await,
        (over, RejectCause::CallLimit)
    );
    adapter.hang_up(&first).await;
    assert_nothing_held(&app, 1).await;

    app.drain(Duration::from_secs(5)).await;
    let late = adapter.call().await;
    assert_eq!(
        next_rejected(&mut events).await,
        (late, RejectCause::Draining)
    );

    let (app, adapter) = start(
        RvoipApp::builder()
            .callers(CallerPolicy::webrtc_only())
            .users(UserPolicy::named(["agent"])),
    )
    .await;
    let mut events = app.subscribe_events();
    let sip = adapter.call().await;
    assert_eq!(
        next_rejected(&mut events).await,
        (sip, RejectCause::Transport)
    );
}

#[tokio::test]
async fn drain_counts_the_calls_it_leaves_running() {
    let (app, adapter) = start(builder()).await;
    let mut events = app.subscribe_events();
    for _ in 0..3 {
        adapter.call().await;
        next_accepted(&mut events).await;
    }
    let outcome = app.drain(Duration::from_secs(5)).await;
    assert_eq!(outcome.calls_remaining, 3);
    assert_eq!(app.call_count(), 3);

    // Then the rest of a rolling deploy: end what is left.
    let outcome = app.drain_for_shutdown(Duration::from_secs(10)).await;
    assert_eq!(outcome.calls_remaining, 0);
    assert!(outcome.completed, "{outcome:?}");
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

/// A rolling deploy: once drained, the app takes no new callers, and the
/// calls it has keep working until they end, and are released in full.
#[tokio::test]
async fn a_drained_app_keeps_its_calls_working() {
    let (app, adapter) = start(builder().on_message(|call, message| async move {
        call.send_text(format!("echo {}", message.text)).await
    }))
    .await;
    let mut events = app.subscribe_events();
    let current = adapter.call().await;
    next_accepted(&mut events).await;

    let outcome = app.drain(Duration::from_secs(5)).await;
    assert!(outcome.completed);
    assert_eq!(outcome.calls_remaining, 1);
    let late = adapter.call().await;
    eventually("the late caller is refused", || !adapter.is_live(&late)).await;

    adapter.message(&current, "still here").await;
    eventually("the call still answers", || {
        adapter.sent_to(&current) == ["echo still here"]
    })
    .await;
    let call = the_call(&app, &current);
    adapter.hang_up(&current).await;
    assert!(matches!(call.ended().await, CallEndReason::CallerLeft(_)));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

/// An authoritative owner that forwards the operational stream to the app,
/// and hands over its admissions.
async fn owner(
    config: AuthoritativeIngressConfig,
) -> (
    Arc<RvoipApp>,
    Arc<TestAdapter>,
    mpsc::Receiver<InboundAdmission>,
) {
    let (app, adapter) = start(builder().authoritative_ingress(config)).await;
    let app = Arc::new(app);
    let AuthoritativeIngress {
        admissions,
        mut operational,
    } = app
        .take_authoritative_ingress()
        .expect("authoritative receivers");
    let observer = Arc::clone(&app);
    tokio::spawn(async move {
        while let Some(event) = operational.recv().await {
            observer.observe_operational_event(&event);
        }
    });
    (app, adapter, admissions)
}

async fn next_admission(admissions: &mut mpsc::Receiver<InboundAdmission>) -> InboundAdmission {
    tokio::time::timeout(Duration::from_secs(10), admissions.recv())
        .await
        .expect("an admission")
        .expect("the gate is open")
}

#[tokio::test]
async fn an_adopted_call_runs_and_is_released_like_any_other() {
    let (app, adapter, mut admissions) =
        owner(AuthoritativeIngressConfig::default().with_bounded_lifecycles()).await;
    let mut events = app.subscribe_events();

    let caller = adapter.call().await;
    let call = app
        .adopt(
            next_admission(&mut admissions).await,
            CallSetup::new().assign_to("agent"),
        )
        .await
        .expect("adopt");
    assert_eq!(call.state(), CallState::Active);
    assert_eq!(call.connection_id(), &caller);
    assert_eq!(call.assigned_user().as_deref(), Some("agent"));
    assert_eq!(app.call_count(), 1);
    assert_eq!(
        adapter.accepted.lock().unwrap().as_slice(),
        [caller.clone()]
    );

    // The built-in handler answers it.
    adapter.message(&caller, "CALL_ASSIGNED_EMPLOYEE").await;
    eventually("the handler answers", || {
        !adapter.sent_to(&caller).is_empty()
    })
    .await;

    // The owner's forwarded stream ends it.
    adapter.hang_up(&caller).await;
    assert!(matches!(call.ended().await, CallEndReason::CallerLeft(_)));
    let seen = events_until_ended(&mut events, *call.id()).await;
    assert!(matches!(
        seen.last().map(|event| &event.kind),
        Some(AppEventKind::CallEnded { .. })
    ));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

#[tokio::test]
async fn adopt_turns_away_what_the_app_cannot_take() {
    let (app, adapter, mut admissions) =
        owner(AuthoritativeIngressConfig::default().with_bounded_lifecycles()).await;

    let stranger = adapter.call().await;
    assert!(matches!(
        app.adopt(
            next_admission(&mut admissions).await,
            CallSetup::new().assign_to("mallory"),
        )
        .await,
        Err(AppError::Policy(_))
    ));
    eventually("the caller is turned away", || !adapter.is_live(&stranger)).await;

    app.drain(Duration::from_secs(5)).await;
    let late = adapter.call().await;
    assert!(matches!(
        app.adopt(next_admission(&mut admissions).await, CallSetup::new())
            .await,
        Err(AppError::CallRefused(RejectCause::Draining))
    ));
    eventually("the late caller is turned away", || !adapter.is_live(&late)).await;
    assert_eq!(
        [refusal(&adapter, &stranger), refusal(&adapter, &late)],
        [Some(503), Some(503)]
    );
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

#[tokio::test]
async fn without_bounded_lifecycles_an_adopted_call_still_frees_its_slot() {
    let (app, adapter, mut admissions) = owner(AuthoritativeIngressConfig::default()).await;
    let caller = adapter.call().await;
    let call = app
        .adopt(next_admission(&mut admissions).await, CallSetup::new())
        .await
        .expect("adopt");
    adapter.hang_up(&caller).await;
    call.ended().await;
    eventually("the call leaves", || app.call_count() == 0).await;
    eventually("its slot is free", || {
        app.state.call_slots.available_permits() == DEFAULT_MAX_CALLS
    })
    .await;
    // Core keeps the history; releasing it is the owner's choice.
    assert!(app
        .orchestrator()
        .live_conversation_ids()
        .contains(call.conversation_id()));
}

/// Dropping the app ends its calls, which clean up as usual, and stops its
/// event loops, so nothing of the app is left behind.
#[tokio::test]
async fn dropping_the_app_ends_its_calls_and_stops_its_loops() {
    let (app, adapter) = start(builder()).await;
    let mut events = app.subscribe_events();
    let mut callers = Vec::new();
    for _ in 0..3 {
        callers.push(adapter.call().await);
        next_accepted(&mut events).await;
    }
    let call = the_call(&app, &callers[0]);
    let orchestrator = app.orchestrator();
    let state = Arc::downgrade(&app.state);

    drop(app);
    assert!(matches!(call.ended().await, CallEndReason::AppStopped));
    drop(call);
    eventually("every caller is hung up", || {
        callers.iter().all(|caller| !adapter.is_live(caller))
    })
    .await;
    eventually("the app is gone", || state.upgrade().is_none()).await;
    eventually("core releases the calls", || {
        orchestrator.live_conversation_ids().is_empty()
            && orchestrator.connection_id_budget_usage().0 == 0
    })
    .await;
    // The last events, then the end of the stream.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(
            events.recv().await,
            Err(broadcast::error::RecvError::Closed)
        ) {}
    })
    .await
    .expect("the event stream closes");
}
