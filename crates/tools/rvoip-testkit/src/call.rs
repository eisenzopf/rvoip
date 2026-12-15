use crate::{FakeConnectionAdapter, FakeMediaStream};
use chrono::Utc;
use rvoip_core::adapter::AdapterEvent;
use rvoip_core::capability::{CapabilityDescriptor, NegotiatedCodecs};
use rvoip_core::commands::InboundAction;
use rvoip_core::config::{Config, TenantQuotas};
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::ids::{ConnectionId, ConversationId, ParticipantId, SessionId, TenantId};
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::session::SessionMedium;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// How long [`accepted_inbound_call`] waits for the orchestrator to publish
/// the inbound Connection.
const ROUTE_DEADLINE: Duration = Duration::from_secs(2);

/// One accepted inbound Connection in a voice Session of a fresh tenant,
/// served by a [`FakeConnectionAdapter`] with one [`FakeMediaStream`].
#[non_exhaustive]
pub struct AcceptedCall {
    /// The orchestrator the call runs through.
    pub orch: Arc<Orchestrator>,
    /// The adapter serving the Connection.
    pub adapter: Arc<FakeConnectionAdapter>,
    /// The Connection's only media stream.
    pub stream: Arc<FakeMediaStream>,
    /// The adapter's event sender. Dropping the call ends the event stream.
    pub events: mpsc::Sender<AdapterEvent>,
    /// The tenant created for this call.
    pub tenant: TenantId,
    /// The Conversation holding the Session.
    pub conversation_id: ConversationId,
    /// The voice Session the Connection was accepted into.
    pub session_id: SessionId,
    /// The accepted inbound Connection.
    pub connection_id: ConnectionId,
    /// The Participant the Connection belongs to.
    pub caller: ParticipantId,
}

impl fmt::Debug for AcceptedCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AcceptedCall")
            .field("adapter", &self.adapter)
            .field("stream", &self.stream)
            .field("session_id", &self.session_id)
            .field("connection_id", &self.connection_id)
            .finish_non_exhaustive()
    }
}

/// Build an orchestrator with a default [`Config`], register a fake SIP
/// adapter with one inbound PCMU stream, open a Conversation and voice Session
/// for a fresh tenant (with `quotas`, when given), and accept one inbound
/// Connection into it.
///
/// # Panics
///
/// When the orchestrator rejects a step, or does not route the inbound
/// Connection within two seconds.
pub async fn accepted_inbound_call(quotas: Option<TenantQuotas>) -> AcceptedCall {
    let orch = Orchestrator::new(Config::default());
    let stream = Arc::new(FakeMediaStream::pcmu());
    let (adapter, events) = FakeConnectionAdapter::builder()
        .stream(stream.clone())
        .build();
    let adapter = Arc::new(adapter);
    orch.register(adapter.clone())
        .expect("register fake adapter");
    let tenant = TenantId::new();
    if let Some(quotas) = quotas {
        orch.set_tenant_quotas(tenant.clone(), quotas)
            .expect("set tenant quotas");
    }
    let conversation_id = orch
        .open_conversation(
            tenant.clone(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .expect("open conversation");
    let session_id = orch
        .start_session(conversation_id.clone(), SessionMedium::Voice, vec![])
        .await
        .expect("start session");
    let caller = ParticipantId::new();
    let connection_id = ConnectionId::new();
    events
        .send(AdapterEvent::InboundConnection {
            connection: Connection {
                id: connection_id.clone(),
                session_id: session_id.clone(),
                participant_id: caller.clone(),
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
            },
        })
        .await
        .expect("send inbound connection");
    // The adapter event loop publishes the Connection asynchronously.
    let deadline = tokio::time::Instant::now() + ROUTE_DEADLINE;
    loop {
        match orch
            .route_inbound_connection(
                connection_id.clone(),
                InboundAction::Accept {
                    session_id: session_id.clone(),
                    participant_id: caller.clone(),
                },
            )
            .await
        {
            Ok(()) => break,
            Err(error) if tokio::time::Instant::now() >= deadline => {
                panic!("inbound Connection never routed: {error:?}")
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    AcceptedCall {
        orch,
        adapter,
        stream,
        events,
        tenant,
        conversation_id,
        session_id,
        connection_id,
        caller,
    }
}
