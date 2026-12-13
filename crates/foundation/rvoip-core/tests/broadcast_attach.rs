//! Managed broadcast composition: `Orchestrator::attach_broadcast_publisher`
//! feeds a `BroadcastPublisher` from a Connection's MediaGraph.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use chrono::Utc;
use rvoip_core::adapter::{
    AdapterEvent, AdapterKind, ConnectionAdapter, ConnectionHandle, EndReason, OriginateRequest,
    RejectReason, SignatureHeaders, TransferTarget,
};
use rvoip_core::broadcast::{BroadcastDescriptor, BroadcastPublisher, BroadcastTransport};
use rvoip_core::capability::{CapabilityDescriptor, CodecInfo, NegotiatedCodecs};
use rvoip_core::connection::{Connection, ConnectionState, Direction, Transport, TransportHandle};
use rvoip_core::identity::IdentityAssurance;
use rvoip_core::ids::{ConnectionId, ParticipantId, SessionId, StreamId};
use rvoip_core::media_graph::{MediaGraphRouteState, MediaGraphRouteTerminalReason};
use rvoip_core::message::Message;
use rvoip_core::stream::{MediaFrame, MediaStream, QualitySnapshot, StreamKind};
use rvoip_core::{Config, Orchestrator, Result, RvoipError};
use tokio::sync::mpsc;

fn g711(name: &str) -> CodecInfo {
    CodecInfo {
        name: name.to_owned(),
        clock_rate_hz: 8_000,
        channels: 1,
        fmtp: None,
        payload_type: None,
    }
}

struct TestMediaStream {
    id: StreamId,
    codec: CodecInfo,
    inbound: Mutex<Option<mpsc::Receiver<MediaFrame>>>,
    inbound_acquisitions: AtomicUsize,
    outbound: mpsc::Sender<MediaFrame>,
}

impl TestMediaStream {
    fn source_with_codec(codec: CodecInfo) -> (Arc<Self>, mpsc::Sender<MediaFrame>) {
        let (inbound_tx, inbound_rx) = mpsc::channel(32);
        let (outbound, _outbound_rx) = mpsc::channel(1);
        (
            Arc::new(Self {
                id: StreamId::new(),
                codec,
                inbound: Mutex::new(Some(inbound_rx)),
                inbound_acquisitions: AtomicUsize::new(0),
                outbound,
            }),
            inbound_tx,
        )
    }

    fn inbound_acquisitions(&self) -> usize {
        self.inbound_acquisitions.load(Ordering::Acquire)
    }
}

#[async_trait::async_trait]
impl MediaStream for TestMediaStream {
    fn id(&self) -> StreamId {
        self.id.clone()
    }

    fn kind(&self) -> StreamKind {
        StreamKind::Audio
    }

    fn codec(&self) -> CodecInfo {
        self.codec.clone()
    }

    fn direction(&self) -> Direction {
        Direction::Inbound
    }

    fn frames_in(&self) -> mpsc::Receiver<MediaFrame> {
        let receiver = self
            .inbound
            .lock()
            .expect("inbound lock")
            .take()
            .unwrap_or_else(|| mpsc::channel(1).1);
        self.inbound_acquisitions.fetch_add(1, Ordering::AcqRel);
        receiver
    }

    fn try_frames_in(&self) -> Result<mpsc::Receiver<MediaFrame>> {
        let receiver =
            self.inbound
                .lock()
                .expect("inbound lock")
                .take()
                .ok_or(RvoipError::InvalidState(
                    "test stream receiver already acquired",
                ))?;
        self.inbound_acquisitions.fetch_add(1, Ordering::AcqRel);
        Ok(receiver)
    }

    fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
        self.outbound.clone()
    }

    fn quality_snapshot(&self) -> QualitySnapshot {
        QualitySnapshot::default()
    }

    async fn close(self: Arc<Self>) -> Result<()> {
        Ok(())
    }
}

struct TestAdapter {
    streams: dashmap::DashMap<ConnectionId, Vec<Arc<dyn MediaStream>>>,
    events: Mutex<Option<mpsc::Receiver<AdapterEvent>>>,
}

impl TestAdapter {
    fn new() -> (Arc<Self>, mpsc::Sender<AdapterEvent>) {
        let (sender, receiver) = mpsc::channel(32);
        (
            Arc::new(Self {
                streams: dashmap::DashMap::new(),
                events: Mutex::new(Some(receiver)),
            }),
            sender,
        )
    }

    fn add_stream(&self, connection_id: ConnectionId, stream: Arc<dyn MediaStream>) {
        self.streams.insert(connection_id, vec![stream]);
    }
}

#[async_trait::async_trait]
impl ConnectionAdapter for TestAdapter {
    fn transport(&self) -> Transport {
        Transport::Sip
    }

    fn kind(&self) -> AdapterKind {
        AdapterKind::Substrate
    }

    async fn originate(&self, _: OriginateRequest) -> Result<ConnectionHandle> {
        Err(RvoipError::NotImplemented("test originate"))
    }

    async fn accept(&self, _: ConnectionId) -> Result<()> {
        Ok(())
    }

    async fn reject(&self, _: ConnectionId, _: RejectReason) -> Result<()> {
        Ok(())
    }

    async fn end(&self, _: ConnectionId, _: EndReason) -> Result<()> {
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

    async fn streams(&self, connection_id: ConnectionId) -> Result<Vec<Arc<dyn MediaStream>>> {
        Ok(self
            .streams
            .get(&connection_id)
            .map(|streams| streams.value().clone())
            .unwrap_or_default())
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
        self.events
            .lock()
            .expect("event lock")
            .take()
            .expect("adapter events subscribed once")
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

fn connection(id: ConnectionId) -> Connection {
    Connection {
        id,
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

async fn register_connection(events: &mpsc::Sender<AdapterEvent>, id: ConnectionId) {
    events
        .send(AdapterEvent::InboundConnection {
            connection: connection(id),
        })
        .await
        .expect("send inbound connection");
    tokio::time::sleep(Duration::from_millis(20)).await;
}

/// 20 ms of distinct µ-law audio.
fn pcmu_frame(stream_id: StreamId, value: u8) -> MediaFrame {
    MediaFrame {
        stream_id,
        kind: StreamKind::Audio,
        payload: Bytes::from(
            (0..160u32)
                .map(|index| (u32::from(value) * 13 + index * 7) as u8 | 0x10)
                .collect::<Vec<u8>>(),
        ),
        timestamp_rtp: u32::from(value) * 160,
        captured_at: Utc::now(),
        payload_type: Some(0),
    }
}

/// A publisher that records the frames the graph hands it.
struct RecordingPublisher {
    codec: CodecInfo,
    frames_tx: mpsc::Sender<MediaFrame>,
    closed: AtomicBool,
}

impl RecordingPublisher {
    fn new(codec: CodecInfo) -> (Arc<Self>, mpsc::Receiver<MediaFrame>) {
        let (frames_tx, frames_rx) = mpsc::channel(64);
        (
            Arc::new(Self {
                codec,
                frames_tx,
                closed: AtomicBool::new(false),
            }),
            frames_rx,
        )
    }
}

#[async_trait::async_trait]
impl BroadcastPublisher for RecordingPublisher {
    fn descriptor(&self) -> BroadcastDescriptor {
        BroadcastDescriptor {
            transport: BroadcastTransport::UctpQuic,
            namespace: "broadcast-attach".into(),
            audio_track: "audio".into(),
            catalog_track: None,
            protocol_version: "test".into(),
        }
    }

    fn codec(&self) -> CodecInfo {
        self.codec.clone()
    }

    fn frames_out(&self) -> mpsc::Sender<MediaFrame> {
        self.frames_tx.clone()
    }

    async fn close(self: Arc<Self>) -> Result<()> {
        self.closed.store(true, Ordering::Release);
        Ok(())
    }
}

struct Fixture {
    orchestrator: Arc<Orchestrator>,
    source: Arc<TestMediaStream>,
    source_tx: mpsc::Sender<MediaFrame>,
    source_id: ConnectionId,
}

async fn fixture() -> Fixture {
    let orchestrator = Orchestrator::new(Config::default());
    let (adapter, events) = TestAdapter::new();
    orchestrator
        .register(adapter.clone() as Arc<dyn ConnectionAdapter>)
        .expect("register adapter");
    let source_id = ConnectionId::new();
    let (source, source_tx) = TestMediaStream::source_with_codec(g711("PCMU"));
    adapter.add_stream(source_id.clone(), source.clone());
    register_connection(&events, source_id.clone()).await;
    Fixture {
        orchestrator,
        source,
        source_tx,
        source_id,
    }
}

async fn recv(frames: &mut mpsc::Receiver<MediaFrame>) -> MediaFrame {
    tokio::time::timeout(Duration::from_secs(2), frames.recv())
        .await
        .expect("publisher frame timed out")
        .expect("publisher input closed")
}

async fn assert_quiet(frames: &mut mpsc::Receiver<MediaFrame>) {
    assert!(
        tokio::time::timeout(Duration::from_millis(200), frames.recv())
            .await
            .is_err(),
        "a detached publisher must not receive frames"
    );
}

#[test]
fn broadcast_attach_future_is_send() {
    fn assert_send<T: Send>(_: T) {}
    let orchestrator = Orchestrator::new(Config::default());
    let (publisher, _frames) = RecordingPublisher::new(g711("PCMU"));
    assert_send(orchestrator.attach_broadcast_publisher(ConnectionId::new(), publisher));
}

#[tokio::test]
async fn publishers_share_one_source_graph_in_their_own_codecs() {
    let fx = fixture().await;
    let (same, mut same_frames) = RecordingPublisher::new(g711("PCMU"));
    let (other, mut other_frames) = RecordingPublisher::new(g711("PCMA"));
    let same_route = fx
        .orchestrator
        .attach_broadcast_publisher(fx.source_id.clone(), same.clone())
        .await
        .expect("attach PCMU publisher");
    let other_route = fx
        .orchestrator
        .attach_broadcast_publisher(fx.source_id.clone(), other.clone())
        .await
        .expect("attach PCMA publisher");
    assert_eq!(same_route.connection_id(), &fx.source_id);
    assert_eq!(same_route.publisher().codec().name, "PCMU");
    assert_eq!(
        same_route.route_status().state(),
        MediaGraphRouteState::Active
    );
    assert_eq!(
        other_route.route_status().state(),
        MediaGraphRouteState::Active
    );
    assert_eq!(
        fx.source.inbound_acquisitions(),
        1,
        "both publishers read the one graph-owned source receiver"
    );

    let original = pcmu_frame(fx.source.id(), 7);
    fx.source_tx.send(original.clone()).await.expect("inject");
    let passthrough = recv(&mut same_frames).await;
    assert_eq!(
        passthrough.payload, original.payload,
        "same codec passes through"
    );
    let transcoded = recv(&mut other_frames).await;
    assert_eq!(transcoded.payload.len(), 160, "20 ms of A-law");
    assert_ne!(
        transcoded.payload, original.payload,
        "transcoded to the publisher codec"
    );

    // Closing one route leaves the other feeding and the publisher open.
    let status = same_route.route_status();
    same_route.close().await.expect("close PCMU route");
    assert_eq!(
        status.state(),
        MediaGraphRouteState::Terminal(MediaGraphRouteTerminalReason::OwnerRemoved)
    );
    assert!(
        !same.closed.load(Ordering::Acquire),
        "the route does not own the publisher"
    );
    fx.source_tx
        .send(pcmu_frame(fx.source.id(), 8))
        .await
        .expect("inject");
    recv(&mut other_frames).await;
    assert_quiet(&mut same_frames).await;

    // Dropping the handle detaches too.
    let status = other_route.route_status();
    drop(other_route);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), status.wait_terminal()).await,
        Ok(MediaGraphRouteTerminalReason::OwnerRemoved)
    ));
    fx.source_tx
        .send(pcmu_frame(fx.source.id(), 9))
        .await
        .expect("inject");
    assert_quiet(&mut other_frames).await;
}

#[tokio::test]
async fn unsupported_codec_is_rejected_before_the_source_is_taken() {
    let fx = fixture().await;
    let (publisher, _frames) = RecordingPublisher::new(g711("x-not-a-codec"));
    let error = fx
        .orchestrator
        .attach_broadcast_publisher(fx.source_id.clone(), publisher)
        .await
        .expect_err("unsupported codec");
    assert!(
        matches!(error, RvoipError::UnsupportedCodec(_)),
        "{error:?}"
    );
    assert_eq!(fx.source.inbound_acquisitions(), 0);
}

#[tokio::test]
async fn closed_publisher_or_unknown_connection_is_rejected() {
    let fx = fixture().await;
    let (publisher, frames) = RecordingPublisher::new(g711("PCMU"));
    drop(frames);
    let error = fx
        .orchestrator
        .attach_broadcast_publisher(fx.source_id.clone(), publisher)
        .await
        .expect_err("closed publisher input");
    assert!(matches!(error, RvoipError::InvalidState(_)), "{error:?}");
    assert_eq!(fx.source.inbound_acquisitions(), 0);

    let (publisher, _frames) = RecordingPublisher::new(g711("PCMU"));
    assert!(fx
        .orchestrator
        .attach_broadcast_publisher(ConnectionId::new(), publisher)
        .await
        .is_err());
}

#[tokio::test]
async fn publisher_input_closing_ends_the_route() {
    let fx = fixture().await;
    let (publisher, frames) = RecordingPublisher::new(g711("PCMU"));
    let route = fx
        .orchestrator
        .attach_broadcast_publisher(fx.source_id.clone(), publisher.clone())
        .await
        .expect("attach");
    // The graph holds a clone of the publisher's sender; the route ends once
    // the publisher's receiver goes away and the graph next delivers.
    drop(frames);
    fx.source_tx
        .send(pcmu_frame(fx.source.id(), 1))
        .await
        .expect("inject");
    let reason = tokio::time::timeout(Duration::from_secs(2), route.route_status().wait_terminal())
        .await
        .expect("route ends");
    assert_eq!(reason, MediaGraphRouteTerminalReason::TargetClosed);
    route
        .close()
        .await
        .expect("closing an ended route is a no-op");
}
