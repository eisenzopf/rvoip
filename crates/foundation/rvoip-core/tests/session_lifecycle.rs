//! P1 acceptance — Session lifecycle through the Orchestrator.
//!
//! Covers:
//! - `start_session` / `end_session` / `join_session` / `leave_session`
//!   and the events they emit.
//! - State-machine enforcement: start_session rejected on a Closed
//!   Conversation; join_session rejected on Ended Session.
//! - Initiating → Active transition on first join.
//! - `session_of()` reverse-index population/clearing via
//!   `InboundAction::Accept`.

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
use rvoip_core::error::{Result as RvResult, RvoipError};
use rvoip_core::events::Event;
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::{ConnectionId, ParticipantId, SessionId, TenantId};
use rvoip_core::message::Message;
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::participant::{ParticipantKind, ParticipantRole};
use rvoip_core::session::{ConnectionShutdownOutcome, SessionMedium, SessionState};
use rvoip_core::stream::MediaStream;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast::Receiver, mpsc};

async fn next_event(rx: &mut Receiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("event channel timed out")
        .expect("event channel closed")
}

// ----------------------------------------------------------------------
// Minimal stub adapter for InboundAction::Accept coverage. Just enough
// to register, deliver an InboundConnection event, and accept it.
// ----------------------------------------------------------------------

struct StubAdapter {
    inbound: Mutex<Option<mpsc::Receiver<AdapterEvent>>>,
    /// Connections whose adapter `end` never answers.
    hang_end: Mutex<Vec<ConnectionId>>,
    end_calls: AtomicUsize,
}

impl StubAdapter {
    fn new() -> (Arc<Self>, mpsc::Sender<AdapterEvent>) {
        let (tx, rx) = mpsc::channel(16);
        let adapter = Arc::new(Self {
            inbound: Mutex::new(Some(rx)),
            hang_end: Mutex::new(Vec::new()),
            end_calls: AtomicUsize::new(0),
        });
        (adapter, tx)
    }
}

#[async_trait::async_trait]
impl ConnectionAdapter for StubAdapter {
    fn transport(&self) -> Transport {
        Transport::Sip
    }
    fn kind(&self) -> AdapterKind {
        AdapterKind::Interop
    }
    async fn originate(&self, _request: OriginateRequest) -> RvResult<ConnectionHandle> {
        Err(RvoipError::NotImplemented("stub adapter: originate"))
    }
    async fn accept(&self, _conn: ConnectionId) -> RvResult<()> {
        Ok(())
    }
    async fn reject(&self, _conn: ConnectionId, _reason: RejectReason) -> RvResult<()> {
        Ok(())
    }
    async fn end(&self, conn: ConnectionId, _reason: EndReason) -> RvResult<()> {
        self.end_calls.fetch_add(1, Ordering::SeqCst);
        if self.hang_end.lock().unwrap().contains(&conn) {
            std::future::pending::<()>().await;
        }
        Ok(())
    }
    async fn hold(&self, _conn: ConnectionId) -> RvResult<()> {
        Ok(())
    }
    async fn resume(&self, _conn: ConnectionId) -> RvResult<()> {
        Ok(())
    }
    async fn transfer(&self, _conn: ConnectionId, _target: TransferTarget) -> RvResult<()> {
        Ok(())
    }
    async fn streams(&self, _conn: ConnectionId) -> RvResult<Vec<Arc<dyn MediaStream>>> {
        Ok(vec![])
    }
    async fn send_message(&self, _conn: ConnectionId, _msg: Message) -> RvResult<()> {
        Ok(())
    }
    async fn send_dtmf(
        &self,
        _conn: ConnectionId,
        _digits: &str,
        _duration_ms: u32,
    ) -> RvResult<()> {
        Ok(())
    }
    async fn renegotiate_media(
        &self,
        _conn: ConnectionId,
        _caps: CapabilityDescriptor,
    ) -> RvResult<NegotiatedCodecs> {
        Ok(NegotiatedCodecs::default())
    }
    fn subscribe_events(&self) -> mpsc::Receiver<AdapterEvent> {
        self.inbound
            .lock()
            .unwrap()
            .take()
            .expect("StubAdapter::subscribe_events called twice")
    }
    fn capabilities(&self) -> CapabilityDescriptor {
        CapabilityDescriptor::default()
    }
    async fn verify_request_signature(
        &self,
        _conn: ConnectionId,
        _sig: SignatureHeaders,
    ) -> RvResult<IdentityAssurance> {
        Ok(IdentityAssurance::Anonymous)
    }
}

fn make_inbound_connection(id: &ConnectionId) -> Connection {
    Connection {
        id: id.clone(),
        session_id: SessionId::new(),
        participant_id: ParticipantId::new(),
        transport: Transport::Sip,
        direction: Direction::Inbound,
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

// ----------------------------------------------------------------------
// Tests
// ----------------------------------------------------------------------

#[tokio::test]
async fn start_session_emits_session_started_with_conversation_id() {
    let orch = Orchestrator::new(Config::default());
    let mut events = orch.subscribe_events();

    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    // Drain ConversationOpened.
    let _ = next_event(&mut events).await;

    let sid = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("start_session");

    match next_event(&mut events).await {
        Event::SessionStarted {
            session_id,
            conversation_id,
            ..
        } => {
            assert_eq!(session_id, sid);
            assert_eq!(conversation_id, cid);
        }
        other => panic!("expected SessionStarted, got {other:?}"),
    }

    let session = orch.session(&sid).expect("session tracked");
    let s = session.read().unwrap();
    assert_eq!(s.state, SessionState::Initiating);
    assert_eq!(s.medium, SessionMedium::Voice);
    assert!(s.participants.is_empty());
    assert!(s.connections.is_empty());
}

#[tokio::test]
async fn start_session_rejects_when_conversation_is_closed() {
    let orch = Orchestrator::new(Config::default());
    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    orch.close_conversation(cid.clone(), false)
        .await
        .expect("close");
    match orch.start_session(cid, SessionMedium::Voice, vec![]).await {
        Err(RvoipError::InvalidState(_)) => {}
        other => panic!("expected InvalidState, got {other:?}"),
    }
}

#[tokio::test]
async fn join_session_first_join_transitions_to_active() {
    let orch = Orchestrator::new(Config::default());
    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let sid = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("start_session");
    let mut events = orch.subscribe_events();

    let pid = ParticipantId::new();
    orch.join_session(
        sid.clone(),
        pid.clone(),
        ParticipantKind::Human,
        ParticipantRole::Customer,
    )
    .await
    .expect("join_session");

    match next_event(&mut events).await {
        Event::ParticipantJoined {
            session_id,
            participant_id,
            ..
        } => {
            assert_eq!(session_id, sid);
            assert_eq!(participant_id, pid);
        }
        other => panic!("expected ParticipantJoined, got {other:?}"),
    }

    let session = orch.session(&sid).expect("session tracked");
    let s = session.read().unwrap();
    assert_eq!(s.state, SessionState::Active);
    assert!(s.participants.contains(&pid));

    // Conversation should have gained a matching Participant entry.
    let conv = orch.conversation(&cid).unwrap();
    let c = conv.read().unwrap();
    assert!(c.participants.iter().any(|p| p.id == pid));
}

#[tokio::test]
async fn leave_session_emits_participant_left_and_sets_left_at() {
    let orch = Orchestrator::new(Config::default());
    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let sid = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("start_session");
    let pid = ParticipantId::new();
    orch.join_session(
        sid.clone(),
        pid.clone(),
        ParticipantKind::Human,
        ParticipantRole::Customer,
    )
    .await
    .expect("join_session");

    let mut events = orch.subscribe_events();
    orch.leave_session(sid.clone(), pid.clone())
        .await
        .expect("leave_session");

    match next_event(&mut events).await {
        Event::ParticipantLeft {
            session_id,
            participant_id,
            ..
        } => {
            assert_eq!(session_id, sid);
            assert_eq!(participant_id, pid);
        }
        other => panic!("expected ParticipantLeft, got {other:?}"),
    }

    let conv = orch.conversation(&cid).unwrap();
    let c = conv.read().unwrap();
    let p = c
        .participants
        .iter()
        .find(|p| p.id == pid)
        .expect("participant present");
    assert!(p.left_at.is_some(), "left_at populated after leave_session");
}

#[tokio::test]
async fn join_rejects_on_ended_session() {
    let orch = Orchestrator::new(Config::default());
    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let sid = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("start_session");
    orch.end_session(sid.clone(), EndReason::Normal)
        .await
        .expect("end_session");
    match orch
        .join_session(
            sid,
            ParticipantId::new(),
            ParticipantKind::Human,
            ParticipantRole::Customer,
        )
        .await
    {
        Err(RvoipError::InvalidState(_)) => {}
        other => panic!("expected InvalidState, got {other:?}"),
    }
}

#[tokio::test]
async fn end_session_is_idempotent() {
    let orch = Orchestrator::new(Config::default());
    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let sid = orch
        .start_session(cid, SessionMedium::Voice, vec![])
        .await
        .expect("start_session");
    orch.end_session(sid.clone(), EndReason::Normal)
        .await
        .expect("first end");
    orch.end_session(sid, EndReason::Normal)
        .await
        .expect("second end is no-op");
}

#[tokio::test]
async fn end_session_emits_session_ended_and_clears_reverse_index() {
    let orch = Orchestrator::new(Config::default());
    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let sid = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("start_session");

    let mut events = orch.subscribe_events();
    orch.end_session(sid.clone(), EndReason::Normal)
        .await
        .expect("end_session");

    match next_event(&mut events).await {
        Event::SessionEnded { session_id, .. } => {
            assert_eq!(session_id, sid);
        }
        other => panic!("expected SessionEnded, got {other:?}"),
    }

    let session = orch.session(&sid).expect("session row retained");
    let s = session.read().unwrap();
    assert_eq!(s.state, SessionState::Ended);
    assert!(s.ended_at.is_some());
    assert!(matches!(s.end_reason, Some(EndReason::Normal)));
}

#[tokio::test]
async fn inbound_accept_binds_connection_to_session_and_drives_active() {
    // P1.8 — InboundAction::Accept inserts a ConnectionRef into the
    // target Session's connections map and bumps Initiating → Active.
    let orch = Orchestrator::new(Config::default());
    let (adapter, inbound_tx) = StubAdapter::new();
    orch.register(adapter).expect("register");

    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let sid = orch
        .start_session(cid, SessionMedium::Voice, vec![])
        .await
        .expect("start_session");
    let pid = ParticipantId::new();
    let connid = ConnectionId::new();

    // Drive an inbound connection through the adapter's event stream so
    // the orchestrator tracks it.
    inbound_tx
        .send(AdapterEvent::InboundConnection {
            connection: make_inbound_connection(&connid),
        })
        .await
        .expect("emit InboundConnection");

    // Wait for the orchestrator to register the connection (the event
    // loop is async). Poll up to 500ms.
    for _ in 0..50 {
        if orch
            .adapter(Transport::Sip)
            .ok()
            .and_then(|_| Some(()))
            .is_some()
            && orch
                .conversation(&rvoip_core::ids::ConversationId::new())
                .is_none()
        {
            // sentinel, just buy time
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        if orch.session(&sid).is_some() {
            break;
        }
    }
    // Wait for InboundConnection event ingest.
    tokio::time::sleep(Duration::from_millis(50)).await;

    orch.route_inbound_connection(
        connid.clone(),
        InboundAction::Accept {
            session_id: sid.clone(),
            participant_id: pid.clone(),
        },
    )
    .await
    .expect("accept");

    // Reverse index populated.
    assert_eq!(orch.session_of(&connid), Some(sid.clone()));
    // Session has the connection + transitioned to Active.
    let session = orch.session(&sid).unwrap();
    let s = session.read().unwrap();
    assert_eq!(s.state, SessionState::Active);
    assert!(s.connections.contains_key(&connid));
    assert_eq!(s.connections[&connid].participant_id, pid);
}

#[tokio::test]
async fn adapter_ended_auto_ends_session_when_last_connection_leaves() {
    // P1.10 — when the last Connection bound to an Active Session
    // ends, the orchestrator auto-transitions the Session to Ended and
    // emits SessionEnded.
    let orch = Orchestrator::new(Config::default());
    let (adapter, inbound_tx) = StubAdapter::new();
    orch.register(adapter).expect("register");

    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let sid = orch
        .start_session(cid, SessionMedium::Voice, vec![])
        .await
        .expect("start_session");
    let connid = ConnectionId::new();
    inbound_tx
        .send(AdapterEvent::InboundConnection {
            connection: make_inbound_connection(&connid),
        })
        .await
        .expect("emit InboundConnection");
    tokio::time::sleep(Duration::from_millis(50)).await;

    orch.route_inbound_connection(
        connid.clone(),
        InboundAction::Accept {
            session_id: sid.clone(),
            participant_id: ParticipantId::new(),
        },
    )
    .await
    .expect("accept");

    let mut events = orch.subscribe_events();

    // Emit Ended for the only bound Connection.
    inbound_tx
        .send(AdapterEvent::Ended {
            connection_id: connid.clone(),
            reason: EndReason::Normal,
        })
        .await
        .expect("emit Ended");

    // We expect ConnectionEnded + SessionEnded, in either order
    // depending on which spawned task runs first.
    let mut saw_conn_ended = false;
    let mut saw_sess_ended = false;
    while !(saw_conn_ended && saw_sess_ended) {
        match next_event(&mut events).await {
            Event::ConnectionEnded { connection_id, .. } => {
                assert_eq!(connection_id, connid);
                saw_conn_ended = true;
            }
            Event::SessionEnded { session_id, .. } => {
                assert_eq!(session_id, sid);
                saw_sess_ended = true;
            }
            // The automatic end finalizes the Session's vCon, as
            // `end_session` does.
            Event::VconReady { session_id, .. } => assert_eq!(session_id, sid),
            other => panic!("unexpected event during auto-end: {other:?}"),
        }
    }
    assert!(saw_conn_ended && saw_sess_ended);

    // Reverse index cleared.
    assert_eq!(orch.session_of(&connid), None);
}

// ----------------------------------------------------------------------
// Bounded Session shutdown (`end_session_bounded`)
// ----------------------------------------------------------------------

/// Track an inbound Connection on the stub adapter and accept it into `sid`.
async fn accept_inbound(
    orch: &Orchestrator,
    inbound_tx: &mpsc::Sender<AdapterEvent>,
    sid: &SessionId,
) -> RvResult<ConnectionId> {
    let connid = ConnectionId::new();
    inbound_tx
        .send(AdapterEvent::InboundConnection {
            connection: make_inbound_connection(&connid),
        })
        .await
        .expect("emit InboundConnection");
    let mut last = Err(RvoipError::InvalidState("inbound connection not tracked"));
    for _ in 0..100 {
        last = orch
            .route_inbound_connection(
                connid.clone(),
                InboundAction::Accept {
                    session_id: sid.clone(),
                    participant_id: ParticipantId::new(),
                },
            )
            .await;
        if !matches!(last, Err(RvoipError::ConnectionNotFound(_))) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    last.map(|_| connid)
}

async fn session_with_stub_config(
    config: Config,
) -> (
    Arc<Orchestrator>,
    Arc<StubAdapter>,
    mpsc::Sender<AdapterEvent>,
    SessionId,
) {
    let orch = Orchestrator::new(config);
    let (adapter, inbound_tx) = StubAdapter::new();
    orch.register(adapter.clone()).expect("register");
    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let sid = orch
        .start_session(cid, SessionMedium::Voice, vec![])
        .await
        .expect("start_session");
    (orch, adapter, inbound_tx, sid)
}

async fn session_with_stub() -> (
    Arc<Orchestrator>,
    Arc<StubAdapter>,
    mpsc::Sender<AdapterEvent>,
    SessionId,
) {
    session_with_stub_config(Config::default()).await
}

#[tokio::test]
async fn bounded_shutdown_ends_every_connection_then_finalizes() {
    let (orch, adapter, inbound_tx, sid) = session_with_stub().await;
    let a = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept a");
    let b = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept b");
    let mut events = orch.subscribe_events();

    let report = orch
        .end_session_bounded(sid.clone(), EndReason::Normal, Duration::from_secs(1))
        .await
        .expect("bounded shutdown");

    assert!(report.finalized);
    assert!(report.all_connections_ended(), "{report:?}");
    let mut ended: Vec<_> = report
        .connections
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    ended.sort_by_key(|id| id.to_string());
    let mut expected = vec![a, b];
    expected.sort_by_key(|id| id.to_string());
    assert_eq!(ended, expected);
    assert_eq!(adapter.end_calls.load(Ordering::SeqCst), 2);
    let session = orch.session(&sid).unwrap();
    assert_eq!(session.read().unwrap().state, SessionState::Ended);
    loop {
        if let Event::SessionEnded { session_id, .. } = next_event(&mut events).await {
            assert_eq!(session_id, sid);
            break;
        }
    }

    // A second call is a no-op on an ended Session.
    let again = orch
        .end_session_bounded(sid, EndReason::Normal, Duration::from_secs(1))
        .await
        .unwrap();
    assert!(!again.finalized);
    assert!(again.connections.is_empty());
}

#[tokio::test]
async fn bounded_shutdown_reports_hung_adapter_and_refuses_joins_meanwhile() {
    let (orch, adapter, inbound_tx, sid) = session_with_stub().await;
    let healthy = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept");
    let hung = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept");
    adapter.hang_end.lock().unwrap().push(hung.clone());
    let mut events = orch.subscribe_events();

    let shutdown = tokio::spawn({
        let orch = Arc::clone(&orch);
        let sid = sid.clone();
        async move {
            orch.end_session_bounded(sid, EndReason::Normal, Duration::from_millis(300))
                .await
        }
    });
    // Wait until the shutdown has begun.
    for _ in 0..100 {
        if orch.session(&sid).unwrap().read().unwrap().state == SessionState::Ending {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        orch.session(&sid).unwrap().read().unwrap().state,
        SessionState::Ending
    );

    // A Connection or Participant joining during shutdown is refused.
    assert!(matches!(
        accept_inbound(&orch, &inbound_tx, &sid).await,
        Err(RvoipError::InvalidState(_))
    ));
    assert!(orch
        .join_session(
            sid.clone(),
            ParticipantId::new(),
            ParticipantKind::Human,
            ParticipantRole::Customer,
        )
        .await
        .is_err());

    let report = tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .expect("shutdown stays bounded")
        .unwrap()
        .expect("bounded shutdown");
    assert!(
        report.finalized,
        "the Session is finalized despite the hung adapter"
    );
    let outcome = |id: &ConnectionId| {
        report
            .connections
            .iter()
            .find(|(c, _)| c == id)
            .map(|(_, o)| o.clone())
            .expect("member reported")
    };
    assert_eq!(outcome(&healthy), ConnectionShutdownOutcome::Ended);
    assert_eq!(outcome(&hung), ConnectionShutdownOutcome::TimedOut);
    assert_eq!(report.timed_out().collect::<Vec<_>>(), vec![&hung]);
    assert_eq!(
        orch.session(&sid).unwrap().read().unwrap().state,
        SessionState::Ended
    );
    loop {
        if let Event::SessionEnded { session_id, .. } = next_event(&mut events).await {
            assert_eq!(session_id, sid);
            break;
        }
    }
}

#[tokio::test]
async fn end_session_keep_connections_leaves_connections_to_the_caller() {
    let (orch, adapter, inbound_tx, sid) = session_with_stub().await;
    accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept");
    orch.end_session_keep_connections(sid.clone(), EndReason::Normal)
        .await
        .expect("end_session_keep_connections");
    assert_eq!(
        adapter.end_calls.load(Ordering::SeqCst),
        0,
        "end_session_keep_connections does not end transport Connections"
    );
    assert_eq!(
        orch.session(&sid).unwrap().read().unwrap().state,
        SessionState::Ended
    );
}

#[tokio::test]
async fn bounded_shutdown_on_an_ending_session_finalizes_it() {
    let (orch, adapter, inbound_tx, sid) = session_with_stub().await;
    let hung = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept");
    adapter.hang_end.lock().unwrap().push(hung);

    let first = tokio::spawn({
        let orch = Arc::clone(&orch);
        let sid = sid.clone();
        async move {
            orch.end_session_bounded(sid, EndReason::Normal, Duration::from_millis(500))
                .await
        }
    });
    for _ in 0..100 {
        if orch.session(&sid).unwrap().read().unwrap().state == SessionState::Ending {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // A second shutdown waits for the first only as long as its own limit,
    // then finalizes.
    let second = orch
        .end_session_bounded(sid.clone(), EndReason::Normal, Duration::from_millis(10))
        .await
        .expect("second shutdown");
    assert!(second.finalized);
    assert!(second.connections.is_empty());
    assert_eq!(
        orch.session(&sid).unwrap().read().unwrap().state,
        SessionState::Ended
    );
    let first = first.await.unwrap().expect("first shutdown");
    assert!(!first.finalized, "the Session is finalized exactly once");
}

#[tokio::test]
async fn dropping_a_bounded_shutdown_still_finalizes_the_session() {
    let (orch, adapter, inbound_tx, sid) = session_with_stub().await;
    let hung = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept");
    adapter.hang_end.lock().unwrap().push(hung);
    let mut events = orch.subscribe_events();

    // The caller gives up long before the per-Connection bound.
    let abandoned = tokio::time::timeout(
        Duration::from_millis(50),
        orch.end_session_bounded(sid.clone(), EndReason::Normal, Duration::from_secs(30)),
    )
    .await;
    assert!(abandoned.is_err(), "the shutdown was still waiting");

    assert_eq!(
        orch.session(&sid).unwrap().read().unwrap().state,
        SessionState::Ended,
        "a dropped shutdown never leaves the Session Ending"
    );
    loop {
        if let Event::SessionEnded { session_id, .. } = next_event(&mut events).await {
            assert_eq!(session_id, sid);
            break;
        }
    }
}

// ----------------------------------------------------------------------
// Process drain (`drain_sessions`)
// ----------------------------------------------------------------------

#[tokio::test]
async fn drain_sessions_ends_every_session_and_returns_every_quota_slot() {
    let orch = Orchestrator::new(Config::default());
    let (adapter, inbound_tx) = StubAdapter::new();
    orch.register(adapter.clone()).expect("register");
    let tenant = TenantId::new();
    orch.set_tenant_quotas(
        tenant.clone(),
        rvoip_core::config::TenantQuotas::default().with_max_concurrent_sessions(4),
    )
    .unwrap();
    let cid = orch
        .open_conversation(
            tenant.clone(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let call = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .unwrap();
    let stuck = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .unwrap();
    let idle = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .unwrap();
    accept_inbound(&orch, &inbound_tx, &call)
        .await
        .expect("accept");
    let hung = accept_inbound(&orch, &inbound_tx, &stuck)
        .await
        .expect("accept");
    adapter.hang_end.lock().unwrap().push(hung.clone());
    assert_eq!(orch.tenant_quota_usage(&tenant).sessions.in_use, 3);

    let report = tokio::time::timeout(
        Duration::from_secs(5),
        orch.drain_sessions(Duration::from_millis(800)),
    )
    .await
    .expect("drain stays bounded");

    assert!(report.completed(), "{report:?}");
    assert_eq!(report.sessions.len(), 3, "{report:?}");
    assert!(report.sessions_forced.is_empty());
    let stuck_report = report
        .sessions
        .iter()
        .find(|r| r.session_id == stuck)
        .expect("stuck session reported");
    assert_eq!(stuck_report.timed_out().collect::<Vec<_>>(), vec![&hung]);
    for sid in [&call, &stuck, &idle] {
        assert_eq!(
            orch.session(sid).unwrap().read().unwrap().state,
            SessionState::Ended
        );
    }
    let usage = orch.tenant_quota_usage(&tenant);
    assert_eq!(usage.sessions.in_use, 0);
    assert_eq!(usage.recordings.in_use, 0);
    assert_eq!(usage.ai_sessions.in_use, 0);
    assert!(report.tenants_in_use.is_empty());

    // Draining is terminal for new Sessions.
    assert!(matches!(
        orch.start_session(cid, SessionMedium::Voice, vec![]).await,
        Err(RvoipError::InvalidState(_))
    ));
}

#[tokio::test]
async fn a_drain_that_runs_out_of_budget_lists_the_aborted_shutdowns_as_forced() {
    let orch = Orchestrator::new(Config::default());
    let (adapter, inbound_tx) = StubAdapter::new();
    orch.register(adapter.clone()).expect("register");
    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let stuck = orch
        .start_session(cid.clone(), SessionMedium::Voice, vec![])
        .await
        .unwrap();
    let hung = accept_inbound(&orch, &inbound_tx, &stuck)
        .await
        .expect("accept");
    adapter.hang_end.lock().unwrap().push(hung);

    // No budget: the bounded shutdown is aborted before it can return.
    let report = orch.drain_sessions(Duration::ZERO).await;

    assert!(!report.completed(), "{report:?}");
    assert_eq!(report.sessions_forced, vec![stuck.clone()], "{report:?}");
    assert!(report.sessions.is_empty(), "{report:?}");
    assert_eq!(
        orch.session(&stuck).unwrap().read().unwrap().state,
        SessionState::Ended
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn start_session_racing_a_drain_never_leaves_a_live_session() {
    let orch = Orchestrator::new(Config::default());
    let cid = orch
        .open_conversation(
            TenantId::new(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open");
    let starts: Vec<_> = (0..64)
        .map(|_| {
            let orch = orch.clone();
            let cid = cid.clone();
            tokio::spawn(async move { orch.start_session(cid, SessionMedium::Voice, vec![]).await })
        })
        .collect();
    let _ = orch.drain_sessions(Duration::from_millis(200)).await;
    for start in starts {
        if let Ok(sid) = start.await.unwrap() {
            assert_ne!(
                orch.session(&sid).unwrap().read().unwrap().state,
                SessionState::Initiating,
                "a Session admitted before the drain was ended by it"
            );
        }
    }
}

// ----------------------------------------------------------------------
// Session grace window (`Config::session_grace_period`)
// ----------------------------------------------------------------------

async fn hang_up(inbound_tx: &mpsc::Sender<AdapterEvent>, connection_id: &ConnectionId) {
    inbound_tx
        .send(AdapterEvent::Ended {
            connection_id: connection_id.clone(),
            reason: EndReason::Normal,
        })
        .await
        .expect("emit Ended");
}

/// Wait for the first event `pick` accepts, failing on any event `forbid`
/// matches first.
async fn wait_for<T>(
    events: &mut Receiver<Event>,
    mut pick: impl FnMut(&Event) -> Option<T>,
    forbid: impl Fn(&Event) -> bool,
) -> T {
    loop {
        let event = next_event(events).await;
        assert!(!forbid(&event), "unexpected event: {event:?}");
        if let Some(found) = pick(&event) {
            return found;
        }
    }
}

fn is_grace(event: &Event) -> bool {
    matches!(
        event,
        Event::SessionGraceStarted { .. }
            | Event::SessionGraceRejoined { .. }
            | Event::SessionGraceExpired { .. }
    )
}

#[tokio::test]
async fn without_a_grace_period_the_last_leg_still_ends_the_session() {
    let (orch, _adapter, inbound_tx, sid) = session_with_stub().await;
    let leg = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept");
    let mut events = orch.subscribe_events();
    hang_up(&inbound_tx, &leg).await;
    wait_for(
        &mut events,
        |e| matches!(e, Event::SessionEnded { session_id, .. } if *session_id == sid).then_some(()),
        is_grace,
    )
    .await;
    assert!(!orch.session_in_grace(&sid));
    assert_eq!(
        orch.session(&sid).unwrap().read().unwrap().state,
        SessionState::Ended
    );
}

#[tokio::test]
async fn grace_window_expires_and_ends_the_session() {
    let (orch, _adapter, inbound_tx, sid) = session_with_stub_config(
        Config::default().with_session_grace_period(Duration::from_millis(200)),
    )
    .await;
    let leg = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept");
    let mut events = orch.subscribe_events();
    hang_up(&inbound_tx, &leg).await;

    let expires_at = wait_for(
        &mut events,
        |e| match e {
            Event::SessionGraceStarted {
                session_id,
                expires_at,
                at,
            } if *session_id == sid => Some((*expires_at, *at)),
            _ => None,
        },
        |e| matches!(e, Event::SessionEnded { .. }),
    )
    .await;
    assert!(expires_at.0 > expires_at.1);
    assert!(orch.session_in_grace(&sid));
    assert_eq!(
        orch.session(&sid).unwrap().read().unwrap().state,
        SessionState::Active,
        "the Session outlives its last Connection during the window"
    );

    wait_for(
        &mut events,
        |e| {
            matches!(e, Event::SessionGraceExpired { session_id, .. } if *session_id == sid)
                .then_some(())
        },
        |e| matches!(e, Event::SessionEnded { .. }),
    )
    .await;
    wait_for(
        &mut events,
        |e| matches!(e, Event::SessionEnded { session_id, .. } if *session_id == sid).then_some(()),
        |_| false,
    )
    .await;
    assert!(!orch.session_in_grace(&sid));
    assert_eq!(
        orch.session(&sid).unwrap().read().unwrap().state,
        SessionState::Ended
    );
}

#[tokio::test]
async fn a_connection_rejoining_during_grace_resumes_the_session() {
    let (orch, _adapter, inbound_tx, sid) = session_with_stub_config(
        Config::default().with_session_grace_period(Duration::from_millis(300)),
    )
    .await;
    let leg = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept");
    let mut events = orch.subscribe_events();
    hang_up(&inbound_tx, &leg).await;
    wait_for(
        &mut events,
        |e| matches!(e, Event::SessionGraceStarted { .. }).then_some(()),
        |_| false,
    )
    .await;

    let rejoined = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("rejoin during grace");
    let connection = wait_for(
        &mut events,
        |e| match e {
            Event::SessionGraceRejoined {
                session_id,
                connection_id,
                ..
            } if *session_id == sid => Some(connection_id.clone()),
            _ => None,
        },
        |e| {
            matches!(
                e,
                Event::SessionGraceExpired { .. } | Event::SessionEnded { .. }
            )
        },
    )
    .await;
    assert_eq!(connection, rejoined);
    assert!(!orch.session_in_grace(&sid));

    // The original window's timer fires and finds nothing to end.
    tokio::time::sleep(Duration::from_millis(500)).await;
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(
                event,
                Event::SessionGraceExpired { .. } | Event::SessionEnded { .. }
            ),
            "the resumed Session must not end: {event:?}"
        );
    }
    let session = orch.session(&sid).unwrap();
    assert_eq!(session.read().unwrap().state, SessionState::Active);
    assert!(session.read().unwrap().connections.contains_key(&rejoined));
}

#[tokio::test]
async fn ending_a_session_during_grace_closes_the_window() {
    let (orch, _adapter, inbound_tx, sid) = session_with_stub_config(
        Config::default().with_session_grace_period(Duration::from_millis(200)),
    )
    .await;
    let leg = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept");
    let mut events = orch.subscribe_events();
    hang_up(&inbound_tx, &leg).await;
    wait_for(
        &mut events,
        |e| matches!(e, Event::SessionGraceStarted { .. }).then_some(()),
        |_| false,
    )
    .await;
    orch.end_session(sid.clone(), EndReason::Normal)
        .await
        .unwrap();
    assert!(!orch.session_in_grace(&sid));
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut ended = 0;
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, Event::SessionGraceExpired { .. }),
            "an ended Session's window does not expire"
        );
        if matches!(event, Event::SessionEnded { .. }) {
            ended += 1;
        }
    }
    assert_eq!(ended, 1, "the Session ends exactly once");
}

#[tokio::test]
async fn an_unbounded_grace_period_does_not_overflow() {
    let (orch, _adapter, inbound_tx, sid) =
        session_with_stub_config(Config::default().with_session_grace_period(Duration::MAX)).await;
    let leg = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept");
    let mut events = orch.subscribe_events();
    hang_up(&inbound_tx, &leg).await;
    let expires_at = wait_for(
        &mut events,
        |e| match e {
            Event::SessionGraceStarted {
                session_id,
                expires_at,
                ..
            } if *session_id == sid => Some(*expires_at),
            _ => None,
        },
        |e| matches!(e, Event::SessionEnded { .. }),
    )
    .await;
    assert_eq!(expires_at, chrono::DateTime::<Utc>::MAX_UTC);
    assert!(orch.session_in_grace(&sid));
    // An explicit end still closes the window.
    orch.end_session(sid.clone(), EndReason::Normal)
        .await
        .unwrap();
    assert!(!orch.session_in_grace(&sid));
}

#[tokio::test]
async fn closing_a_grace_window_cancels_its_timer() {
    let (orch, _adapter, inbound_tx, sid) =
        session_with_stub_config(Config::default().with_session_grace_period(Duration::MAX)).await;
    let mut events = orch.subscribe_events();
    let metrics = tokio::runtime::Handle::current().metrics();
    let mut leg = accept_inbound(&orch, &inbound_tx, &sid)
        .await
        .expect("accept");
    let cycle = |leg: ConnectionId| {
        let orch = orch.clone();
        let inbound_tx = inbound_tx.clone();
        let sid = sid.clone();
        async move {
            hang_up(&inbound_tx, &leg).await;
            while !orch.session_in_grace(&sid) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            let next = accept_inbound(&orch, &inbound_tx, &sid)
                .await
                .expect("rejoin during grace");
            assert!(!orch.session_in_grace(&sid));
            next
        }
    };
    leg = cycle(leg).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let baseline = metrics.num_alive_tasks();
    for _ in 0..20 {
        leg = cycle(leg).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let after = metrics.num_alive_tasks();
    assert!(
        after <= baseline + 3,
        "each leave/rejoin left a grace timer behind: {baseline} -> {after} tasks"
    );

    // An end during a window cancels its timer too.
    hang_up(&inbound_tx, &leg).await;
    while !orch.session_in_grace(&sid) {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    orch.end_session(sid.clone(), EndReason::Normal)
        .await
        .expect("end");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(metrics.num_alive_tasks() <= baseline + 3);
    while events.try_recv().is_ok() {}
}
