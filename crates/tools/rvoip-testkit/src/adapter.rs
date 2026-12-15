use crate::stream::lock;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionAdapter, ConnectionHandle, EndReason, OriginateRequest,
    RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::capability::{CapabilityDescriptor, NegotiatedCodecs};
use rvoip_core::connection::Transport;
use rvoip_core::error::{Result, RvoipError};
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::ConnectionId;
use rvoip_core::message::Message;
use rvoip_core::stream::MediaStream;
use std::fmt;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// One command the orchestrator sent a [`FakeConnectionAdapter`], in the
/// order it arrived.
///
/// Each variant carries the command's arguments in the order the trait method
/// takes them. More variants may be added, so match with a wildcard arm.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum AdapterCall {
    /// [`ConnectionAdapter::originate`].
    Originate(OriginateRequest),
    /// [`ConnectionAdapter::accept`].
    Accept(ConnectionId),
    /// [`ConnectionAdapter::reject`].
    Reject(ConnectionId, RejectReason),
    /// [`ConnectionAdapter::end`].
    End(ConnectionId, EndReason),
    /// [`ConnectionAdapter::hold`].
    Hold(ConnectionId),
    /// [`ConnectionAdapter::resume`].
    Resume(ConnectionId),
    /// [`ConnectionAdapter::transfer`].
    Transfer(ConnectionId, TransferTarget),
    /// [`ConnectionAdapter::send_message`].
    SendMessage(ConnectionId, Message),
    /// [`ConnectionAdapter::send_dtmf`], with the digits and the duration in
    /// milliseconds.
    SendDtmf(ConnectionId, String, u32),
    /// [`ConnectionAdapter::renegotiate_media`].
    RenegotiateMedia(ConnectionId, CapabilityDescriptor),
}

/// A [`ConnectionAdapter`] that records the commands it is sent and never
/// touches the network.
///
/// Build one with [`FakeConnectionAdapter::builder`]. `build` returns the
/// adapter and the sender of its event stream: the test drives the
/// orchestrator by sending [`AdapterEvent`]s (an inbound Connection, a
/// Connection ending) through it. The event stream ends when that sender and
/// every clone of it are dropped.
///
/// Every Connection reports the same media streams, the ones given to the
/// builder. [`ConnectionAdapter::originate`] fails with
/// [`RvoipError::NotImplemented`]; every other command in [`AdapterCall`]
/// succeeds. Methods with a default in [`ConnectionAdapter`] (muting, playback,
/// early media and so on) keep that default and are not recorded.
pub struct FakeConnectionAdapter {
    transport: Transport,
    kind: AdapterKind,
    capabilities: CapabilityDescriptor,
    streams: Vec<Arc<dyn MediaStream>>,
    events: Mutex<Option<mpsc::Receiver<AdapterEvent>>>,
    calls: Mutex<Vec<AdapterCall>>,
}

impl FakeConnectionAdapter {
    /// A builder for a SIP interop adapter with no streams.
    pub fn builder() -> FakeConnectionAdapterBuilder {
        FakeConnectionAdapterBuilder {
            transport: Transport::Sip,
            kind: AdapterKind::Interop,
            capabilities: CapabilityDescriptor::default(),
            streams: Vec::new(),
            event_capacity: 16,
        }
    }

    /// Every command received so far, oldest first.
    pub fn calls(&self) -> Vec<AdapterCall> {
        lock(&self.calls).clone()
    }

    fn record(&self, call: AdapterCall) {
        lock(&self.calls).push(call);
    }
}

impl fmt::Debug for FakeConnectionAdapter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FakeConnectionAdapter")
            .field("transport", &self.transport)
            .field("stream_count", &self.streams.len())
            .field("call_count", &lock(&self.calls).len())
            .finish()
    }
}

/// Builder for [`FakeConnectionAdapter`].
pub struct FakeConnectionAdapterBuilder {
    transport: Transport,
    kind: AdapterKind,
    capabilities: CapabilityDescriptor,
    streams: Vec<Arc<dyn MediaStream>>,
    event_capacity: usize,
}

impl fmt::Debug for FakeConnectionAdapterBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FakeConnectionAdapterBuilder")
            .field("transport", &self.transport)
            .field("kind", &self.kind)
            .field("stream_count", &self.streams.len())
            .field("event_capacity", &self.event_capacity)
            .finish()
    }
}

impl FakeConnectionAdapterBuilder {
    /// The transport the adapter registers for. Default: SIP.
    pub fn transport(mut self, transport: Transport) -> Self {
        self.transport = transport;
        self
    }

    /// The adapter kind. Default: interop.
    pub fn kind(mut self, kind: AdapterKind) -> Self {
        self.kind = kind;
        self
    }

    /// The capabilities the adapter advertises. Default: empty.
    pub fn capabilities(mut self, capabilities: CapabilityDescriptor) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Add a media stream every Connection reports.
    pub fn stream(mut self, stream: Arc<dyn MediaStream>) -> Self {
        self.streams.push(stream);
        self
    }

    /// Capacity of the event channel. Default: 16.
    pub fn event_capacity(mut self, capacity: usize) -> Self {
        self.event_capacity = capacity.max(1);
        self
    }

    /// The adapter, and the sender that feeds its event stream.
    pub fn build(self) -> (FakeConnectionAdapter, mpsc::Sender<AdapterEvent>) {
        let (tx, rx) = mpsc::channel(self.event_capacity);
        let adapter = FakeConnectionAdapter {
            transport: self.transport,
            kind: self.kind,
            capabilities: self.capabilities,
            streams: self.streams,
            events: Mutex::new(Some(rx)),
            calls: Mutex::new(Vec::new()),
        };
        (adapter, tx)
    }
}

#[async_trait::async_trait]
impl ConnectionAdapter for FakeConnectionAdapter {
    fn transport(&self) -> Transport {
        self.transport
    }

    fn kind(&self) -> AdapterKind {
        self.kind
    }

    async fn originate(&self, request: OriginateRequest) -> Result<ConnectionHandle> {
        self.record(AdapterCall::Originate(request));
        Err(RvoipError::NotImplemented(
            "FakeConnectionAdapter::originate",
        ))
    }

    async fn accept(&self, connection: ConnectionId) -> Result<()> {
        self.record(AdapterCall::Accept(connection));
        Ok(())
    }

    async fn reject(&self, connection: ConnectionId, reason: RejectReason) -> Result<()> {
        self.record(AdapterCall::Reject(connection, reason));
        Ok(())
    }

    async fn end(&self, connection: ConnectionId, reason: EndReason) -> Result<()> {
        self.record(AdapterCall::End(connection, reason));
        Ok(())
    }

    async fn hold(&self, connection: ConnectionId) -> Result<()> {
        self.record(AdapterCall::Hold(connection));
        Ok(())
    }

    async fn resume(&self, connection: ConnectionId) -> Result<()> {
        self.record(AdapterCall::Resume(connection));
        Ok(())
    }

    async fn transfer(&self, connection: ConnectionId, target: TransferTarget) -> Result<()> {
        self.record(AdapterCall::Transfer(connection, target));
        Ok(())
    }

    async fn streams(&self, _: ConnectionId) -> Result<Vec<Arc<dyn MediaStream>>> {
        Ok(self.streams.clone())
    }

    async fn send_message(&self, connection: ConnectionId, message: Message) -> Result<()> {
        self.record(AdapterCall::SendMessage(connection, message));
        Ok(())
    }

    async fn send_dtmf(
        &self,
        connection: ConnectionId,
        digits: &str,
        duration_ms: u32,
    ) -> Result<()> {
        self.record(AdapterCall::SendDtmf(
            connection,
            digits.to_owned(),
            duration_ms,
        ));
        Ok(())
    }

    async fn renegotiate_media(
        &self,
        connection: ConnectionId,
        capabilities: CapabilityDescriptor,
    ) -> Result<NegotiatedCodecs> {
        self.record(AdapterCall::RenegotiateMedia(connection, capabilities));
        Ok(NegotiatedCodecs::default())
    }

    fn subscribe_events(&self) -> mpsc::Receiver<AdapterEvent> {
        // One subscriber, like a real adapter; a later one gets a closed
        // stream.
        lock(&self.events)
            .take()
            .unwrap_or_else(|| mpsc::channel(1).1)
    }

    fn capabilities(&self) -> CapabilityDescriptor {
        self.capabilities.clone()
    }

    async fn verify_request_signature(
        &self,
        _: ConnectionId,
        _: SignatureHeaders,
    ) -> Result<IdentityAssurance> {
        Ok(IdentityAssurance::Anonymous)
    }
}
