//! A peer's `conversation.close` hangs up the Conversation's calls without
//! stopping the event loop that serves the peer, and is answered in time.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use rvoip_auth_core::AuthenticatedPrincipal;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionAdapter, ConnectionHandle, EndReason, OriginateRequest,
    RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, NegotiatedCodecs};
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::conversation::ConversationState;
use rvoip_core::error::Result;
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::{ConnectionId, ConversationId, ParticipantId, SessionId};
use rvoip_core::message::Message;
use rvoip_core::session::{SessionMedium, SessionState};
use rvoip_core::stream::MediaStream;
use rvoip_core::{Config, Orchestrator};
use rvoip_uctp::conversation_ops::{consume_conversation_event, ConversationRequester};
use rvoip_uctp::payloads::conversation::ConversationPolicy as WirePolicy;
use rvoip_uctp::state::{ConversationClosedReply, UctpSessionEvent, SIGNALING_SEND_TIMEOUT};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

/// Places calls whose hang-up is never confirmed when `stuck`.
struct Phone {
    stuck: bool,
    ended: Mutex<Vec<ConnectionId>>,
    events: Mutex<Option<mpsc::Receiver<AdapterEvent>>>,
    _sender: mpsc::Sender<AdapterEvent>,
}

impl Phone {
    fn new(stuck: bool) -> Arc<Self> {
        let (sender, events) = mpsc::channel(8);
        Arc::new(Self {
            stuck,
            ended: Mutex::default(),
            events: Mutex::new(Some(events)),
            _sender: sender,
        })
    }
}

#[async_trait]
impl ConnectionAdapter for Phone {
    fn transport(&self) -> Transport {
        Transport::Sip
    }
    fn kind(&self) -> AdapterKind {
        AdapterKind::Interop
    }
    async fn originate(&self, request: OriginateRequest) -> Result<ConnectionHandle> {
        Ok(ConnectionHandle::new(Connection {
            id: ConnectionId::new(),
            session_id: request.session_id,
            participant_id: request.participant_id,
            transport: Transport::Sip,
            direction: Direction::Outbound,
            state: ConnectionState::Connecting,
            capabilities: CapabilityDescriptor::default(),
            negotiated_codecs: NegotiatedCodecs::default(),
            streams: vec![],
            messaging_enabled: false,
            transport_handle: TransportHandle(Arc::new(())),
            opened_at: Utc::now(),
            closed_at: None,
        }))
    }
    async fn accept(&self, _: ConnectionId) -> Result<()> {
        Ok(())
    }
    async fn reject(&self, _: ConnectionId, _: RejectReason) -> Result<()> {
        Ok(())
    }
    async fn end(&self, id: ConnectionId, _: EndReason) -> Result<()> {
        self.ended.lock().unwrap().push(id);
        if self.stuck {
            std::future::pending::<()>().await;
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
        self.events.lock().unwrap().take().expect("one consumer")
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

/// The peer that opens the Conversation and closes it.
fn peer() -> AuthenticatedPrincipal {
    let mut principal = AuthenticatedPrincipal::anonymous();
    principal.subject = format!("peer-{}", ConnectionId::new());
    principal.tenant = Some("tenant-a".into());
    principal
}

fn as_peer(principal: &AuthenticatedPrincipal) -> ConversationRequester<'_> {
    ConversationRequester::new(Some(principal))
}

/// A Conversation the peer opened, with two one-call Sessions.
async fn conversation_with_calls(
    phone: &Arc<Phone>,
    config: Config,
    principal: &AuthenticatedPrincipal,
) -> (Arc<Orchestrator>, ConversationId, Vec<SessionId>) {
    let core = Orchestrator::new(config);
    core.register(phone.clone()).expect("register");
    let (reply, opened) = oneshot::channel();
    let create = UctpSessionEvent::ConversationCreate {
        env_id: "env_create".into(),
        cid: None,
        tenant_id: String::new(),
        policy: WirePolicy::Persistent,
        idle_close_secs: None,
        metadata: serde_json::Value::Null,
        initial_participants: Vec::new(),
        reply,
    };
    assert!(
        consume_conversation_event(Some(&core), as_peer(principal), create)
            .await
            .is_none()
    );
    let opened = opened.await.expect("answered").expect("opened");
    let conversation = ConversationId::from_string(opened.cid);
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let session = core
            .start_session(conversation.clone(), SessionMedium::Voice, vec![])
            .await
            .expect("start");
        core.originate_connection(
            OriginateRequest::new(
                session.clone(),
                ParticipantId::new(),
                "sip:callee@example.invalid",
                Direction::Outbound,
                CapabilityDescriptor::default(),
            )
            .with_transport(Transport::Sip),
        )
        .await
        .expect("dial");
        sessions.push(session);
    }
    (core, conversation, sessions)
}

type CloseReply =
    oneshot::Receiver<std::result::Result<ConversationClosedReply, rvoip_uctp::UctpError>>;

fn close(conversation: &ConversationId) -> (UctpSessionEvent, CloseReply) {
    let (reply, response) = oneshot::channel();
    let event = UctpSessionEvent::ConversationClose {
        env_id: "env_close".into(),
        cid: Some(conversation.to_string()),
        reason_code: None,
        reason: None,
        reply,
    };
    (event, response)
}

fn is_closed(core: &Orchestrator, conversation: &ConversationId) -> bool {
    let handle = core.conversation(conversation).expect("kept");
    let state = handle.read().unwrap().state;
    state == ConversationState::Closed
}

#[tokio::test(start_paused = true)]
async fn a_close_waiting_for_a_call_keeps_the_peers_events_flowing() {
    let phone = Phone::new(true);
    let principal = peer();
    let (core, conversation, sessions) =
        conversation_with_calls(&phone, Config::default(), &principal).await;
    let started = Instant::now();
    let (event, mut closed) = close(&conversation);
    assert!(
        consume_conversation_event(Some(&core), as_peer(&principal), event)
            .await
            .is_none()
    );

    // The next event is served while the calls are still being hung up.
    let (reply, listed) = oneshot::channel();
    let list = UctpSessionEvent::ConversationList {
        env_id: "env_list".into(),
        filter: serde_json::Value::Null,
        cursor: None,
        limit: None,
        reply,
    };
    assert!(
        consume_conversation_event(Some(&core), as_peer(&principal), list)
            .await
            .is_none()
    );
    listed.await.expect("answered").expect("listed");
    assert!(closed.try_recv().is_err(), "not closed yet");
    assert!(!is_closed(&core, &conversation));
    assert!(started.elapsed() < Duration::from_millis(100));

    let reply = closed.await.expect("answered").expect("closed");
    assert!(
        started.elapsed() < SIGNALING_SEND_TIMEOUT,
        "before the peer is told it timed out"
    );
    assert_eq!(reply.cid, conversation.to_string());
    assert_eq!(reply.reason, "explicit-close");
    assert!(is_closed(&core, &conversation), "the reply is true");
    assert_eq!(phone.ended.lock().unwrap().len(), 2);
    for session in &sessions {
        let session = core.session(session).expect("kept");
        assert_eq!(session.read().unwrap().state, SessionState::Ended);
    }
}

#[tokio::test(start_paused = true)]
async fn a_close_hangs_up_calls_and_honours_a_shorter_limit() {
    // Prompt calls: no waiting at all.
    let phone = Phone::new(false);
    let principal = peer();
    let (core, conversation, _) =
        conversation_with_calls(&phone, Config::default(), &principal).await;
    let started = Instant::now();
    let (event, closed) = close(&conversation);
    consume_conversation_event(Some(&core), as_peer(&principal), event).await;
    closed.await.expect("answered").expect("closed");
    assert!(started.elapsed() < Duration::from_millis(100));
    assert_eq!(phone.ended.lock().unwrap().len(), 2);
    assert!(is_closed(&core, &conversation));

    let phone = Phone::new(true);
    let config = Config::default().with_session_end_timeout(Duration::from_millis(500));
    let (core, conversation, _) = conversation_with_calls(&phone, config, &principal).await;
    let started = Instant::now();
    let (event, closed) = close(&conversation);
    consume_conversation_event(Some(&core), as_peer(&principal), event).await;
    closed.await.expect("answered").expect("closed");
    assert!(started.elapsed() < Duration::from_secs(1));

    // An unknown Conversation is not found.
    let (event, closed) = close(&ConversationId::new());
    consume_conversation_event(Some(&core), as_peer(&principal), event).await;
    assert!(matches!(
        closed.await.expect("answered"),
        Err(rvoip_uctp::UctpError::NotFound(_))
    ));
}
