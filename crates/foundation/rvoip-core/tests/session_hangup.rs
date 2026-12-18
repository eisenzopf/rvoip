//! Ending a Session hangs up its calls: what is ended and reported, who waits
//! for whom, and that a Connection joining meanwhile is never left up.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionAdapter, ConnectionHandle, EndReason, OriginateRequest,
    RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, NegotiatedCodecs};
use rvoip_core::commands::InboundAction;
use rvoip_core::config::Config;
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::error::{Result, RvoipError};
use rvoip_core::events::Event;
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::{ConnectionId, ConversationId, ParticipantId, SessionId, TenantId};
use rvoip_core::message::Message;
use rvoip_core::session::{ConnectionShutdownOutcome, Session, SessionMedium, SessionState};
use rvoip_core::stream::MediaStream;
use rvoip_core::Orchestrator;
use tokio::sync::{broadcast, mpsc, Notify, Semaphore};

/// How the far end treats a hang-up.
#[derive(Clone)]
enum Answer {
    /// Ends and says so.
    Ends,
    /// Ends once the semaphore gives a permit.
    EndsWhenReleased(Arc<Semaphore>),
    /// Accepts the end but never reports the terminal event.
    Silent,
    Refuses,
    Never,
}

/// A step the test can stop the adapter in.
struct Gate {
    entered: Notify,
    release: Notify,
}

struct LabAdapter {
    events: mpsc::Sender<AdapterEvent>,
    receiver: Mutex<Option<mpsc::Receiver<AdapterEvent>>>,
    live: Mutex<HashSet<ConnectionId>>,
    accepted: Mutex<HashSet<ConnectionId>>,
    answers: Mutex<HashMap<ConnectionId, Answer>>,
    /// Stops `accept` or `activate_outbound`.
    gate: Mutex<Option<Arc<Gate>>>,
    end_calls: AtomicUsize,
}

impl LabAdapter {
    fn new() -> Arc<Self> {
        let (events, receiver) = mpsc::channel(256);
        Arc::new(Self {
            events,
            receiver: Mutex::new(Some(receiver)),
            live: Mutex::default(),
            accepted: Mutex::default(),
            answers: Mutex::default(),
            gate: Mutex::default(),
            end_calls: AtomicUsize::new(0),
        })
    }

    fn is_up(&self, id: &ConnectionId) -> bool {
        self.live.lock().unwrap().contains(id)
    }

    fn set_answer(&self, id: &ConnectionId, answer: Answer) {
        self.answers.lock().unwrap().insert(id.clone(), answer);
    }

    fn stop_next_join(&self) -> Arc<Gate> {
        let gate = Arc::new(Gate {
            entered: Notify::new(),
            release: Notify::new(),
        });
        *self.gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    async fn pass_gate(&self) {
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }

    async fn far_end_leaves(&self, id: &ConnectionId) {
        if self.live.lock().unwrap().remove(id) {
            let _ = self
                .events
                .send(AdapterEvent::Ended {
                    connection_id: id.clone(),
                    reason: EndReason::Normal,
                })
                .await;
        }
    }
}

fn connection(id: ConnectionId, direction: Direction) -> Connection {
    Connection {
        id,
        session_id: SessionId::new(),
        participant_id: ParticipantId::new(),
        transport: Transport::Sip,
        direction,
        state: ConnectionState::Connecting,
        capabilities: CapabilityDescriptor::default(),
        negotiated_codecs: NegotiatedCodecs::default(),
        streams: vec![],
        messaging_enabled: false,
        transport_handle: TransportHandle(Arc::new(())),
        opened_at: Utc::now(),
        closed_at: None,
    }
}

#[async_trait]
impl ConnectionAdapter for LabAdapter {
    fn transport(&self) -> Transport {
        Transport::Sip
    }
    fn kind(&self) -> AdapterKind {
        AdapterKind::Interop
    }
    fn is_connection_live(&self, id: &ConnectionId) -> bool {
        self.is_up(id)
    }
    async fn originate(&self, _: OriginateRequest) -> Result<ConnectionHandle> {
        let id = ConnectionId::new();
        self.live.lock().unwrap().insert(id.clone());
        Ok(ConnectionHandle::new(connection(id, Direction::Outbound)))
    }
    async fn activate_outbound(&self, _: ConnectionId) -> Result<()> {
        self.pass_gate().await;
        Ok(())
    }
    async fn accept(&self, id: ConnectionId) -> Result<()> {
        self.pass_gate().await;
        if !self.is_up(&id) {
            return Err(RvoipError::ConnectionNotFound(id));
        }
        self.accepted.lock().unwrap().insert(id);
        Ok(())
    }
    async fn reject(&self, id: ConnectionId, _: RejectReason) -> Result<()> {
        self.far_end_leaves(&id).await;
        Ok(())
    }
    async fn end(&self, id: ConnectionId, _: EndReason) -> Result<()> {
        self.end_calls.fetch_add(1, Ordering::SeqCst);
        let answer = self.answers.lock().unwrap().get(&id).cloned();
        match answer.unwrap_or(Answer::Ends) {
            Answer::Ends => self.far_end_leaves(&id).await,
            Answer::EndsWhenReleased(release) => {
                release.acquire().await.expect("open").forget();
                self.far_end_leaves(&id).await;
            }
            Answer::Silent => {}
            Answer::Refuses => return Err(RvoipError::InvalidState("refused")),
            Answer::Never => std::future::pending().await,
        }
        Ok(())
    }
    async fn hold(&self, _: ConnectionId) -> Result<()> {
        Ok(())
    }
    async fn resume(&self, _: ConnectionId) -> Result<()> {
        Ok(())
    }
    async fn transfer(&self, _: ConnectionId, _: TransferTarget) -> Result<()> {
        Ok(())
    }
    async fn streams(&self, _: ConnectionId) -> Result<Vec<Arc<dyn MediaStream>>> {
        Ok(vec![])
    }
    async fn send_message(&self, _: ConnectionId, _: Message) -> Result<()> {
        Ok(())
    }
    async fn send_dtmf(&self, _: ConnectionId, _: &str, _: u32) -> Result<()> {
        Ok(())
    }
    async fn renegotiate_media(
        &self,
        _: ConnectionId,
        _: CapabilityDescriptor,
    ) -> Result<NegotiatedCodecs> {
        Ok(NegotiatedCodecs::default())
    }
    fn subscribe_events(&self) -> mpsc::Receiver<AdapterEvent> {
        self.receiver.lock().unwrap().take().expect("one consumer")
    }
    fn capabilities(&self) -> CapabilityDescriptor {
        CapabilityDescriptor::default()
    }
    async fn verify_request_signature(
        &self,
        _: ConnectionId,
        _: SignatureHeaders,
    ) -> Result<IdentityAssurance> {
        Ok(IdentityAssurance::Anonymous)
    }
}

struct Lab {
    core: Arc<Orchestrator>,
    adapter: Arc<LabAdapter>,
    conversation: ConversationId,
}

const NEVER: Duration = Duration::from_secs(600);
/// Well below any limit a test must not wait for.
const PROMPT: Duration = Duration::from_secs(5);

impl Lab {
    async fn new(config: Config) -> Self {
        let core = Orchestrator::new(config);
        let adapter = LabAdapter::new();
        core.register(adapter.clone()).expect("register");
        let conversation = core
            .open_conversation(
                TenantId::new(),
                ConversationPolicy::default(),
                HashMap::new(),
            )
            .await
            .expect("open conversation");
        Self {
            core,
            adapter,
            conversation,
        }
    }

    async fn session(&self) -> SessionId {
        self.core
            .start_session(self.conversation.clone(), SessionMedium::Voice, vec![])
            .await
            .expect("start session")
    }

    /// An inbound call core knows about but nobody has answered.
    async fn ringing(&self) -> ConnectionId {
        let id = ConnectionId::new();
        self.adapter.live.lock().unwrap().insert(id.clone());
        self.adapter
            .events
            .send(AdapterEvent::InboundConnection {
                connection: connection(id.clone(), Direction::Inbound),
            })
            .await
            .expect("core listens");
        eventually("core knows the call", || {
            self.core.connection_transport(&id).is_ok()
        })
        .await;
        id
    }

    async fn caller(&self, session: &SessionId) -> ConnectionId {
        let id = self.ringing().await;
        // Core may list the call just before it is ready to be answered.
        for _ in 0..200 {
            match answer(&self.core, &id, session).await {
                Ok(()) => return id,
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
        panic!("the call could not be answered");
    }

    fn snapshot(&self, session: &SessionId) -> Session {
        self.core
            .session(session)
            .expect("session kept")
            .read()
            .unwrap()
            .clone()
    }

    fn state(&self, session: &SessionId) -> SessionState {
        self.snapshot(session).state
    }

    async fn wait_until_ending(&self, session: &SessionId) {
        eventually("the end has begun", || {
            self.state(session) == SessionState::Ending
        })
        .await;
    }
}

async fn answer(core: &Orchestrator, id: &ConnectionId, session: &SessionId) -> Result<()> {
    core.route_inbound_connection(
        id.clone(),
        InboundAction::Accept {
            session_id: session.clone(),
            participant_id: ParticipantId::new(),
        },
    )
    .await
}

fn dial(session: &SessionId) -> OriginateRequest {
    OriginateRequest::new(
        session.clone(),
        ParticipantId::new(),
        "sip:callee@example.invalid",
        Direction::Outbound,
        CapabilityDescriptor::default(),
    )
    .with_transport(Transport::Sip)
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Let late events arrive, then count Connection ends per Connection and
/// Session ends.
async fn count_ends(
    events: &mut broadcast::Receiver<Event>,
) -> (HashMap<ConnectionId, usize>, usize) {
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut connections = HashMap::new();
    let mut sessions = 0;
    while let Ok(event) = events.try_recv() {
        match event {
            Event::ConnectionEnded { connection_id, .. }
            | Event::ConnectionFailed { connection_id, .. } => {
                *connections.entry(connection_id).or_default() += 1;
            }
            Event::SessionEnded { .. } => sessions += 1,
            _ => {}
        }
    }
    (connections, sessions)
}

fn outcome(
    report: &rvoip_core::session::SessionShutdownReport,
    id: &ConnectionId,
) -> ConnectionShutdownOutcome {
    report
        .connections
        .iter()
        .find(|(reported, _)| reported == id)
        .map(|(_, outcome)| outcome.clone())
        .expect("reported")
}

#[tokio::test]
async fn ending_a_session_hangs_up_every_call_once() {
    let lab = Lab::new(Config::default()).await;
    let session = lab.session().await;
    let caller = lab.caller(&session).await;
    let callee = lab
        .core
        .originate_connection(dial(&session))
        .await
        .expect("dial")
        .connection
        .id
        .clone();
    let mut events = lab.core.subscribe_events();

    let report = lab
        .core
        .end_session(session.clone(), EndReason::Cancelled)
        .await
        .expect("end session");

    assert!(
        report.finalized && report.all_connections_ended(),
        "{report:?}"
    );
    assert_eq!(report.connections.len(), 2);
    assert!(!lab.adapter.is_up(&caller) && !lab.adapter.is_up(&callee));
    let ended = lab.snapshot(&session);
    assert_eq!(ended.state, SessionState::Ended);
    assert!(matches!(ended.end_reason, Some(EndReason::Cancelled)));
    let both = HashSet::from([caller.clone(), callee.clone()]);
    assert_eq!(ended.hung_up, both);
    let (connections, sessions) = count_ends(&mut events).await;
    let once: HashMap<_, usize> = both.into_iter().map(|id| (id, 1)).collect();
    assert_eq!(connections, once);
    assert_eq!(sessions, 1);
    assert_eq!(lab.adapter.end_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_call_that_does_not_answer_costs_the_configured_limit() {
    let lab =
        Lab::new(Config::default().with_session_end_timeout(Duration::from_millis(200))).await;
    let session = lab.session().await;
    let stuck = lab.caller(&session).await;
    let refusing = lab.caller(&session).await;
    let well = lab.caller(&session).await;
    lab.adapter.set_answer(&stuck, Answer::Never);
    lab.adapter.set_answer(&refusing, Answer::Refuses);

    let started = Instant::now();
    let report = lab
        .core
        .end_session(session.clone(), EndReason::Normal)
        .await
        .expect("end session");

    assert!(started.elapsed() >= Duration::from_millis(200));
    assert!(started.elapsed() < PROMPT);
    assert_eq!(
        outcome(&report, &stuck),
        ConnectionShutdownOutcome::TimedOut
    );
    assert!(matches!(
        outcome(&report, &refusing),
        ConnectionShutdownOutcome::Failed { .. }
    ));
    assert_eq!(outcome(&report, &well), ConnectionShutdownOutcome::Ended);
    assert!(report.finalized);
    assert_eq!(lab.state(&session), SessionState::Ended);
    // Still registered until its adapter gives it up.
    assert!(lab.core.connection_transport(&stuck).is_ok());
}

#[tokio::test]
async fn kept_connections_stay_up_and_can_join_another_session() {
    let lab = Lab::new(Config::default()).await;
    let first = lab.session().await;
    let caller = lab.caller(&first).await;

    lab.core
        .end_session_keep_connections(first.clone(), EndReason::Normal)
        .await
        .expect("end session");
    assert_eq!(lab.adapter.end_calls.load(Ordering::SeqCst), 0);
    assert!(lab.adapter.is_up(&caller));
    assert_eq!(lab.core.session_of(&caller), None);
    let ended = lab.snapshot(&first);
    assert_eq!(ended.state, SessionState::Ended);
    assert!(ended.hung_up.is_empty());
    lab.core
        .end_session_keep_connections(first, EndReason::Normal)
        .await
        .expect("ending twice is fine");

    let second = lab.session().await;
    answer(&lab.core, &caller, &second).await.expect("join");
    assert_eq!(lab.core.session_of(&caller), Some(second.clone()));
    let report = lab
        .core
        .end_session(second, EndReason::Normal)
        .await
        .expect("end session");
    assert!(report.all_connections_ended());
    assert!(!lab.adapter.is_up(&caller));
}

#[tokio::test]
async fn a_second_caller_waits_for_the_first_and_keeps_its_reason() {
    let lab = Lab::new(Config::default().with_session_end_timeout(NEVER)).await;
    let session = lab.session().await;
    let caller = lab.caller(&session).await;
    let release = Arc::new(Semaphore::new(0));
    lab.adapter
        .set_answer(&caller, Answer::EndsWhenReleased(Arc::clone(&release)));
    let mut events = lab.core.subscribe_events();
    let end = |reason| {
        let core = Arc::clone(&lab.core);
        let session = session.clone();
        tokio::spawn(async move { core.end_session(session, reason).await })
    };

    let first = end(EndReason::Cancelled);
    lab.wait_until_ending(&session).await;
    let second = end(EndReason::Timeout);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!second.is_finished(), "the call is still being hung up");
    assert_eq!(lab.state(&session), SessionState::Ending);

    release.add_permits(1);
    let second = tokio::time::timeout(PROMPT, second)
        .await
        .expect("woken by the first")
        .unwrap()
        .expect("end session");
    assert_eq!(lab.state(&session), SessionState::Ended);
    let first = first.await.unwrap().expect("end session");
    assert!(first.finalized && first.all_connections_ended());
    assert!(!second.finalized && second.connections.is_empty());
    assert!(matches!(
        lab.snapshot(&session).end_reason,
        Some(EndReason::Cancelled)
    ));
    assert_eq!(count_ends(&mut events).await.1, 1);
    assert_eq!(lab.adapter.end_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn hang_ups_outlive_a_caller_that_stops_waiting_and_a_drain_waits_for_them() {
    let lab = Lab::new(Config::default()).await;
    let session = lab.session().await;
    let caller = lab.caller(&session).await;
    let release = Arc::new(Semaphore::new(0));
    lab.adapter
        .set_answer(&caller, Answer::EndsWhenReleased(Arc::clone(&release)));
    let idle = lab.core.connection_lifecycle_task_count();

    let given_up = tokio::time::timeout(
        Duration::from_millis(50),
        lab.core.end_session(session.clone(), EndReason::Normal),
    )
    .await;
    assert!(given_up.is_err());
    assert_eq!(lab.state(&session), SessionState::Ended);
    assert_eq!(
        lab.snapshot(&session).hung_up,
        HashSet::from([caller.clone()])
    );
    assert_eq!(lab.core.connection_lifecycle_task_count(), idle + 1);

    let drain = tokio::spawn({
        let core = Arc::clone(&lab.core);
        async move { core.drain_sessions(Duration::from_secs(20)).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!drain.is_finished(), "the drain waits for the hang-up");
    release.add_permits(1);
    tokio::time::timeout(PROMPT, drain)
        .await
        .expect("the drain ends with the hang-up")
        .unwrap();
    assert!(!lab.adapter.is_up(&caller));
}

#[tokio::test]
async fn an_abandoned_hang_up_ends_with_its_limit_or_with_shutdown() {
    // With its limit.
    let lab = Lab::new(Config::default()).await;
    let session = lab.session().await;
    let caller = lab.caller(&session).await;
    lab.adapter.set_answer(&caller, Answer::Never);
    let idle = lab.core.connection_lifecycle_task_count();
    let _ = tokio::time::timeout(
        Duration::from_millis(20),
        lab.core
            .end_session_bounded(session, EndReason::Normal, Duration::from_millis(200)),
    )
    .await;
    assert_eq!(lab.core.connection_lifecycle_task_count(), idle + 1);
    eventually("the hang-up stops at its limit", || {
        lab.core.connection_lifecycle_task_count() == idle
    })
    .await;

    // With shutdown.
    let session = lab.session().await;
    let caller = lab.caller(&session).await;
    lab.adapter.set_answer(&caller, Answer::Never);
    let _ = tokio::time::timeout(
        Duration::from_millis(20),
        lab.core
            .end_session_bounded(session.clone(), EndReason::Normal, NEVER),
    )
    .await;
    tokio::time::timeout(PROMPT, lab.core.drain_connection_lifecycle_tasks())
        .await
        .expect("shutdown does not wait for the limit");
    assert_eq!(lab.core.connection_lifecycle_task_count(), 0);
}

/// The way applications ended calls before: one by one, then the Session.
#[tokio::test]
async fn calls_already_ended_one_by_one_are_not_asked_or_waited_for_again() {
    let lab = Lab::new(Config::default().with_session_end_timeout(NEVER)).await;
    let session = lab.session().await;
    let prompt = lab.caller(&session).await;
    let silent = lab.caller(&session).await;
    // Core never hears that this one is gone, so it still lists it.
    lab.adapter.set_answer(&silent, Answer::Silent);
    for id in [&prompt, &silent] {
        lab.core
            .end_connection(id.clone(), EndReason::Normal)
            .await
            .expect("end connection");
    }
    // From here on a second request would never be answered.
    lab.adapter.set_answer(&silent, Answer::Never);

    let report = tokio::time::timeout(
        PROMPT,
        lab.core.end_session(session.clone(), EndReason::Normal),
    )
    .await
    .expect("nothing to wait for")
    .expect("end session");
    assert!(report.all_connections_ended(), "{report:?}");
    assert_eq!(lab.adapter.end_calls.load(Ordering::SeqCst), 2);
    assert!(lab.snapshot(&session).hung_up.is_empty());
}

#[tokio::test]
async fn a_call_the_application_gave_up_on_is_asked_again_without_waiting() {
    let lab = Lab::new(Config::default().with_session_end_timeout(NEVER)).await;
    let session = lab.session().await;
    let caller = lab.caller(&session).await;
    lab.adapter.set_answer(&caller, Answer::Never);
    let given_up = tokio::time::timeout(
        Duration::from_millis(20),
        lab.core.end_connection(caller.clone(), EndReason::Normal),
    )
    .await;
    assert!(given_up.is_err());
    let release = Arc::new(Semaphore::new(0));
    lab.adapter
        .set_answer(&caller, Answer::EndsWhenReleased(Arc::clone(&release)));

    let report = tokio::time::timeout(PROMPT, lab.core.end_session(session, EndReason::Normal))
        .await
        .expect("does not wait for it a second time")
        .expect("end session");
    assert_eq!(
        outcome(&report, &caller),
        ConnectionShutdownOutcome::TimedOut
    );
    release.add_permits(1);
    eventually("the second request hangs up", || {
        !lab.adapter.is_up(&caller)
    })
    .await;
}

#[tokio::test]
async fn a_refused_end_connection_is_tried_again() {
    let lab = Lab::new(Config::default()).await;
    let session = lab.session().await;
    let caller = lab.caller(&session).await;
    lab.adapter.set_answer(&caller, Answer::Refuses);
    assert!(lab
        .core
        .end_connection(caller.clone(), EndReason::Normal)
        .await
        .is_err());
    lab.adapter.set_answer(&caller, Answer::Ends);
    let report = lab
        .core
        .end_session(session, EndReason::Normal)
        .await
        .expect("end session");
    assert!(report.all_connections_ended());
    assert!(!lab.adapter.is_up(&caller));
}

/// What an application reads to tell "we hung up" from "the caller left".
#[tokio::test]
async fn hung_up_lists_only_calls_the_end_itself_ended() {
    let lab = Lab::new(Config::default()).await;
    let session = lab.session().await;
    let left = lab.caller(&session).await;
    let stayed = lab.caller(&session).await;
    lab.adapter.far_end_leaves(&left).await;
    eventually("core has seen the caller leave", || {
        lab.core.connection_transport(&left).is_err()
    })
    .await;
    lab.core
        .end_session(session.clone(), EndReason::Normal)
        .await
        .expect("end session");
    assert_eq!(lab.snapshot(&session).hung_up, HashSet::from([stayed]));

    // The last caller leaving ends the Session too, with nobody hung up.
    let session = lab.session().await;
    let left = lab.caller(&session).await;
    lab.adapter.far_end_leaves(&left).await;
    eventually("the Session ends with its last call", || {
        lab.state(&session) == SessionState::Ended
    })
    .await;
    assert!(lab.snapshot(&session).hung_up.is_empty());
}

#[tokio::test]
async fn a_forced_close_hangs_up_all_sessions_at_once() {
    let lab = Lab::new(Config::default().with_session_end_timeout(NEVER)).await;
    let release = Arc::new(Semaphore::new(0));
    let mut callers = Vec::new();
    for _ in 0..3 {
        let session = lab.session().await;
        let caller = lab.caller(&session).await;
        lab.adapter
            .set_answer(&caller, Answer::EndsWhenReleased(Arc::clone(&release)));
        callers.push(caller);
    }
    let close = tokio::spawn({
        let core = Arc::clone(&lab.core);
        let conversation = lab.conversation.clone();
        async move { core.close_conversation(conversation, true).await }
    });
    eventually("every Session is ending", || {
        lab.adapter.end_calls.load(Ordering::SeqCst) == 3
    })
    .await;
    release.add_permits(3);
    tokio::time::timeout(PROMPT, close)
        .await
        .expect("closes with the last call")
        .unwrap()
        .expect("close");
    assert!(callers.iter().all(|caller| !lab.adapter.is_up(caller)));
}

#[tokio::test]
async fn a_call_being_answered_when_the_session_ends_is_hung_up() {
    let lab = Lab::new(Config::default()).await;
    let session = lab.session().await;
    // Warm up so the next call can be answered at once.
    let other = lab.session().await;
    lab.caller(&other).await;
    let caller = lab.ringing().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let gate = lab.adapter.stop_next_join();
    let answering = tokio::spawn({
        let (core, caller, session) = (Arc::clone(&lab.core), caller.clone(), session.clone());
        async move { answer(&core, &caller, &session).await }
    });
    tokio::time::timeout(PROMPT, gate.entered.notified())
        .await
        .expect("answering");
    let report = lab
        .core
        .end_session(session, EndReason::Normal)
        .await
        .expect("end session");
    assert_eq!(report.connections.len(), 1, "it was a member already");
    gate.release.notify_one();
    assert!(answering.await.unwrap().is_err());
    assert!(!lab.adapter.is_up(&caller));
}

#[tokio::test]
async fn a_call_being_dialled_when_the_session_ends_is_hung_up() {
    let lab = Lab::new(Config::default()).await;
    let session = lab.session().await;
    let gate = lab.adapter.stop_next_join();
    let dialling = tokio::spawn({
        let (core, request) = (Arc::clone(&lab.core), dial(&session));
        async move { core.originate_connection(request).await.map(|_| ()) }
    });
    tokio::time::timeout(PROMPT, gate.entered.notified())
        .await
        .expect("dialling");
    let report = lab
        .core
        .end_session(session, EndReason::Normal)
        .await
        .expect("end session");
    assert_eq!(report.connections.len(), 1, "it was a member already");
    gate.release.notify_one();
    assert!(dialling.await.unwrap().is_err());
    assert!(lab.adapter.live.lock().unwrap().is_empty());
}

/// Whatever the timing, a joining call is either refused or hung up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_joining_while_its_session_ends_is_never_left_up() {
    const ROUNDS: usize = 300;
    let lab = Lab::new(Config::default()).await;
    let (mut joined, mut refused) = (0, 0);
    for round in 0..ROUNDS {
        let session = lab.session().await;
        let inbound = lab.ringing().await;
        let ready = Arc::new(tokio::sync::Barrier::new(3));
        let answering = tokio::spawn({
            let (core, id, session) = (Arc::clone(&lab.core), inbound.clone(), session.clone());
            let ready = Arc::clone(&ready);
            async move {
                ready.wait().await;
                answer(&core, &id, &session).await.is_ok()
            }
        });
        let dialling = tokio::spawn({
            let (core, request) = (Arc::clone(&lab.core), dial(&session));
            let ready = Arc::clone(&ready);
            async move {
                ready.wait().await;
                core.originate_connection(request).await.is_ok()
            }
        });
        ready.wait().await;
        // Spread the end over the time the two joins take.
        for _ in 0..(round % 20) * 50 {
            std::hint::spin_loop();
        }
        let report = lab
            .core
            .end_session(session.clone(), EndReason::Normal)
            .await
            .expect("end session");
        assert!(report.all_connections_ended(), "round {round}: {report:?}");
        let answered = answering.await.unwrap();
        let dialled = dialling.await.unwrap();
        for up in [answered, dialled] {
            *(if up { &mut joined } else { &mut refused }) += 1;
        }

        let left_ringing = !answered && !lab.adapter.accepted.lock().unwrap().contains(&inbound);
        if left_ringing {
            // Refused before it was answered: the application's to reject.
            if lab.adapter.is_up(&inbound) {
                let _ = lab
                    .core
                    .route_inbound_connection(
                        inbound.clone(),
                        InboundAction::Reject {
                            reason: RejectReason::Busy,
                        },
                    )
                    .await;
                lab.adapter.far_end_leaves(&inbound).await;
            }
        }
        eventually("no call is left up", || {
            lab.adapter.live.lock().unwrap().is_empty()
        })
        .await;
        assert_eq!(lab.state(&session), SessionState::Ended);
    }
    println!("{joined} joined and were hung up, {refused} were refused");
}
