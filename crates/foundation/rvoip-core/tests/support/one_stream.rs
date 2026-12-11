//! A one-Connection, one-audio-stream adapter and the AI providers that stay
//! attached until detached, shared by the quota and AI Participant tests.

#![allow(dead_code)]

use chrono::Utc;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionAdapter, ConnectionHandle, EndReason, OriginateRequest,
    RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, CodecInfo, NegotiatedCodecs};
use rvoip_core::commands::InboundAction;
use rvoip_core::config::{Config, TenantQuotas};
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::conversation::ConversationPolicy;
use rvoip_core::error::{Result as RvResult, RvoipError};
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::{ConnectionId, ConversationId, ParticipantId, SessionId, StreamId, TenantId};
use rvoip_core::message::Message;
use rvoip_core::orchestrator::Orchestrator;
use rvoip_core::session::SessionMedium;
use rvoip_core::stream::{MediaFrame, MediaStream, QualitySnapshot, StreamKind};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

pub struct TestStream {
    id: StreamId,
    inbound_rx: Mutex<Option<mpsc::Receiver<MediaFrame>>>,
    _inbound_tx: mpsc::Sender<MediaFrame>,
    outbound_tx: mpsc::Sender<MediaFrame>,
    _outbound_rx: Mutex<Option<mpsc::Receiver<MediaFrame>>>,
}

#[async_trait::async_trait]
impl MediaStream for TestStream {
    fn id(&self) -> StreamId {
        self.id.clone()
    }
    fn kind(&self) -> StreamKind {
        StreamKind::Audio
    }
    fn codec(&self) -> CodecInfo {
        CodecInfo {
            name: "PCMU".into(),
            clock_rate_hz: 8_000,
            channels: 1,
            fmtp: None,
            payload_type: None,
        }
    }
    fn direction(&self) -> Direction {
        Direction::Inbound
    }
    fn frames_in(&self) -> mpsc::Receiver<MediaFrame> {
        self.inbound_rx
            .lock()
            .unwrap()
            .take()
            .expect("frames_in called twice")
    }
    fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
        self.outbound_tx.clone()
    }
    fn quality_snapshot(&self) -> QualitySnapshot {
        QualitySnapshot::default()
    }
    async fn close(self: Arc<Self>) -> RvResult<()> {
        Ok(())
    }
}

pub struct OneStreamAdapter {
    inbound: Mutex<Option<mpsc::Receiver<AdapterEvent>>>,
    stream: Arc<TestStream>,
}

#[async_trait::async_trait]
impl ConnectionAdapter for OneStreamAdapter {
    fn transport(&self) -> Transport {
        Transport::Sip
    }
    fn kind(&self) -> AdapterKind {
        AdapterKind::Interop
    }
    async fn originate(&self, _: OriginateRequest) -> RvResult<ConnectionHandle> {
        Err(RvoipError::NotImplemented("orig"))
    }
    async fn accept(&self, _: ConnectionId) -> RvResult<()> {
        Ok(())
    }
    async fn reject(&self, _: ConnectionId, _: RejectReason) -> RvResult<()> {
        Ok(())
    }
    async fn end(&self, _: ConnectionId, _: EndReason) -> RvResult<()> {
        Ok(())
    }
    async fn hold(&self, _: ConnectionId) -> RvResult<()> {
        Ok(())
    }
    async fn resume(&self, _: ConnectionId) -> RvResult<()> {
        Ok(())
    }
    async fn transfer(&self, _: ConnectionId, _: TransferTarget) -> RvResult<()> {
        Ok(())
    }
    async fn streams(&self, _: ConnectionId) -> RvResult<Vec<Arc<dyn MediaStream>>> {
        Ok(vec![self.stream.clone() as Arc<dyn MediaStream>])
    }
    async fn send_message(&self, _: ConnectionId, _: Message) -> RvResult<()> {
        Ok(())
    }
    async fn send_dtmf(&self, _: ConnectionId, _: &str, _: u32) -> RvResult<()> {
        Ok(())
    }
    async fn renegotiate_media(
        &self,
        _: ConnectionId,
        _: CapabilityDescriptor,
    ) -> RvResult<NegotiatedCodecs> {
        Ok(NegotiatedCodecs::default())
    }
    fn subscribe_events(&self) -> mpsc::Receiver<AdapterEvent> {
        self.inbound.lock().unwrap().take().unwrap()
    }
    fn capabilities(&self) -> CapabilityDescriptor {
        CapabilityDescriptor::default()
    }
    async fn verify_request_signature(
        &self,
        _: ConnectionId,
        _: SignatureHeaders,
    ) -> RvResult<IdentityAssurance> {
        Ok(IdentityAssurance::Anonymous)
    }
}

/// An ASR stream that never yields, so an AI attachment stays live until it
/// is detached.
struct PendingAsrStream;

#[async_trait::async_trait]
impl rvoip_harness::AsrStream for PendingAsrStream {
    async fn push(&self, _frame: MediaFrame) -> RvResult<()> {
        Ok(())
    }
    async fn next(&self) -> Option<rvoip_harness::AsrResult> {
        std::future::pending().await
    }
    async fn close(&self) -> RvResult<()> {
        Ok(())
    }
}

pub struct PendingAsrProvider;

#[async_trait::async_trait]
impl rvoip_harness::AsrProvider for PendingAsrProvider {
    async fn open_stream(
        &self,
        _connection_id: ConnectionId,
        _config: rvoip_harness::AsrConfig,
    ) -> RvResult<Box<dyn rvoip_harness::AsrStream>> {
        Ok(Box::new(PendingAsrStream))
    }
}

/// One accepted inbound Connection in a Session of a fresh tenant.
pub struct Call {
    pub orch: Arc<Orchestrator>,
    pub tenant: TenantId,
    pub conversation_id: ConversationId,
    pub session_id: SessionId,
    pub connection_id: ConnectionId,
    pub caller: ParticipantId,
    _events: mpsc::Sender<AdapterEvent>,
}

impl Call {
    /// Register the providers `attach_ai(.., "test", ..)` resolves.
    pub fn register_ai_providers(&self) {
        self.orch
            .register_asr_provider("test", Arc::new(PendingAsrProvider));
        self.orch
            .register_tts_provider("test", Arc::new(rvoip_harness::NoOpTtsProvider));
        self.orch
            .register_dialog_manager("test", Arc::new(rvoip_harness::ListenOnlyDialog));
    }
}

pub async fn call(quotas: Option<TenantQuotas>) -> Call {
    let orch = Orchestrator::new(Config::default());
    let (tx, rx) = mpsc::channel(16);
    let (in_tx, in_rx) = mpsc::channel(64);
    let (out_tx, out_rx) = mpsc::channel(64);
    let stream = Arc::new(TestStream {
        id: StreamId::new(),
        inbound_rx: Mutex::new(Some(in_rx)),
        _inbound_tx: in_tx,
        outbound_tx: out_tx,
        _outbound_rx: Mutex::new(Some(out_rx)),
    });
    orch.register(Arc::new(OneStreamAdapter {
        inbound: Mutex::new(Some(rx)),
        stream,
    }))
    .unwrap();
    let tenant = TenantId::new();
    if let Some(quotas) = quotas {
        orch.set_tenant_quotas(tenant.clone(), quotas).unwrap();
    }
    let conversation_id = orch
        .open_conversation(
            tenant.clone(),
            ConversationPolicy::default(),
            HashMap::new(),
        )
        .await
        .unwrap();
    let session_id = orch
        .start_session(conversation_id.clone(), SessionMedium::Voice, vec![])
        .await
        .unwrap();
    let caller = ParticipantId::new();
    let connection_id = ConnectionId::new();
    tx.send(AdapterEvent::InboundConnection {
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
    .unwrap();
    // The adapter event loop publishes the Connection asynchronously.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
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
    Call {
        orch,
        tenant,
        conversation_id,
        session_id,
        connection_id,
        caller,
        _events: tx,
    }
}
