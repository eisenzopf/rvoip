//! Many callers on one app: isolation, admission, cleanup and limits.

use super::*;
use std::sync::atomic::AtomicUsize;

use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionHandle, EndReason, RejectReason, SignatureHeaders,
    TransferTarget,
};
use rvoip_core::capability::NegotiatedCodecs;
use rvoip_core::connection::{Connection, ConnectionState, TransportHandle};
use rvoip_core::error::{Result as CoreResult, RvoipError};
use rvoip_core::ids::{ParticipantId, SessionId};
use rvoip_core::message::Message;
use rvoip_core::stream::MediaStream;

/// A SIP-shaped adapter driven by the test. It ends a connection the way the
/// real ones do: `end` returns, and `Ended` follows as an event.
struct TestAdapter {
    events: mpsc::Sender<AdapterEvent>,
    inbound: StdMutex<Option<mpsc::Receiver<AdapterEvent>>>,
    live: StdMutex<HashSet<ConnectionId>>,
    rejected: StdMutex<Vec<(ConnectionId, RejectReason)>>,
    sent: StdMutex<Vec<(ConnectionId, String)>>,
    refuse_accept: AtomicBool,
}

impl TestAdapter {
    fn new() -> Arc<Self> {
        let (events, inbound) = mpsc::channel(64);
        Arc::new(Self {
            events,
            inbound: StdMutex::new(Some(inbound)),
            live: StdMutex::default(),
            rejected: StdMutex::default(),
            sent: StdMutex::default(),
            refuse_accept: AtomicBool::new(false),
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

    async fn hang_up(&self, id: &ConnectionId) {
        if self.live.lock().unwrap().remove(id) {
            self.send(AdapterEvent::Ended {
                connection_id: id.clone(),
                reason: EndReason::Normal,
            })
            .await;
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
    fn is_connection_live(&self, id: &ConnectionId) -> bool {
        self.is_live(id)
    }
    async fn originate(&self, _: OriginateRequest) -> CoreResult<ConnectionHandle> {
        Err(RvoipError::NotImplemented("originate"))
    }
    async fn accept(&self, _: ConnectionId) -> CoreResult<()> {
        if self.refuse_accept.load(Ordering::SeqCst) {
            return Err(RvoipError::InvalidState("test refuses to accept"));
        }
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
        Ok(())
    }
    async fn resume(&self, _: ConnectionId) -> CoreResult<()> {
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
    async fn send_dtmf(&self, _: ConnectionId, _: &str, _: u32) -> CoreResult<()> {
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
        .customers(CustomerPolicy::sip_only())
        .employees(EmployeePolicy::named(["agent"]))
        .assignment(AssignmentPolicy::fixed("agent"))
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
                Ok(AppEvent::InboundCallAccepted { connection_id, .. }) => return connection_id,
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
async fn employee(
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

fn sip_customers() -> SipConfig {
    SipConfig::bind("127.0.0.1:0")
        .domain("test.local")
        .allow(Role::Customer, [Capability::Voice])
}

// ---------------------------------------------------------------------------
// Regressions: both fail on 0.5.11.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_second_caller_is_accepted_after_the_first_hangs_up() {
    let app = builder()
        .sip(sip_customers())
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
        .list_messages(conversation.clone(), Default::default(), None)
        .await
        .expect("list messages")
        .messages
        .len()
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
            .customers(CustomerPolicy::webrtc_only())
            .employees(EmployeePolicy::named(["agent"])),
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
        call.escalate_to_voice().await,
        Err(AppError::CallEnded)
    ));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
    assert_eq!(stored_messages(&app, call.conversation_id()).await, 0);
}

/// Ending a core Session leaves its connections up, so the app has to hang up.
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
    assert!(callers.iter().all(|caller| !adapter.is_live(caller)));
    assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
}

/// The app's event stream drops events when it falls behind. A hangup or a
/// message in the gap must not leak a call or go unread.
#[tokio::test]
async fn lost_events_do_not_leak_a_call_or_lose_a_message() {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let handled = Arc::new(AtomicUsize::new(0));
    let (handler_gate, handler_count) = (Arc::clone(&gate), Arc::clone(&handled));
    let (app, adapter) = start(builder().on_message(move |_, _| {
        let gate = Arc::clone(&handler_gate);
        let count = Arc::clone(&handler_count);
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            gate.acquire().await.expect("gate").forget();
            Ok(())
        }
    }))
    .await;
    let mut events = app.subscribe_events();
    let leaver = adapter.call().await;
    next_accepted(&mut events).await;
    let stayer = adapter.call().await;
    next_accepted(&mut events).await;
    let call = the_call(&app, &leaver);

    // Hold the event loop in a handler, then overflow its queue.
    adapter.message(&stayer, "one").await;
    eventually("the handler is busy", || {
        handled.load(Ordering::SeqCst) == 1
    })
    .await;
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
    gate.add_permits(10);

    assert!(matches!(call.ended().await, CallEndReason::CallerLeft(_)));
    eventually("the missed message is handled", || {
        handled.load(Ordering::SeqCst) == 2
    })
    .await;
    eventually("only the other call is left", || app.call_count() == 1).await;
    assert!(!app.ingress_health().admits_new_work);
}

// --- bounded lifecycles with the real adapters ---

#[tokio::test]
async fn sip_calls_are_fully_released_and_the_limit_answers_503() {
    let app = builder()
        .sip(sip_customers())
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

/// The outbound half of bounded mode: the employee's leg is originated into
/// the call's Session, and is ended with the caller's.
#[tokio::test]
async fn a_sip_employee_leg_belongs_to_its_call_and_ends_with_it() {
    let password = registrar_password();
    let app = RvoipApp::builder()
        .customers(CustomerPolicy::sip_only())
        .sip(
            sip_customers()
                .allow(Role::Employee, [Capability::Voice])
                .registrar_users([("alice", password.as_str())]),
        )
        .employees(EmployeePolicy::named(["alice"]))
        .assignment(AssignmentPolicy::fixed("alice"))
        .build()
        .await
        .expect("build SIP app");
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");

    let (alice, answer) = employee(gateway, &password, true).await;

    let (caller, caller_addr) = sip_endpoint("caller").await;
    for _ in 0..2 {
        let leg = invite(&caller, caller_addr, gateway).await;
        let connection = next_accepted(&mut events).await;
        answered(&caller, &leg).await;
        let call = the_call(&app, &connection);
        let bridge = call.escalate_to_voice().await.expect("reach alice");
        assert_eq!(bridge.customer_connection, connection);
        let core = app.orchestrator();
        assert_eq!(
            core.session_of(&bridge.employee_connection).as_ref(),
            Some(call.session_id())
        );
        assert_eq!(
            call.escalate_to_voice()
                .await
                .expect("ask again")
                .employee_connection,
            bridge.employee_connection
        );

        caller.bye(&leg).send().await.expect("caller BYE");
        assert!(matches!(call.ended().await, CallEndReason::CallerLeft(_)));
        assert_nothing_held(&app, DEFAULT_MAX_CALLS).await;
        assert!(core
            .connection_transport(&bridge.employee_connection)
            .is_err());
    }

    answer.abort();
    let _ = caller.shutdown_gracefully(None).await;
    let _ = alice.shutdown_gracefully(None).await;
}

#[tokio::test]
async fn webrtc_calls_are_fully_released() {
    use rvoip_webrtc::peer::{PeerRole, RvoipPeerConnection};

    let app = RvoipApp::builder()
        .customers(CustomerPolicy::webrtc_only())
        .webrtc(WebRtcConfig::ws("127.0.0.1:0").allow(Role::Customer, [Capability::Voice]))
        .employees(EmployeePolicy::named(["agent"]))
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
        .customers(CustomerPolicy::webrtc_only())
        .webrtc(
            WebRtcConfig::ws("127.0.0.1:0")
                .allow(Role::Customer, [Capability::Text, Capability::Voice])
                .escalation_command("CALL_ALICE"),
        )
        .sip(
            SipConfig::bind("127.0.0.1:0")
                .domain("test.local")
                .allow(Role::Employee, [Capability::Voice])
                .registrar_users([("alice", password)]),
        )
        .employees(EmployeePolicy::named(["alice"]))
        .assignment(AssignmentPolicy::fixed("alice"))
        .on_message(|call, message| async move {
            call.send_text(format!("echo {}", message.text)).await
        })
        .build()
        .await
        .expect("build chat app")
}

/// The outcome of the escalation that the app was asked for.
async fn escalation_outcome(events: &mut broadcast::Receiver<AppEvent>) -> AppEvent {
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut requested = false;
        loop {
            match events.recv().await {
                Ok(AppEvent::EscalationRequested { .. }) => requested = true,
                Ok(event @ (AppEvent::CallEstablished { .. } | AppEvent::CallFailed { .. })) => {
                    assert!(requested, "an outcome follows its request");
                    break event;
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
        AppEvent::CallFailed { .. }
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

/// WebRTC callers speak Opus and SIP employees G.711, so this bridge needs
/// the `opus` feature.
#[cfg(feature = "opus")]
#[tokio::test]
async fn a_chat_caller_is_bridged_to_a_sip_employee_on_command() {
    let password = registrar_password();
    let app = chat_app(&password).await;
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (alice, answer) = employee(gateway, &password, true).await;
    let caller = ChatCaller::connect(&app).await;

    caller.say("CALL_ALICE").await;
    match escalation_outcome(&mut events).await {
        AppEvent::CallEstablished { evidence, .. } => {
            assert_eq!(evidence.customer_connection, caller.connection);
        }
        other => panic!("escalation failed: {other:?}"),
    }
    assert!(caller.hear().await.starts_with("Voice bridge established"));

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
async fn an_employee_who_declines_is_reported_as_a_failed_escalation() {
    let password = registrar_password();
    let app = chat_app(&password).await;
    let mut events = app.subscribe_events();
    let gateway = app.addresses().sip.expect("SIP listener");
    let (alice, answer) = employee(gateway, &password, false).await;
    let caller = ChatCaller::connect(&app).await;

    caller.say("CALL_ALICE").await;
    assert!(matches!(
        escalation_outcome(&mut events).await,
        AppEvent::CallFailed { .. }
    ));
    assert!(caller
        .hear()
        .await
        .starts_with("Voice escalation failed for alice"));

    answer.abort();
    let _ = caller.peer.close().await;
    let _ = alice.shutdown_gracefully(None).await;
}
